//! What the streaming path does and how long it takes, always on: the
//! DirectStorage requests (by codec, bytes, the workers' time reading,
//! inflating, unpacking and landing them, the queue's depth, and the
//! latency from the title's submit to its completion signal), the title's
//! own file reads, and its page-mapping calls, which the title's streaming
//! thread makes before each submit.
//!
//! Run 19 had nothing of this: the module logged its file opens, so whether
//! models arrived late because the reads were slow, because the title's
//! thread waited elsewhere, or because the GPU side uploaded late could
//! not be told apart. Each figure is one relaxed atomic (a histogram is one
//! more), so it stays on; a thread of its own sums a second into one log
//! line (only for a second in which something happened), and the run
//! report's `[streaming]` takes the totals ([`report_sample`]).

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Microseconds since the process first asked; never 0 (0 means "no
/// time" in the status arrays).
pub(crate) fn now_us() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64 + 1
}

/// The figures, each kept twice: since the start, and since the last
/// second's line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum C {
    /// Requests done, by codec: none (a copy), zlib, BCPack, zlib then
    /// BCPack; to physical pages; from memory; failed.
    Requests,
    Raw,
    Zlib,
    Bcpack,
    ZlibBcpack,
    ToPages,
    FromMemory,
    Failed,
    /// Bytes read from files, taken from memory sources, and written to
    /// destinations; destination bytes inflated and unpacked.
    ReadBytes,
    MemoryBytes,
    WrittenBytes,
    InflatedBytes,
    UnpackedBytes,
    /// Workers' microseconds reading files, inflating, unpacking BCPack, and
    /// landing (opening title memory for the kernel's write and telling the
    /// GPU side the bytes are there).
    ReadingUs,
    InflateUs,
    BcpackUs,
    LandUs,
    /// Workers' microseconds waiting for a turn to inflate or unpack
    /// (`VICTORY_DSTORAGE_DECODERS`).
    DecodeWaitUs,
    /// The title's submits, the requests and status entries they carried,
    /// status entries written, and starts held back for staging room.
    Submits,
    Submitted,
    Statuses,
    StagingWaits,
    /// The most requests submitted and not done at once; samples of it
    /// (every 50 ms while anything was submitted) and their sum.
    DepthMost,
    DepthSamples,
    DepthSum,
    /// The title's own file reads (`ReadFile`, `fread`): calls, bytes,
    /// microseconds in all, the longest; reads left going after the call.
    TitleReads,
    TitleReadBytes,
    TitleReadUs,
    TitleReadMostUs,
    TitleReadsPending,
    /// The title's page-mapping calls (`XMemMapPhysicalPages` and the scatter
    /// form): calls, pages, microseconds in all, the longest; microseconds
    /// waiting for the runtime's locks before the call could begin (reads
    /// of title memory in place, then the views), the longest such wait.
    MapCalls,
    MapPages,
    MapUs,
    MapMostUs,
    MapWaitUs,
    MapWaitMostUs,
    /// Seconds with anything in them (the line was written).
    Seconds,
}

const N: usize = C::Seconds as usize + 1;

static RUN: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static SECOND: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

/// Requests submitted and not done now (unstarted ones included).
static OUTSTANDING: AtomicI64 = AtomicI64::new(0);

pub(crate) fn add(c: C, n: u64) {
    started();
    RUN[c as usize].fetch_add(n, Relaxed);
    SECOND[c as usize].fetch_add(n, Relaxed);
}

pub(crate) fn most(c: C, n: u64) {
    RUN[c as usize].fetch_max(n, Relaxed);
    SECOND[c as usize].fetch_max(n, Relaxed);
}

/// `n` requests submitted (negative: done or dropped).
pub(crate) fn outstanding(n: i64) {
    let now = OUTSTANDING.fetch_add(n, Relaxed) + n;
    most(C::DepthMost, now.max(0) as u64);
}

// Histograms of microseconds: four buckets an octave (a quarter's
// precision), exact below 4 us.

const BUCKETS: usize = 160;

/// A histogram of microseconds, and the most.
pub(crate) struct Hist {
    n: [AtomicU64; BUCKETS],
    most: AtomicU64,
}

/// What a [`Hist`] held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Taken {
    n: [u64; BUCKETS],
    pub(crate) most: u64,
}

fn bucket(us: u64) -> usize {
    if us < 4 {
        return us as usize;
    }
    let octave = 63 - us.leading_zeros() as usize; // 2 or more
    let sub = ((us >> (octave - 2)) & 3) as usize;
    (4 * (octave - 1) + sub).min(BUCKETS - 1)
}

