//! Stage 1 of the pager (`VICTORY_PAGER=1`): one dirty log of what the CPU
//! wrote to write-watched title memory, and one collector.
//!
//! Before it, each host copy of such memory asked the kernel about its own
//! range when it was refreshed (`crate::watch::writes`), on whichever thread
//! refreshed it, and an asking resets what it finds: range locks kept two
//! askings of one page apart, and a journal kept each answer for the
//! others. A frame made hundreds of askings over gigabytes, nearly none of
//! it written; a call costs some 45 microseconds in a busy process whatever
//! its range (the kernel takes them one at a time), so what costs is their
//! number.
//!
//! Here the pages (the console's 64 KiB) of each write-watched reservation
//! the runtime tells of (`crate::watch::title_memory_watched`) are adopted
//! by the log ([`adopt`]), and each is in one of these states:
//!
//! - hot: written lately. One collector asks the kernel about every hot
//!   page once per title submission ([`submission`], at the start of its
//!   preparing, before anything of it reads title memory: so after the
//!   title's submit call, and the uploads it makes go to the queue ahead of
//!   the submission's lists), one call per run of hot pages of a
//!   reservation, joined over gaps where walking costs what a call would
//!   ([`join`], as measured); what it finds goes into the journal
//!   (`crate::watch`) under one number.
//! - cold: not found written by [`COLD_AFTER`] collections. Made read-only
//!   by our hand; the first write to it faults, and the handler notes the
//!   page written in the journal BEFORE it makes it writable again
//!   ([`fault`]); it is hot from the next collection on.
//! - demoting: made read-only at the end of a collection and asked about
//!   once more at the next. A write between the collection that found it
//!   clean and its protection is in the kernel's bits: that asking finds it,
//!   and the page stays hot. A write after the protection faults, as to a
//!   cold page.
//! - absent: wholly uncommitted when it was to be made cold (no protection
//!   can be set there). Not asked about until the runtime commits memory
//!   there ([`committed`]).
//!
//! The kernel keeps its bits whatever the protection, so a page is never
//! lost to the log by its state: a cold page that could be written without
//! a fault would still be found when asked. A sweep asks about
//! [`SWEEP`] pages of the log at every collection, whatever their state, so
//! that every page is asked now and then; what it finds written that was
//! not hot is counted (it should be nothing).
//!
//! What we write ourselves into such memory (landings of what shaders
//! wrote, the title's copies done at submission, file reads by the kernel
//! that the runtime announces) is told to the log as we write it ([`told`],
//! from `crate::watch::writing`, `kernel_writing` and `wrote`), and the
//! kernel's bits have it too. A step of ours that writes where is not known
//! has the log collected again before it next answers ([`invalidate`]).
//!
//! The consumers (`Shadow::update`, `descriptor::sync_heaps` and its marks,
//! the texture refresh, `memory.rs`) are as they were: each keeps the number
//! it last took each page at, and `crate::watch::writes` answers from the
//! journal with a new number for memory that is the log's. What changes for
//! them: a write the title's other threads make after the submission's
//! collection is seen at the next one, as with the submission's one asking
//! (`VICTORY_ASK_ONCE`, on by default) for the ranges it covered; now also
//! for the other askers, which asked for themselves at their own time.
//!
//! Locks, in the order they may be taken: the pager's ([`PAGER`]), then the
//! askings' range lock and the journal (`crate::watch`), or the guards'
//! lock (`crate::watch`), then [`OPENING`], then the journal. The fault
//! handler takes only [`OPENING`] and the journal; nothing that holds those
//! writes title memory.

use std::collections::BTreeMap;
use std::sync::atomic::{
    AtomicU64,
    Ordering::{Relaxed, SeqCst},
};
use std::sync::{Mutex, MutexGuard, OnceLock};

use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_READONLY, PAGE_READWRITE, VirtualProtect, VirtualQuery,
};

use crate::watch::{Bits, PAGE};

/// The kernel's page, the unit of its answers.
const KERNEL_PAGE: usize = 4096;
/// The parts of a page.
const PARTS: usize = PAGE / KERNEL_PAGE;
/// All of them.
const WHOLE: u16 = u16::MAX;

/// Whether stage 1 is on: write-watched title memory the runtime tells of
/// is adopted by the log, and collected once per submission.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        // `VICTORY_PAGER=<stage>`: the stages of the pager that are on, all
        // up to the one given (unset or `0`: none, as before). 1: one dirty
        // log of what the CPU wrote to write-watched title memory, its hot
        // pages asked about once per submission by one collector and its
        // cold pages read-only, their first write taken by a fault; the
        // askings of each copy's own refresh go.
        std::env::var("VICTORY_PAGER").ok().and_then(|v| v.trim().parse::<u32>().ok()).is_some_and(|stage| stage >= 1)
    })
}

/// The collections a page stays hot after the last that found it written:
/// a page the title writes every frame or two is not made read-only and
/// opened again each time (a fault and two changes of protection, some
/// microseconds), and one written once does not lengthen the collections
/// for long. Measured with many reservations (the test
/// `many_reservations_old_way_and_the_log`): 8 asked about half as many
/// pages as 32, in under half the calls, for as many faults.
const COLD_AFTER: u8 = 8;
/// A page's state, past its age while hot (0 to [`COLD_AFTER`]).
const DEMOTING: u8 = 0xFD;
const COLD: u8 = 0xFE;
const ABSENT: u8 = 0xFF;

/// The pages the sweep asks about at a collection: 2 MiB.
const SWEEP: usize = (2 << 20) / PAGE;

/// What a kernel call costs the collector, as it measures it: nanoseconds
/// a call, and a MiB walked (fitted to its calls, [`call_took`]; to begin
/// with what a busy process paid, 45 microseconds a call and 0.7 a MiB). A
/// quiet process pays a microsecond a call.
static CALL_NS: AtomicU64 = AtomicU64::new(45_000);
static MIB_NS: AtomicU64 = AtomicU64::new(700);

/// The gap in pages over which hot pages of one reservation are asked
/// about in one call: where walking the pages between costs what another
/// call would, by [`CALL_NS`] and [`MIB_NS`] (1 to 64 MiB). Or what a test
/// of this thread asks for.
fn join() -> usize {
    #[cfg(test)]
    if let Some(gap) = JOIN_IN_TEST.get() {
        return gap;
    }
    let mib = CALL_NS.load(Relaxed) / MIB_NS.load(Relaxed).max(1);
    ((mib.clamp(1, 64) as usize) << 20) / PAGE
}

/// The calls' sizes (MiB) and times (ns), fading: count, sum of sizes, of
/// times, of sizes squared, of sizes times times.
static FIT: Mutex<[f64; 5]> = Mutex::new([0.0; 5]);