/// The largest value bucket `i` holds.
fn bucket_top(i: usize) -> u64 {
    if i < 4 {
        return i as u64;
    }
    let (octave, sub) = (i / 4 + 1, (i % 4) as u64);
    ((5 + sub) << (octave - 2)) - 1
}

impl Hist {
    pub(crate) const fn new() -> Hist {
        Hist { n: [const { AtomicU64::new(0) }; BUCKETS], most: AtomicU64::new(0) }
    }

    pub(crate) fn note(&self, us: u64) {
        self.n[bucket(us)].fetch_add(1, Relaxed);
        self.most.fetch_max(us, Relaxed);
    }

    fn read(&self, take: bool) -> Taken {
        let get = |a: &AtomicU64| if take { a.swap(0, Relaxed) } else { a.load(Relaxed) };
        Taken { n: std::array::from_fn(|i| get(&self.n[i])), most: get(&self.most) }
    }
}

impl Taken {
    pub(crate) fn count(&self) -> u64 {
        self.n.iter().sum()
    }

    /// The value at or under which `per_mille` of the entries lie, as the
    /// top of its bucket (never past the most); 0 when empty.
    pub(crate) fn at(&self, per_mille: u64) -> u64 {
        let count = self.count();
        if count == 0 {
            return 0;
        }
        let want = (count * per_mille).div_ceil(1000).max(1);
        let mut seen = 0;
        for (i, &n) in self.n.iter().enumerate() {
            seen += n;
            if seen >= want {
                return bucket_top(i).min(self.most);
            }
        }
        self.most
    }
}

/// A histogram since the start and one since the last line.
pub(crate) struct Pair {
    run: Hist,
    second: Hist,
}

impl Pair {
    const fn new() -> Pair {
        Pair { run: Hist::new(), second: Hist::new() }
    }

    pub(crate) fn note(&self, us: u64) {
        started();
        self.run.note(us);
        self.second.note(us);
    }
}

/// From the title's submit to a request's start (waiting for a worker or
/// for staging room), to its end, and its own run (start to end).
pub(crate) static WAITED: Pair = Pair::new();
pub(crate) static LATENCY: Pair = Pair::new();
pub(crate) static RAN: Pair = Pair::new();
/// From the title's submit to a status entry written (the title's
/// completion signal), and from then until the title saw it.
pub(crate) static STATUS: Pair = Pair::new();
pub(crate) static SEEN: Pair = Pair::new();
/// The title's file reads, and the waits of its mapping calls for the
/// runtime's locks.
pub(crate) static TITLE_READ: Pair = Pair::new();
pub(crate) static MAP_WAIT: Pair = Pair::new();

/// The most in the frame now going ([`frame_note`]): a request's latency, a
/// status entry's, a mapping call's wait for the locks (microseconds).
static FRAME_MOST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(crate) fn frame_most(i: usize, us: u64) {
    FRAME_MOST[i].fetch_max(us, Relaxed);
}

/// The thread that writes the line once a second and samples the queue's
/// depth; started by the first figure.
fn started() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new().name("streaming meter".into()).spawn(|| {
            let mut ticks = 0u32;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(50));
                let depth = OUTSTANDING.load(Relaxed);
                if depth > 0 {
                    add(C::DepthSamples, 1);
                    add(C::DepthSum, depth as u64);
                }
                ticks += 1;
                if ticks == 20 {
                    ticks = 0;
                    second_line();
                }
            }
        });
        // The report's `[streaming]`, and the line of a long frame, from the
        // first figure on.
        victory_loader::report::add_sampler(report_sample);
        victory_gpu::on_present(frame_note);
    });
}

fn ms(us: u64) -> f64 {
    us as f64 / 1e3
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1e6
}

/// The second's line, if anything happened in it.
fn second_line() {
    let s: [u64; N] = std::array::from_fn(|i| SECOND[i].swap(0, Relaxed));
    let [waited, latency, ran, status, seen, read, map] =
        [&WAITED, &LATENCY, &RAN, &STATUS, &SEEN, &TITLE_READ, &MAP_WAIT].map(|p| p.second.read(true));
    let g = |c: C| s[c as usize];
    let busy = g(C::Requests) + g(C::Submits) + g(C::Statuses) + g(C::TitleReads) + g(C::MapCalls);
    if busy == 0 {
        return;
    }
    add(C::Seconds, 1);
    let depth_mean = if g(C::DepthSamples) > 0 { g(C::DepthSum) as f64 / g(C::DepthSamples) as f64 } else { 0.0 };
    tracing::info!(
        "streaming, the last second: {} requests ({} copies, {} zlib, {} BCPack, {} zlib and BCPack; {} to pages, {} from memory, {} failed), \
         {:.1} MB read from files, {:.1} MB written ({:.1} inflated, {:.1} unpacked); the workers' ms: reading {:.1}, inflating {:.1}, \
         unpacking {:.1}, landing {:.1}, waiting for a turn to decode {:.1}; {} submits of {} requests, queue depth {:.0} on average and {} at most, {} starts waiting for staging room; \
         submit to done p50 {:.1} p99 {:.1} most {:.1} ms (waiting to start p99 {:.1}, running p99 {:.1}); {} status entries, submit to written \
         p50 {:.1} p99 {:.1} most {:.1} ms, seen by the title after p50 {:.1} most {:.1} ms; the title's file reads {} ({:.1} MB, {:.1} ms, \
         p99 {:.1} most {:.1} ms); its mapping calls {} ({} pages, {:.1} ms, waiting for the runtime's locks {:.1} ms, p99 {:.1} most {:.1} ms)",
        g(C::Requests),
        g(C::Raw),
        g(C::Zlib),
        g(C::Bcpack),
        g(C::ZlibBcpack),
        g(C::ToPages),
        g(C::FromMemory),
        g(C::Failed),
        mb(g(C::ReadBytes)),
        mb(g(C::WrittenBytes)),
        mb(g(C::InflatedBytes)),
        mb(g(C::UnpackedBytes)),
        ms(g(C::ReadingUs)),
        ms(g(C::InflateUs)),
        ms(g(C::BcpackUs)),
        ms(g(C::LandUs)),
        ms(g(C::DecodeWaitUs)),
        g(C::Submits),
        g(C::Submitted),
        depth_mean,
        g(C::DepthMost),
        g(C::StagingWaits),
        ms(latency.at(500)),
        ms(latency.at(990)),
        ms(latency.most),
        ms(waited.at(990)),
        ms(ran.at(990)),
        g(C::Statuses),
        ms(status.at(500)),
        ms(status.at(990)),
        ms(status.most),
        ms(seen.at(500)),
        ms(seen.most),
        g(C::TitleReads),
        mb(g(C::TitleReadBytes)),
        ms(g(C::TitleReadUs)),
        ms(read.at(990)),
        ms(read.most),
        g(C::MapCalls),
        g(C::MapPages),
        ms(g(C::MapUs)),
        ms(g(C::MapWaitUs)),
        ms(map.at(990)),
        ms(map.most),
    );
}

/// The figures since the start, in [`victory_loader::report::STREAMING_KEYS`]' order.
pub(crate) fn totals() -> [u64; victory_loader::report::STREAMING_KEYS.len()] {
    let g = |c: C| RUN[c as usize].load(Relaxed);
    let [waited, latency, ran, status, seen, read, map] =
        [&WAITED, &LATENCY, &RAN, &STATUS, &SEEN, &TITLE_READ, &MAP_WAIT].map(|p| p.run.read(false));
    let depth_mean_x10 = (g(C::DepthSum) * 10).checked_div(g(C::DepthSamples)).unwrap_or(0);
    [
        g(C::Seconds),
        g(C::Requests),
        g(C::Raw),
        g(C::Zlib),
        g(C::Bcpack),
        g(C::ZlibBcpack),
        g(C::ToPages),
        g(C::FromMemory),
        g(C::Failed),
        g(C::ReadBytes),
        g(C::MemoryBytes),
        g(C::WrittenBytes),
        g(C::InflatedBytes),
        g(C::UnpackedBytes),
        g(C::ReadingUs),
        g(C::InflateUs),
        g(C::BcpackUs),
        g(C::LandUs),
        g(C::DecodeWaitUs),
        g(C::Submits),
        g(C::Submitted),
        g(C::StagingWaits),
        depth_mean_x10,
        g(C::DepthMost),
        latency.at(500),
        latency.at(990),
        latency.most,
        waited.at(990),
        waited.most,
        ran.at(990),
        ran.most,
        g(C::Statuses),
        status.at(500),
        status.at(990),
        status.most,
        seen.at(500),
        seen.at(990),
        seen.most,
        g(C::TitleReads),
        g(C::TitleReadBytes),
        g(C::TitleReadUs),
        read.at(990),
        g(C::TitleReadMostUs),
        g(C::TitleReadsPending),
        g(C::MapCalls),
        g(C::MapPages),
        g(C::MapUs),
        g(C::MapMostUs),
        g(C::MapWaitUs),
        map.at(990),
        g(C::MapWaitMostUs),
    ]
}