/// A call about `pages` pages took `ns`: [`CALL_NS`] and [`MIB_NS`] become
/// the line fitted to the calls lately (time = a call's cost + a MiB's cost
/// times the MiB), once their sizes differ enough to tell the two apart.
fn call_took(pages: usize, ns: u64) {
    const FADE: f64 = 1.0 - 1.0 / 256.0;
    let (x, y) = ((pages * PAGE) as f64 / f64::from(1 << 20), ns as f64);
    let mut s = FIT.lock().unwrap_or_else(|e| e.into_inner());
    for (sum, add) in s.iter_mut().zip([1.0, x, y, x * x, x * y]) {
        *sum = *sum * FADE + add;
    }
    let [n, sx, sy, sxx, sxy] = *s;
    let spread = n * sxx - sx * sx;
    // Sizes that differ by a MiB or more, over some dozens of calls.
    if n < 16.0 || spread < n * n {
        return;
    }
    let per_mib = ((n * sxy - sx * sy) / spread).max(20.0);
    let per_call = ((sy - per_mib * sx) / n).max(200.0);
    CALL_NS.store(per_call as u64, Relaxed);
    MIB_NS.store(per_mib as u64, Relaxed);
}
#[cfg(test)]
thread_local! {
    static JOIN_IN_TEST: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}
/// The most one call covers (its answer takes 8 bytes per 4 KiB page).
const MOST: usize = (1 << 30) / PAGE;

struct Pager {
    /// The adopted reservations, by their first page: each page's state.
    reservations: BTreeMap<usize, Vec<u8>>,
    /// The page the sweep goes on from.
    sweep: usize,
}

/// Held by the collector, and by what adds or removes reservations.
static PAGER: Mutex<Pager> = Mutex::new(Pager {
    reservations: BTreeMap::new(),
    sweep: 0,
});

fn pager() -> MutexGuard<'static, Pager> {
    PAGER.lock().unwrap_or_else(|e| e.into_inner())
}

/// The pages the log answers for: set when adopted, cleared before their
/// reservation is forgotten.
static ADOPTED: Bits = Bits::new();

/// The pages read-only by the log's hand (cold and demoting): set before
/// the protection, cleared after write access is given back, both with
/// [`OPENING`] held. So who finds a page's bit clear with that lock held
/// finds it writable (or not ours).
static READ_ONLY: Bits = Bits::new();

/// Held while a page of the log is made read-only or writable again.
static OPENING: Mutex<()> = Mutex::new(());

fn opening() -> MutexGuard<'static, ()> {
    OPENING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Pages `[first, last)` that are hot from the next collection on: opened
/// by a write, written by us, or committed again. (Not the pager's own
/// lock: the fault handler and our writers must not wait for a collection.)
static PROMOTED: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// [`invalidate`]s asked for, and the most of them a collection that began
/// after them has served.
static WANTED: AtomicU64 = AtomicU64::new(0);
static SERVED: AtomicU64 = AtomicU64::new(0);

/// Since the last frame line: collections; kernel calls; KiB asked about;
/// 4 KiB pages found written; nanoseconds of collecting; calls the kernel
/// refused; cold pages opened by a fault; cold pages opened for our own
/// writes; pages made read-only; pages the sweep found written that were
/// not hot; pages told written by us.
static STATS: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];
const COLLECTIONS: usize = 0;
const CALLS: usize = 1;
const KIB: usize = 2;
const FOUND: usize = 3;
const NS: usize = 4;
const REFUSED: usize = 5;
const FAULTS: usize = 6;
const OPENED: usize = 7;
const DEMOTED: usize = 8;
const MISSED: usize = 9;
const TOLD: usize = 10;

/// As the last collection left them: pages hot, demoting, cold, absent.
static SIZES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn count(what: usize, n: u64) {
    STATS[what].fetch_add(n, Relaxed);
}

/// Whether every page of `[start, end)` is the log's.
#[inline]
pub(crate) fn in_log(start: usize, end: usize) -> bool {
    start < end && ADOPTED.all(start / PAGE, end.div_ceil(PAGE))
}

/// Whether a page of `[first, last)` (page numbers) is read-only by the
/// log's hand.
#[inline]
pub(crate) fn read_only_any(first: usize, last: usize) -> bool {
    READ_ONLY.any(first, last)
}

/// The parts of `page` that `[from, to)` covers, a bit each.
fn parts_of(page: usize, from: usize, to: usize) -> u16 {
    let (base, end) = (page * PAGE, (page + 1) * PAGE);
    let (a, b) = (from.max(base), to.min(end));
    if a >= b {
        return 0;
    }
    let (first, last) = ((a - base) / KERNEL_PAGE, (b - base).div_ceil(KERNEL_PAGE));
    if last - first >= PARTS { WHOLE } else { (((1u32 << (last - first)) - 1) << first) as u16 }
}

/// Pages `[first, last)` are hot from the next collection on.
fn promote(first: usize, last: usize) {
    let mut promoted = PROMOTED.lock().unwrap_or_else(|e| e.into_inner());
    match promoted.last_mut() {
        Some(before) if before.0 <= last && first <= before.1 => *before = (before.0.min(first), before.1.max(last)),
        _ => promoted.push((first, last)),
    }
}

/// Gives write access back to `page` if the log made it read-only. With
/// [`OPENING`] held. Whether it was.
fn reopen(page: usize) -> bool {
    if !READ_ONLY.any(page, page + 1) {
        return false;
    }
    let mut old = 0;
    // SAFETY: a page of title memory the log made read-only; only its
    // protection changes.
    unsafe {
        if VirtualProtect((page * PAGE) as *const _, PAGE, PAGE_READWRITE, &mut old) != 0 && old != PAGE_READONLY {
            // Not as we left it (the title's own since): as it was.
            VirtualProtect((page * PAGE) as *const _, PAGE, old, &mut old);
        }
    }
    // After the protection: a fault meanwhile waits for the lock and then
    // finds the page writable.
    READ_ONLY.clear(page);
    true
}

/// The runtime reserved `[at, at + len)` of title memory with write
/// watching: its whole pages are the log's from now on, hot (so asked about
/// at the next collection, which finds whatever was written so far).
/// Reservations it overlaps are forgotten.
pub(crate) fn adopt(at: usize, len: usize) {
    let (first, last) = (at.div_ceil(PAGE), at.saturating_add(len) / PAGE);
    if first >= last {
        return;
    }
    // For the first writes to cold pages.
    crate::watch::install();
    let mut p = pager();
    let overlapping: Vec<usize> =
        p.reservations.range(..last).rev().take_while(|(start, pages)| **start + pages.len() > first).map(|(&start, _)| start).collect();
    for start in overlapping {
        forget_locked(&mut p, start);
    }
    p.reservations.insert(first, vec![0; last - first]);
    for page in first..last {
        ADOPTED.set(page);
    }
}

/// The reservation with `at` in it goes (released): the log forgets it.
pub(crate) fn forget(at: usize) {
    let page = at / PAGE;
    if !ADOPTED.any(page, page + 1) {
        return;
    }
    let mut p = pager();
    let found = p.reservations.range(..=page).next_back().filter(|(start, pages)| **start + pages.len() > page).map(|(&s, _)| s);
    if let Some(start) = found {
        forget_locked(&mut p, start);
    }
}

fn forget_locked(p: &mut Pager, start: usize) {
    let Some(pages) = p.reservations.remove(&start) else {
        return;
    };
    // Not the log's any more (what asks about it now asks the kernel, as
    // before), then writable: nothing of it may fault for nothing.
    for page in start..start + pages.len() {
        ADOPTED.clear(page);
    }
    let _o = opening();
    let mut read_only = Vec::new();
    READ_ONLY.each(start, start + pages.len(), |page| read_only.push(page));
    for page in read_only {
        reopen(page);
    }
}