/// Gives the run report the streaming figures (a sampler of the report's).
pub fn report_sample() {
    victory_loader::report::streaming_set(Some(totals()));
}

/// A present (`victory_gpu::on_present`): the streaming figures of the frame
/// it ends are kept, and said if it was long.
pub fn frame_note(long: bool) -> Option<String> {
    const KEPT: [C; 8] =
        [C::Requests, C::WrittenBytes, C::Statuses, C::MapCalls, C::MapWaitUs, C::TitleReads, C::TitleReadUs, C::Submits];
    static AT: Mutex<[u64; KEPT.len()]> = Mutex::new([0; KEPT.len()]);
    let now: [u64; KEPT.len()] = std::array::from_fn(|i| RUN[KEPT[i] as usize].load(Relaxed));
    let most: [u64; 3] = std::array::from_fn(|i| FRAME_MOST[i].swap(0, Relaxed));
    let before = std::mem::replace(&mut *AT.lock().unwrap_or_else(|e| e.into_inner()), now);
    if !long {
        return None;
    }
    let d: [u64; KEPT.len()] = std::array::from_fn(|i| now[i].saturating_sub(before[i]));
    Some(format!(
        "streaming: {} submits, {} requests done ({:.1} MB), {} status entries written, the longest request {:.1} ms and status {:.1} ms \
         from submit, {} requests waiting now; the title's mapping calls {} (waiting for the runtime's locks {:.1} ms, the longest {:.1} ms), \
         its file reads {} ({:.1} ms)",
        d[7],
        d[0],
        mb(d[1]),
        d[2],
        ms(most[0]),
        ms(most[1]),
        OUTSTANDING.load(Relaxed).max(0),
        d[3],
        ms(d[4]),
        ms(most[2]),
        d[5],
        ms(d[6]),
    ))
}

/// A mapping call of the title's that took `us` in all, `waited_us` of it
/// for the runtime's locks, for `pages` pages.
pub(crate) fn mapping_call(pages: usize, us: u64, waited_us: u64) {
    add(C::MapCalls, 1);
    add(C::MapPages, pages as u64);
    add(C::MapUs, us);
    most(C::MapMostUs, us);
    add(C::MapWaitUs, waited_us);
    most(C::MapWaitMostUs, waited_us);
    MAP_WAIT.note(waited_us);
    frame_most(2, waited_us);
}

/// A file read of the title's of `bytes` that took `us` (`pending`: it goes
/// on after the call, and `us` is only the call's).
pub(crate) fn title_read(bytes: u64, us: u64, pending: bool) {
    add(C::TitleReads, 1);
    add(C::TitleReadBytes, bytes);
    add(C::TitleReadUs, us);
    most(C::TitleReadMostUs, us);
    if pending {
        add(C::TitleReadsPending, 1);
    }
    TITLE_READ.note(us);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_hold_their_values_within_a_quarter() {
        let mut last = 0;
        for us in 0..100_000u64 {
            let i = bucket(us);
            assert!(i >= last, "{us}");
            last = i;
            assert!(bucket_top(i) >= us, "{us} in {i} tops at {}", bucket_top(i));
            assert!(bucket_top(i) <= us + us / 4 + 1, "{us} in {i} tops at {}", bucket_top(i));
            if i > 0 {
                assert!(bucket_top(i - 1) < us, "{us}");
            }
        }
        assert_eq!(bucket(u64::MAX), BUCKETS - 1);
    }

    #[test]
    fn percentiles_come_from_the_buckets_and_never_pass_the_most() {
        let h = Hist::new();
        assert_eq!(h.read(false).at(500), 0);
        for us in 1..=1000 {
            h.note(us);
        }
        let t = h.read(false);
        assert_eq!(t.count(), 1000);
        assert_eq!(t.most, 1000);
        let p50 = t.at(500);
        assert!((500..=640).contains(&p50), "{p50}");
        let p99 = t.at(990);
        assert!((990..=1000).contains(&p99), "{p99}");
        assert_eq!(t.at(1000), 1000);
        let taken = h.read(true);
        assert_eq!(taken, t);
        assert_eq!(h.read(false).count(), 0);
    }

    /// (Other tests stream beside this one, so only the shape is checked.)
    #[test]
    fn a_long_frame_says_what_streamed_in_it() {
        let _ = frame_note(false);
        add(C::Requests, 3);
        frame_most(0, 12_500);
        let line = frame_note(true).expect("a long frame has a line");
        assert!(line.contains("requests done ("), "{line}");
        assert!(line.contains("the longest request "), "{line}");
        assert!(frame_note(false).is_none());
    }
}