/// The runtime is about to decommit `[at, at + len)`: pages of the log
/// there are writable again, and those wholly in it absent.
pub(crate) fn decommitted(at: usize, len: usize) {
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    if len == 0 || !ADOPTED.any(first, last) {
        return;
    }
    let (whole_first, whole_last) = (at.div_ceil(PAGE), at.saturating_add(len) / PAGE);
    let mut p = pager();
    let _o = opening();
    for (&start, pages) in p.reservations.range_mut(..last) {
        let end = start + pages.len();
        for page in first.max(start)..last.min(end) {
            reopen(page);
            pages[page - start] = if (whole_first..whole_last).contains(&page) { ABSENT } else { 0 };
        }
    }
}

/// The runtime committed (or allocated) `[at, at + len)`: pages of the log
/// there are hot from the next collection on, whatever they were.
pub(crate) fn committed(at: usize, len: usize) {
    let (first, last) = (at / PAGE, at.saturating_add(len).div_ceil(PAGE));
    if len != 0 && ADOPTED.any(first, last) {
        promote(first, last);
    }
}

/// We write (or have written) title memory `[at, at + len)`: its pages of
/// the log are noted written now, and hot from the next collection on. Told
/// before the bytes are in, a write is still found by the next collection
/// (the kernel's bits have it), so whoever reads the page after both took
/// what was written.
pub(crate) fn told(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    let end = at.saturating_add(len);
    let (first, last) = (at / PAGE, end.div_ceil(PAGE));
    if !ADOPTED.any(first, first + 1) {
        return;
    }
    // (A length may be the title's, saturated: to the end of the log's
    // memory from `at` on, a gigabyte at most.)
    let mut last = last.min(first.saturating_add(MOST));
    if let Some(gap) = (first..last).find(|&page| !ADOPTED.any(page, page + 1)) {
        last = gap;
    }
    let mut noted: Vec<(usize, u16)> = Vec::new();
    ADOPTED.each(first, last, |page| noted.push((page, parts_of(page, at, end))));
    let (Some(&(a, _)), Some(&(b, _))) = (noted.first(), noted.last()) else {
        return;
    };
    crate::watch::note_written(&noted);
    count(TOLD, noted.len() as u64);
    promote(a, b + 1);
}

/// For the fault handler: a write to `at` faulted. If `at` is in a page
/// the log made read-only, the page is noted written and made writable
/// (here or, just before, by another thread): whether the write is to be
/// made again.
pub(crate) fn fault(at: usize) -> bool {
    let page = at / PAGE;
    if !READ_ONLY.any(page, page + 1) {
        return false;
    }
    let _o = opening();
    if READ_ONLY.any(page, page + 1) {
        // Before it can be written: who reads the log after this finds it.
        crate::watch::note_written(&[(page, 1 << (at % PAGE / KERNEL_PAGE))]);
        reopen(page);
        count(FAULTS, 1);
        promote(page, page + 1);
    }
    true
}

/// Before the kernel (or our own copy) writes `[start, end)`: the pages of
/// the log there that are read-only are noted written, then made writable,
/// and hot from the next collection on. How many there were. Called with
/// the guards' lock held (`crate::watch::open`).
pub(crate) fn open(start: usize, end: usize) -> usize {
    let (first, last) = (start / PAGE, end.div_ceil(PAGE));
    if first >= last || !READ_ONLY.any(first, last) {
        return 0;
    }
    let _o = opening();
    let mut pages: Vec<usize> = Vec::new();
    READ_ONLY.each(first, last, |page| pages.push(page));
    if pages.is_empty() {
        return 0;
    }
    let noted: Vec<(usize, u16)> = pages.iter().map(|&page| (page, parts_of(page, start, end))).collect();
    crate::watch::note_written(&noted);
    for &page in &pages {
        reopen(page);
        promote(page, page + 1);
    }
    count(OPENED, pages.len() as u64);
    pages.len()
}

/// A step of ours wrote title memory where is not known: the log is
/// collected again before it next answers ([`fresh`]).
pub(crate) fn invalidate() {
    if on() {
        WANTED.fetch_add(1, SeqCst);
    }
}

/// Before the log answers: a collection, if one was asked for
/// ([`invalidate`]) and none has begun since.
pub(crate) fn fresh() {
    let wanted = WANTED.load(SeqCst);
    if SERVED.load(SeqCst) >= wanted {
        return;
    }
    let mut p = pager();
    if SERVED.load(SeqCst) >= wanted {
        return;
    }
    collect_locked(&mut p);
    SERVED.fetch_max(wanted, SeqCst);
}

/// A title submission is about to be prepared: with the pager on, the
/// log's collection for it, and the time it took.
pub(crate) fn submission() -> Option<std::time::Duration> {
    if !on() {
        return None;
    }
    let began = std::time::Instant::now();
    collect();
    Some(began.elapsed())
}

/// One collection: asks the kernel about every hot page (and the sweep's),
/// notes what it found, and makes cold what has not been written for long.
pub(crate) fn collect() {
    let wanted = WANTED.load(SeqCst);
    let mut p = pager();
    collect_locked(&mut p);
    SERVED.fetch_max(wanted, SeqCst);
}

/// The promoted pages made hot (and writable), with [`OPENING`] held.
fn drain(p: &mut Pager, _opening: &MutexGuard<'static, ()>) {
    let promoted = std::mem::take(&mut *PROMOTED.lock().unwrap_or_else(|e| e.into_inner()));
    for (first, last) in promoted {
        for (&start, pages) in p.reservations.range_mut(..last) {
            let end = start + pages.len();
            for page in first.max(start)..last.min(end) {
                reopen(page);
                pages[page - start] = 0;
            }
        }
    }
}

/// The pages the sweep asks about this time: the next [`SWEEP`] pages of
/// the log, in one reservation.
fn sweep_window(p: &mut Pager) -> (usize, usize) {
    let at = p.sweep;
    let place = |(&start, pages): (&usize, &Vec<u8>)| (start, start + pages.len());
    let Some((start, end)) = p
        .reservations
        .range(..=at)
        .next_back()
        .map(place)
        .filter(|&(_, end)| at < end)
        .or_else(|| p.reservations.range(at..).next().map(place))
        .or_else(|| p.reservations.iter().next().map(place))
    else {
        return (0, 0);
    };
    let from = at.clamp(start, end);
    let to = (from + SWEEP).min(end);
    p.sweep = to;
    (from, to)
}

#[cfg(test)]
thread_local! {
    /// Called by this thread's collections after their asking and before
    /// they make pages read-only.
    static BEFORE_DEMOTING: std::cell::Cell<Option<fn()>> = const { std::cell::Cell::new(None) };
}

fn collect_locked(p: &mut Pager) {
    let began = std::time::Instant::now();
    drain(p, &opening());
    let gap = join();
    let window = sweep_window(p);
    // What to ask: runs of the pages to ask about, each in one reservation
    // (its first page, the run's first page, the page past its last).
    let mut runs: Vec<(usize, usize, usize)> = Vec::new();
    for (&start, pages) in &p.reservations {
        let mut run: Option<(usize, usize)> = None;
        for (k, &state) in pages.iter().enumerate() {
            let page = start + k;
            if !(state <= COLD_AFTER || state == DEMOTING || (window.0..window.1).contains(&page)) {
                continue;
            }
            run = match run {
                Some((a, b)) if page <= b + gap && page + 1 - a <= MOST => Some((a, page + 1)),
                Some((a, b)) => {
                    runs.push((start, a, b));
                    Some((page, page + 1))
                }
                None => Some((page, page + 1)),
            };
        }
        if let Some((a, b)) = run {
            runs.push((start, a, b));
        }
    }
    // Asked, and noted under one number, with no other asking between (an
    // asker of memory that is not the log's may overlap a run).
    let (found, refused) = {
        let _every = crate::watch::hold_every_asking();
        let mut found: Vec<(usize, u16)> = Vec::new();
        let mut refused: Vec<usize> = Vec::new();
        crate::watch::as_submissions_own(|| {
            for &(start, a, b) in &runs {
                let asked = std::time::Instant::now();
                let answer = crate::watch::kernel_written(a, b);
                call_took(b - a, asked.elapsed().as_nanos() as u64);
                match answer {
                    Some(pages) => found.extend(pages),
                    None => {
                        // Its reservation went with nobody telling: every
                        // page of the run counts as written, and the
                        // reservation is left to the old way.
                        found.extend((a..b).map(|page| (page, WHOLE)));
                        refused.push(start);
                    }
                }
            }
        });
        if !found.is_empty() {
            crate::watch::note_written(&found);
        }
        (found, refused)
    };
    count(COLLECTIONS, 1);
    count(CALLS, runs.len() as u64);
    count(KIB, runs.iter().map(|&(_, a, b)| ((b - a) * (PAGE >> 10)) as u64).sum());
    count(REFUSED, refused.len() as u64);
    let mut kernel_pages = 0u64;
    // What each page is now. (Found pages are in page order, as the runs.)
    let mut k = 0;
    {
        let _o = opening();
        for &(start, a, b) in &runs {
            let Some(pages) = p.reservations.get_mut(&start) else {
                continue;
            };
            for page in a..b {
                while k < found.len() && found[k].0 < page {
                    k += 1;
                }
                let written = k < found.len() && found[k].0 == page;
                let state = &mut pages[page - start];
                if written {
                    kernel_pages += u64::from(found[k].1.count_ones());
                    match *state {
                        // Protected, asked once more, and written: stays hot.
                        DEMOTING => {
                            reopen(page);
                        }
                        COLD | ABSENT => {
                            count(MISSED, 1);
                            reopen(page);
                        }
                        _ => {}
                    }
                    *state = 0;
                } else {
                    *state = match *state {
                        // (Opened by a fault since it was protected: hot.)
                        DEMOTING => {
                            if READ_ONLY.any(page, page + 1) {
                                COLD
                            } else {
                                0
                            }
                        }
                        age if age < COLD_AFTER => age + 1,
                        other => other,
                    };
                }
            }
        }
    }
    count(FOUND, kernel_pages);
    for start in refused {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                at = format_args!("{:#x}", start * PAGE),
                "the pager's dirty log: the kernel refused to answer for a reservation it holds (gone with nobody telling?); left to the copies' own askings"
            );
        });
        forget_locked(p, start);
    }
    #[cfg(test)]
    if let Some(hook) = BEFORE_DEMOTING.get() {
        hook();
    }
    demote(p);
    let mut sizes = [0u64; 4];
    for pages in p.reservations.values() {
        for &state in pages {
            sizes[match state {
                DEMOTING => 1,
                COLD => 2,
                ABSENT => 3,
                _ => 0,
            }] += 1;
        }
    }
    for (size, n) in SIZES.iter().zip(sizes) {
        size.store(n, Relaxed);
    }
    count(NS, began.elapsed().as_nanos() as u64);
    COLLECTED.fetch_add(1, SeqCst);
}

/// Collections done since the start.
static COLLECTED: AtomicU64 = AtomicU64::new(0);

/// The pages not found written for [`COLD_AFTER`] collections are made
/// read-only, in runs of one protection call each, and are demoting: asked
/// about once more at the next collection. Not a page the kernel writes now
/// (an announced write would fail), nor one written by us since this
/// collection began (promoted), nor one whose memory is not all committed
/// read-write (absent if it is not committed at all).
fn demote(p: &mut Pager) {
    let due = p.reservations.values().any(|pages| pages.contains(&COLD_AFTER));
    if !due {
        return;
    }
    crate::watch::with_kernel_writes(|busy| {
        let _o = opening();
        // Ours since the asking: written, so not cold.
        drain(p, &_o);
        let mut demoted = 0u64;
        for (&start, pages) in p.reservations.iter_mut() {
            let end = start + pages.len();
            let due = |pages: &[u8], page: usize| pages[page - start] == COLD_AFTER && !busy(page);
            let mut page = start;
            while page < end {
                if !due(pages, page) {
                    page += 1;
                    continue;
                }
                // SAFETY: plain data filled in by the query.
                let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
                // SAFETY: a valid out pointer of the right size.
                let n = unsafe { VirtualQuery((page * PAGE) as *const _, &mut info, size_of_val(&info)) };
                let region_end = (info.BaseAddress as usize).saturating_add(info.RegionSize) / PAGE;
                if n == 0 || region_end <= page {
                    // Not one protection over the page: left hot.
                    pages[page - start] = 0;
                    page += 1;
                    continue;
                }
                let mut last = page;
                while last < end && last < region_end && due(pages, last) {
                    last += 1;
                }
                let run = page - start..last - start;
                if info.State == MEM_RESERVE {
                    pages[run].fill(ABSENT);
                } else if info.State != MEM_COMMIT || info.Protect != PAGE_READWRITE {
                    // Not ours to make read-only: tried again later.
                    pages[run].fill(0);
                } else {
                    // The bits before the protection: a write after it
                    // finds them.
                    (page..last).for_each(|q| READ_ONLY.set(q));
                    let mut old = 0;
                    // SAFETY: committed read-write title memory of the log;
                    // only its protection changes.
                    let done =
                        unsafe { VirtualProtect((page * PAGE) as *const _, (last - page) * PAGE, PAGE_READONLY, &mut old) } != 0;
                    if done {
                        pages[run].fill(DEMOTING);
                        demoted += (last - page) as u64;
                    } else {
                        (page..last).for_each(|q| READ_ONLY.clear(q));
                        pages[run].fill(0);
                    }
                }
                page = last;
            }
        }
        count(DEMOTED, demoted);
    });
}

/// The frame line's, per frame over `frames`.
pub(crate) fn line(frames: f64) {
    let s: [u64; 11] = std::array::from_fn(|i| STATS[i].swap(0, Relaxed));
    if s.iter().all(|&n| n == 0) {
        return;
    }
    let z = SIZES.each_ref().map(|n| n.load(Relaxed));
    let f = |n: u64| n as f64 / frames.max(1.0);
    tracing::info!(
        "the pager's dirty log per frame (VICTORY_PAGER=1): {:.1} collections, {:.1} kernel calls ({:.1} each) over {:.0} MiB \
         finding {:.0} pages of 4 KiB written, {:.2} ms; {:.1} calls refused; {:.1} cold pages' first writes (faults), {:.1} cold \
         pages opened for our own writes, {:.1} pages told written by us, {:.1} pages made read-only; {:.1} writes the sweep found \
         that nothing told (should be none). Now {} pages of 64 KiB hot, {} being made cold, {} cold, {} not committed; hot pages \
         joined over {} MiB (a call measured {:.1} us, a MiB walked {:.2} us)",
        f(s[COLLECTIONS]),
        f(s[CALLS]),
        s[CALLS] as f64 / s[COLLECTIONS].max(1) as f64,
        f(s[KIB]) / 1024.0,
        f(s[FOUND]),
        f(s[NS]) / 1e6,
        f(s[REFUSED]),
        f(s[FAULTS]),
        f(s[OPENED]),
        f(s[TOLD]),
        f(s[DEMOTED]),
        f(s[MISSED]),
        z[0],
        z[1],
        z[2],
        z[3],
        (join() * PAGE) >> 20,
        CALL_NS.load(Relaxed) as f64 / 1e3,
        MIB_NS.load(Relaxed) as f64 / 1e3,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Barrier, RwLock};
    use windows_sys::Win32::System::Memory::{MEM_DECOMMIT, MEM_RELEASE, VirtualAlloc, VirtualFree};

    const MEM_WRITE_WATCH: u32 = 0x20_0000;

    /// The log's tests one at a time: each counts on what its own
    /// collections do to its pages.
    fn one_at_a_time() -> MutexGuard<'static, ()> {
        static ONE: Mutex<()> = Mutex::new(());
        ONE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sets its flag when dropped, also by a panic: the threads that wait
    /// for it end.
    struct Stops<'a>(&'a AtomicBool);

    impl Drop for Stops<'_> {
        fn drop(&mut self) {
            self.0.store(true, SeqCst);
        }
    }

    fn next(seed: &mut u64) -> u64 {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *seed >> 33
    }

    /// A write-watched reservation of `pages` pages adopted by the log, as
    /// the runtime's are; forgotten and freed when dropped.
    struct Reserved {
        at: usize,
        pages: usize,
    }

    impl Reserved {
        fn new(pages: usize) -> Reserved {
            // SAFETY: a reservation of our own, freed when dropped.
            let at = unsafe {
                VirtualAlloc(std::ptr::null(), pages * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
            } as usize;
            assert!(at != 0 && at.is_multiple_of(PAGE));
            adopt(at, pages * PAGE);
            Reserved { at, pages }
        }

        fn end(&self) -> usize {
            self.at + self.pages * PAGE
        }

        fn page(&self, k: usize) -> usize {
            self.at / PAGE + k
        }

        /// Writes `value` at byte `offset` of page `k` (a cold page faults
        /// first).
        fn write(&self, k: usize, offset: usize, value: u64) {
            // SAFETY: committed memory of ours.
            unsafe { ((self.at + k * PAGE + offset) as *mut u64).write_volatile(value) }
        }

        fn read(&self, k: usize, offset: usize) -> u64 {
            // SAFETY: as above.
            unsafe { ((self.at + k * PAGE + offset) as *const u64).read_volatile() }
        }

        /// The log's number for page `k` (0: none), and the answer's own.
        fn number(&self, k: usize) -> (u64, u64) {
            let (now, written) = crate::watch::writes(self.at, self.end(), false).expect("the log's");
            (written.iter().find(|w| w.0 == self.page(k)).map_or(0, |w| w.1), now)
        }

        fn state(&self, k: usize) -> u8 {
            pager().reservations[&(self.at / PAGE)][k]
        }

        /// Collections until page `k` has state `want` (or panics).
        fn until(&self, k: usize, want: u8) {
            for _ in 0..2 * COLD_AFTER as usize + 4 {
                if self.state(k) == want {
                    return;
                }
                collect();
            }
            panic!("page {k} is {:#x}, never {want:#x}", self.state(k));
        }
    }

    impl Drop for Reserved {
        fn drop(&mut self) {
            forget(self.at);
            // SAFETY: the reservation made above.
            unsafe { VirtualFree(self.at as *mut _, 0, MEM_RELEASE) };
        }
    }

    fn protection(at: usize) -> u32 {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        assert_ne!(unsafe { VirtualQuery(at as *const _, &mut info, size_of_val(&info)) }, 0);
        info.Protect
    }

    /// What the log is built on: the kernel's bits are kept whatever the
    /// protection, a change of protection is no write, and a reservation in
    /// part uncommitted is answered for.
    #[test]
    fn the_kernel_keeps_its_bits_whatever_the_protection() {
        let _one = one_at_a_time();
        // SAFETY: a reservation of our own (not the log's), freed below.
        let at = unsafe {
            VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
        } as usize;
        assert_ne!(at, 0);
        let ask = || crate::watch::kernel_written(at / PAGE, at / PAGE + 2);
        let protect = |to: u32| {
            let mut old = 0;
            // SAFETY: our own pages.
            unsafe { VirtualProtect(at as *const _, 2 * PAGE, to, &mut old) != 0 }
        };
        let _ = ask();
        // SAFETY: our own committed pages.
        unsafe { ((at + 8) as *mut u64).write_volatile(1) };
        assert!(protect(PAGE_READONLY) && protect(PAGE_READWRITE));
        assert_eq!(ask(), Some(vec![(at / PAGE, 1)]), "written before the protection changed");
        assert!(protect(PAGE_READONLY) && protect(PAGE_READWRITE));
        assert_eq!(ask(), Some(vec![]), "a change of protection is no write");
        // SAFETY: our own pages.
        assert_ne!(unsafe { VirtualFree((at + PAGE) as *mut _, PAGE, MEM_DECOMMIT) }, 0);
        // SAFETY: as above.
        unsafe { ((at + 4096 + 8) as *mut u64).write_volatile(1) };
        assert_eq!(ask(), Some(vec![(at / PAGE, 2)]), "in part uncommitted");
        // SAFETY: the reservation made above.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }

    /// Many threads write one cold page at once: each faults, one opens the
    /// page, and every one of them finds its write in the log at once,
    /// with no collection (noted before the page was writable).
    #[test]
    fn a_cold_page_written_while_it_is_opened_is_in_the_log_before_it_is_writable() {
        let _one = one_at_a_time();
        let r = Reserved::new(4);
        r.until(1, COLD);
        assert_eq!(protection(r.at + PAGE), PAGE_READONLY);
        let (before, _) = r.number(1);
        const THREADS: usize = 6;
        let ready = Barrier::new(THREADS);
        std::thread::scope(|s| {
            for t in 0..THREADS {
                let (r, ready) = (&r, &ready);
                s.spawn(move || {
                    ready.wait();
                    r.write(1, t * 8, t as u64 + 1);
                    let (after, now) = r.number(1);
                    assert!(after > before, "thread {t}: page 1 is at {after}, not past {before}");
                    assert!(now > after);
                });
            }
        });
        for t in 0..THREADS {
            assert_eq!(r.read(1, t * 8), t as u64 + 1);
        }
        assert_eq!(protection(r.at + PAGE), PAGE_READWRITE);
        collect();
        assert_eq!(r.state(1), 0, "hot again");
        assert_eq!(r.state(0), COLD, "the others stay cold");
    }

    /// Written by [`write_between`].
    static BETWEEN: AtomicUsize = AtomicUsize::new(0);

    fn write_between() {
        let at = BETWEEN.load(SeqCst);
        // SAFETY: a page of the test's reservation.
        unsafe { (at as *mut u64).write_volatile(7) };
    }

    /// A page is written after the collection that finds it clean asked
    /// the kernel and before it makes it read-only: the next collection
    /// asks once more, finds it, and it stays hot. A page written after
    /// its protection is told by the fault.
    #[test]
    fn a_hot_page_written_while_it_is_made_cold_stays_hot() {
        let _one = one_at_a_time();
        let r = Reserved::new(4);
        // One collection before page 2 is due to be made cold.
        r.until(2, COLD_AFTER - 1);
        let (before, _) = r.number(2);
        BETWEEN.store(r.at + 2 * PAGE + 16, SeqCst);
        BEFORE_DEMOTING.set(Some(write_between));
        collect();
        BEFORE_DEMOTING.set(None);
        assert_eq!(r.state(2), DEMOTING);
        assert_eq!(protection(r.at + 2 * PAGE), PAGE_READONLY);
        assert_eq!(r.state(3), DEMOTING);
        // Page 3 written after its protection: in the log at once.
        let (third, _) = r.number(3);
        r.write(3, 0, 9);
        assert!(r.number(3).0 > third);
        assert_eq!(protection(r.at + 3 * PAGE), PAGE_READWRITE);
        // Asked once more: page 2 was written, so it is hot, writable and in
        // the log; page 0 was not, and is cold.
        collect();
        assert_eq!(r.state(2), 0);
        assert_eq!(protection(r.at + 2 * PAGE), PAGE_READWRITE);
        assert!(r.number(2).0 > before);
        assert_eq!(r.state(3), 0);
        assert_eq!(r.state(0), COLD);
        assert_eq!(protection(r.at), PAGE_READONLY);
    }

    /// The same physical page at two addresses (a view of the title's
    /// pool and another; write-watched memory has one address per page, so
    /// this is view memory, which the guards keep): a write through the
    /// other address is seen at the guarded one, with the log collecting
    /// between.
    #[test]
    fn a_write_through_another_address_of_the_same_page_is_seen() {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, UnmapViewOfFile,
        };
        let _views = crate::test_views_lock();
        let _one = one_at_a_time();
        let r = Reserved::new(2);
        const SIZE: usize = 2 * PAGE;
        // SAFETY: a pagefile section of our own, mapped twice.
        let (section, one, two) = unsafe {
            let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, SIZE as u32, std::ptr::null());
            assert!(!section.is_null());
            let one = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE).Value as usize;
            let two = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, SIZE).Value as usize;
            assert!(one != 0 && two != 0);
            crate::inplace::title_memory_view(one, SIZE, section as usize, 0);
            crate::inplace::title_memory_view(two, SIZE, section as usize, 0);
            (section, one, two)
        };
        assert!(!in_log(one, one + SIZE));
        // Taken in, and nothing written since.
        assert!(crate::watch::writes(one, one + SIZE, true).is_some());
        let (taken, _) = crate::watch::writes(one, one + SIZE, true).expect("a view");
        collect();
        r.write(0, 0, 1);
        // SAFETY: the other view; the handler opens it.
        unsafe { ((two + PAGE + 8) as *mut u8).write(1) };
        collect();
        let (_, written) = crate::watch::writes(one, one + SIZE, true).expect("a view");
        assert!(written.iter().any(|&(page, at)| page == one / PAGE + 1 && at > taken), "{written:?} after {taken}");
        assert!(r.number(0).0 > taken);
        for view in [one, two] {
            crate::watch::title_memory_remapped(view, SIZE);
            // SAFETY: a view mapped above.
            unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view as *mut _ }) };
        }
        // SAFETY: the section's last reference.
        unsafe { CloseHandle(section) };
    }

    /// What we write ourselves is told: a file read by the kernel into a
    /// cold page fails unless announced (the kernel does not fault into our
    /// handler), and announced it lands and is in the log at once; our own
    /// copy into a hot page is in the log with no collection.
    #[test]
    fn our_own_writes_are_told() {
        use std::io::{Read, Seek, Write};
        let _one = one_at_a_time();
        let r = Reserved::new(3);
        r.until(0, COLD);
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"from the disk").unwrap();
        let read = |file: &mut std::fs::File| {
            file.rewind().unwrap();
            // SAFETY: 13 bytes of the test's reservation, nothing else refers to them.
            let into = unsafe { std::slice::from_raw_parts_mut((r.at + 100) as *mut u8, 13) };
            file.read(into).is_ok_and(|n| n == 13)
        };
        assert!(!read(&mut file), "the kernel does not fault into our handler");
        let (before, _) = r.number(0);
        let writing = crate::watch::kernel_writing(r.at + 100, 13);
        assert!(r.number(0).0 > before, "told before the kernel writes");
        assert!(read(&mut file));
        drop(writing);
        // SAFETY: the bytes just read.
        assert_eq!(unsafe { std::slice::from_raw_parts((r.at + 100) as *const u8, 13) }, b"from the disk");
        collect();
        assert_eq!(r.state(0), 0);
        // Page 1 hot: a plain write of the title's is the next collection's
        // to find; one of ours, told, is in the log at once.
        r.write(1, 0, 4);
        collect();
        assert_eq!(r.state(1), 0);
        let (before, _) = r.number(1);
        r.write(1, 8, 6);
        assert_eq!(r.number(1).0, before, "hot: found by the next collection");
        r.write(1, 0, 5);
        crate::watch::wrote(r.at + PAGE, 8);
        let (told, _) = r.number(1);
        assert!(told > before);
        collect();
        assert!(r.number(1).0 > told, "and the collection finds both");
    }

    /// A write made while a collection runs, on another thread: whatever
    /// the collection had asked by then, the collection after it finds the
    /// write (or the fault told it, for a cold page).
    #[test]
    fn a_write_during_a_collection_is_seen_by_the_next() {
        let _one = one_at_a_time();
        const PAGES: usize = 64;
        let r = Reserved::new(PAGES);
        let stop = AtomicBool::new(false);
        let faults = STATS[FAULTS].load(SeqCst);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(SeqCst) {
                    collect();
                }
            });
            // (Also when an assertion fails: the collector ends.)
            let _stop = Stops(&stop);
            let mut seed = 1;
            for i in 0..3000u64 {
                // A few pages often, the rest now and then (cold by then).
                let k = if !next(&mut seed).is_multiple_of(8) { next(&mut seed) as usize % 4 } else { next(&mut seed) as usize % PAGES };
                let (before, _) = r.number(k);
                r.write(k, (i as usize % 64) * 8, i);
                // A collection that began after the write.
                let done = COLLECTED.load(SeqCst);
                while COLLECTED.load(SeqCst) < done + 2 {
                    std::hint::spin_loop();
                }
                let (after, _) = r.number(k);
                assert!(after > before, "write {i} to page {k}: at {after}, not past {before}");
            }
        });
        assert!(STATS[FAULTS].load(SeqCst) > faults, "no page went cold");
    }

    /// Consumers that took the same memory at different times each see
    /// every write made since their own last take.
    #[test]
    fn consumers_with_different_numbers_each_see_every_write() {
        let _one = one_at_a_time();
        let r = Reserved::new(4);
        let a = crate::watch::track(r.at, 4 * PAGE, false).expect("the log's");
        let b = crate::watch::track(r.at, 4 * PAGE, false).expect("the log's");
        let pages = |taken: Vec<(usize, usize)>| -> Vec<usize> {
            let mut pages: Vec<usize> = taken.iter().flat_map(|&(from, to)| (from - r.at) / PAGE..(to - r.at).div_ceil(PAGE)).collect();
            pages.dedup();
            pages
        };
        collect();
        // (What memory at these addresses before left in the journal.)
        let _ = a.take(r.at, r.end());
        r.write(0, 0, 1);
        collect();
        assert_eq!(pages(a.take(r.at, r.end())), [0]);
        r.write(1, 0, 1);
        collect();
        let first = pages(b.take(r.at, r.end()));
        assert!(first.contains(&0) && first.contains(&1), "{first:?}");
        assert_eq!(pages(a.take(r.at, r.end())), [1]);
        assert_eq!(pages(b.take(r.at, r.end())), [] as [usize; 0]);
        assert_eq!(pages(a.take(r.at, r.end())), [] as [usize; 0]);
        // A cold page's first write: told by the fault, before a collection.
        r.until(2, COLD);
        let _ = (a.take(r.at, r.end()), b.take(r.at, r.end()));
        r.write(2, 0, 1);
        assert_eq!(pages(a.take(r.at, r.end())), [2]);
        collect();
        assert!(pages(b.take(r.at, r.end())).contains(&2));
        // (A takes it once more: the collection found the write itself too.)
        assert!(pages(a.take(r.at, r.end())).iter().all(|&k| k == 2));
    }

    /// A consumer of title memory as the refreshes are: its own copy of
    /// every page, taken again by what the log answers.
    struct Copy {
        /// 0: a number per page, as `Tracked` and the copies keep;
        /// 1: one number for all of it, as a texture keeps;
        /// 2: `crate::watch::Tracked` itself.
        kind: usize,
        bytes: Vec<Vec<u8>>,
        seen: Vec<Vec<u64>>,
        all: Vec<u64>,
        tracked: Vec<crate::watch::Tracked>,
    }

    impl Copy {
        fn new(kind: usize, rs: &[Reserved]) -> Copy {
            let mut copy = Copy {
                kind,
                bytes: Vec::new(),
                seen: Vec::new(),
                all: Vec::new(),
                tracked: rs.iter().map(|r| crate::watch::track(r.at, r.pages * PAGE, false).expect("the log's")).collect(),
            };
            for r in rs {
                let (now, _) = crate::watch::writes(r.at, r.end(), false).expect("the log's");
                // SAFETY: the reservation's committed pages.
                copy.bytes.push(unsafe { std::slice::from_raw_parts(r.at as *const u8, r.pages * PAGE) }.to_vec());
                copy.seen.push(vec![now; r.pages]);
                copy.all.push(now);
            }
            copy
        }

        fn take(&mut self, rs: &[Reserved]) {
            for (i, r) in rs.iter().enumerate() {
                let mut again = |from: usize, to: usize| {
                    // SAFETY: as above; a racing write may tear it, and is
                    // taken again.
                    let title = unsafe { std::slice::from_raw_parts(from as *const u8, to - from) };
                    self.bytes[i][from - r.at..to - r.at].copy_from_slice(title);
                };
                if self.kind == 2 {
                    for (from, to) in self.tracked[i].take(r.at, r.end()) {
                        again(from, to);
                    }
                    continue;
                }
                let (now, written) = crate::watch::writes(r.at, r.end(), false).expect("the log's");
                for (page, number) in written {
                    let k = page - r.at / PAGE;
                    let seen = if self.kind == 0 { self.seen[i][k] } else { self.all[i] };
                    if number > seen {
                        again(page * PAGE, (page + 1) * PAGE);
                        self.seen[i][k] = number;
                    }
                }
                self.all[i] = now;
            }
        }

        /// Whether it holds title memory as it is (nothing writes it now);
        /// what is stale, if not.
        fn check(&self, rs: &[Reserved], round: usize) -> Result<(), String> {
            for (i, r) in rs.iter().enumerate() {
                // SAFETY: as above.
                let title = unsafe { std::slice::from_raw_parts(r.at as *const u8, r.pages * PAGE) };
                if let Some(at) = title.iter().zip(&self.bytes[i]).position(|(a, b)| a != b) {
                    return Err(format!(
                        "consumer of kind {} at checkpoint {round}: reservation {i}, page {}, byte {:#x} is stale",
                        self.kind,
                        at / PAGE,
                        at % PAGE
                    ));
                }
            }
            Ok(())
        }
    }

    /// Several threads write while one collects and others take what they
    /// wrote, each its own way: at each checkpoint (the writers held, one
    /// collection after their last write), every consumer's copy holds
    /// title memory exactly. Pages go cold and are written again
    /// throughout.
    #[test]
    fn no_write_is_lost_between_writers_consumers_and_the_collector() {
        let _one = one_at_a_time();
        const WRITERS: usize = 4;
        const CONSUMERS: usize = 3;
        const CHECKPOINTS: usize = 8;
        let rs = [Reserved::new(48), Reserved::new(24)];
        let (faults, demoted) = (STATS[FAULTS].load(SeqCst), STATS[DEMOTED].load(SeqCst));
        let stop = AtomicBool::new(false);
        let writing = RwLock::new(());
        let checkpoint = AtomicUsize::new(0);
        let check = Barrier::new(CONSUMERS + 1);
        let writes = AtomicU64::new(0);
        // (Said after the threads end: a consumer that panicked would leave
        // the others waiting at the checkpoint.)
        let stale: Mutex<Vec<String>> = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            s.spawn(|| {
                while !stop.load(SeqCst) {
                    collect();
                    std::thread::yield_now();
                }
            });
            let _stop = Stops(&stop);
            for w in 0..WRITERS {
                let (rs, stop, writing, writes) = (&rs, &stop, &writing, &writes);
                s.spawn(move || {
                    let mut seed = w as u64 * 7919 + 3;
                    let mut n = 0u64;
                    while !stop.load(SeqCst) {
                        let _writing = writing.read().unwrap_or_else(|e| e.into_inner());
                        for _ in 0..64 {
                            n += 1;
                            let r = &rs[(next(&mut seed) % 3 / 2) as usize];
                            // Most writes to a few pages, the rest anywhere.
                            let k = if !next(&mut seed).is_multiple_of(16) { next(&mut seed) as usize % 3 } else { next(&mut seed) as usize % r.pages };
                            let slot = (next(&mut seed) as usize % (PAGE / 8 / WRITERS)) * WRITERS + w;
                            r.write(k, slot * 8, n);
                        }
                        writes.fetch_add(64, Relaxed);
                        drop(_writing);
                        std::thread::yield_now();
                    }
                });
            }
            for kind in 0..CONSUMERS {
                let (rs, checkpoint, check, stale) = (&rs, &checkpoint, &check, &stale);
                s.spawn(move || {
                    let mut copy = Copy::new(kind, rs);
                    let mut done = 0;
                    loop {
                        let at = checkpoint.load(SeqCst);
                        if at > done {
                            check.wait();
                            copy.take(rs);
                            if let Err(what) = copy.check(rs, at) {
                                stale.lock().unwrap_or_else(|e| e.into_inner()).push(what);
                            }
                            check.wait();
                            done = at;
                            if at == CHECKPOINTS {
                                return;
                            }
                            continue;
                        }
                        copy.take(rs);
                    }
                });
            }
            for at in 1..=CHECKPOINTS {
                std::thread::sleep(std::time::Duration::from_millis(40));
                let held = writing.write().unwrap_or_else(|e| e.into_inner());
                collect();
                checkpoint.store(at, SeqCst);
                check.wait();
                check.wait();
                drop(held);
            }
        });
        let stale = stale.into_inner().unwrap_or_else(|e| e.into_inner());
        assert!(stale.is_empty(), "{stale:#?}");
        // Enough writes to have raced the collector and the consumers; how
        // many fit in the checkpoints' time depends on the machine (a CI
        // runner did 9,344 where this PC does far more), so the bound is low.
        assert!(writes.load(SeqCst) > 1_000, "{} writes", writes.load(SeqCst));
        assert!(STATS[DEMOTED].load(SeqCst) > demoted, "no page was made cold");
        assert!(STATS[FAULTS].load(SeqCst) > faults, "no cold page was written");
    }

    /// What asking costs with many write-watched reservations, like a
    /// title's: per submission, the old way (the submission's one asking over
    /// the spans its refreshes cover, then the other askers' own) against
    /// the log's one collection (the consumers then answered from the log).
    /// `cargo test -p victory-gpu --release -- --ignored --nocapture many_reservations`.
    #[test]
    #[ignore]
    fn many_reservations_old_way_and_the_log() {
        let _one = one_at_a_time();
        const RESERVATIONS: usize = 48;
        const PAGES: usize = 512; // 32 MiB each, 1.5 GiB in all
        const SUBMISSIONS: usize = 200;
        let alloc = || {
            // SAFETY: reservations of our own, freed below.
            let at = unsafe {
                VirtualAlloc(std::ptr::null(), PAGES * PAGE, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE)
            } as usize;
            assert_ne!(at, 0);
            crate::watch::title_memory_watched(at, PAGES * PAGE);
            at
        };
        let ats: Vec<usize> = (0..RESERVATIONS).map(|_| alloc()).collect();
        // A frame's writes: a few hot spots and some pages anywhere.
        let mut seed = 5;
        let mut frame = |seed: &mut u64| {
            for _ in 0..300 {
                let r = ats[(next(seed) % 4) as usize * 11 % RESERVATIONS];
                let k = (next(seed) % 64) as usize * 3;
                // SAFETY: committed memory of ours.
                unsafe { ((r + k * PAGE + (next(seed) as usize % (PAGE / 8)) * 8) as *mut u64).write_volatile(1) };
            }
            for _ in 0..20 {
                let r = ats[next(seed) as usize % RESERVATIONS];
                // SAFETY: as above.
                unsafe { ((r + (next(seed) as usize % PAGES) * PAGE) as *mut u64).write_volatile(1) };
            }
        };
        // The copies' ranges: a span per reservation for the submission's
        // one asking, and the other askers' ranges (a heap's, textures').
        let spans: Vec<(usize, usize)> = ats.iter().map(|&at| (at, at + PAGES * PAGE)).collect();
        let others: Vec<(usize, usize)> =
            ats.iter().flat_map(|&at| [(at + 8 * PAGE, at + 12 * PAGE), (at + 300 * PAGE, at + 301 * PAGE)]).collect();
        let measure = |name: &str, seed: &mut u64, frame: &mut dyn FnMut(&mut u64), submit: &dyn Fn()| {
            for _ in 0..40 {
                frame(seed);
                submit();
            }
            let (calls, kib) = crate::watch::kernel_calls();
            let faults = STATS[FAULTS].load(SeqCst);
            let (mut spent, mut writing) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
            for _ in 0..SUBMISSIONS {
                let at = std::time::Instant::now();
                frame(seed);
                writing += at.elapsed();
                let at = std::time::Instant::now();
                submit();
                spent += at.elapsed();
            }
            let (calls2, kib2) = crate::watch::kernel_calls();
            let n = SUBMISSIONS as f64;
            eprintln!(
                "{name}: per submission {:.1} kernel calls over {:.0} MiB, {:.0} us; the title's writes {:.0} us with {:.1} faults",
                (calls2 - calls) as f64 / n,
                (kib2 - kib) as f64 / 1024.0 / n,
                spent.as_secs_f64() * 1e6 / n,
                writing.as_secs_f64() * 1e6 / n,
                (STATS[FAULTS].load(SeqCst) - faults) as f64 / n
            );
        };
        let old = || {
            crate::watch::ask_once(&spans);
            for &(a, b) in &spans {
                let _ = crate::watch::writes(a, b, false);
            }
            crate::watch::ask_once_end();
            for &(a, b) in &others {
                let _ = crate::watch::writes(a, b, false);
            }
        };
        let log = || {
            collect();
            for &(a, b) in spans.iter().chain(&others) {
                let _ = crate::watch::writes(a, b, false);
            }
        };
        // Threads that change the address space meanwhile, as a title's do
        // (the kernel's askings wait for that): quiet, then busy.
        let churn = |stop: &AtomicBool| {
            while !stop.load(Relaxed) {
                // SAFETY: memory of our own, freed at once.
                unsafe {
                    let at = VirtualAlloc(std::ptr::null(), 1 << 20, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
                    if !at.is_null() {
                        at.cast::<u8>().write_volatile(1);
                        VirtualFree(at, 0, MEM_RELEASE);
                    }
                }
            }
        };
        for busy in [false, true] {
            let stop = AtomicBool::new(false);
            std::thread::scope(|s| {
                if busy {
                    for _ in 0..3 {
                        s.spawn(|| churn(&stop));
                    }
                }
                let _stop = Stops(&stop);
                eprintln!("{}:", if busy { "busy (three threads changing the address space)" } else { "quiet" });
                // The old way: not the log's.
                for &at in &ats {
                    forget(at);
                }
                measure("  old way", &mut seed, &mut frame, &old);
                for &at in &ats {
                    adopt(at, PAGES * PAGE);
                }
                for gap in [Some(512), Some(16), None] {
                    JOIN_IN_TEST.set(gap);
                    measure(&format!("  the log, joined over {gap:?} pages"), &mut seed, &mut frame, &log);
                    eprintln!(
                        "    (measured: {} ns a call, {} ns a MiB: joined over {} MiB)",
                        CALL_NS.load(Relaxed),
                        MIB_NS.load(Relaxed),
                        (join() * PAGE) >> 20
                    );
                }
            });
        }
        let z = SIZES.each_ref().map(|n| n.load(Relaxed));
        eprintln!("the log's pages: {} hot, {} being made cold, {} cold, {} not committed", z[0], z[1], z[2], z[3]);
        for at in ats {
            crate::watch::title_memory_unwatched(at);
            // SAFETY: the reservations made above.
            unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
        }
    }
}