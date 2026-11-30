//! Host copies of title buffers.
//! Title buffers are title memory, which the host GPU cannot
//! read, so a buffer a draw uses gets a persistent host buffer of its size
//! on first use (system memory shaders may also write), and the ranges each
//! submission reads (vertex, index and constant data, buffer views) are
//! brought up to date from title memory before it runs: the 64 KiB pages
//! the title wrote since they were last copied ([`crate::watch`]: write
//! watching, or read-only guards on physical-page views), all of it where
//! neither works. A title GPU address inside the buffer is the same offset
//! in its copy. Ranges shaders write go back to title memory after the
//! submission ([`Shadow::gpu_writes`]).
//!
//! shortcut: only the ranges draws are known to read are brought up to
//! date (vertex and index buffer views, constant buffers in tables, root
//! descriptors, buffer views in tables); buffers read through directly
//! indexed heaps keep what their first use copied.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::{HostList, host};
use crate::watch::PAGE;

mod sparse;
mod viewblocks;
mod wc;
pub use wc::asked as title_memory_write_combined;
pub(crate) use wc::freed as write_combined_freed;
pub(crate) use wc::line as wc_line;
// (The tiles sparse windows take: `host/tilepool.rs`, named from here so
// that nothing of `host.rs` changes for it.)
#[path = "host/tilepool.rs"]
mod tilepool;
#[cfg(test)]
pub(crate) use tilepool::reserved_buffer as reserved_buffer_for_tests;

/// At the top of `Host::card_before`, before anything of the submission is
/// on `queue`: sparse windows get the tiles asked for and idle ones lose
/// theirs ([`sparse`]); with `VICTORY_SPARSE_PROBE=1` the probe, once.
pub(crate) fn sparse_before(queue: &windows::Win32::Graphics::Direct3D12::ID3D12CommandQueue) {
    sparse::before(queue);
}

/// A title buffer's host copy.
pub(crate) struct Shadow {
    /// Title memory's pages of 4 KiB (from the one `start` lies in on), a bit
    /// each, that what shaders wrote was put into since a refresh last looked
    /// at them ([`Shadow::take_landed`]); empty until then.
    landings: Mutex<Vec<u64>>,
    /// Whether any is.
    landing: std::sync::atomic::AtomicBool,
    /// The bytes of `buffer`, once asked.
    width: std::sync::OnceLock<u64>,
    pub(crate) buffer: ID3D12Resource,
    data: *mut u8,
    gpu: u64,
    /// Where the title buffer starts and how long it is.
    start: u64,
    len: u64,
    /// Per page of title memory from `start`'s on: the write-watch asking
    /// after which it was last copied (0: never).
    copied: Mutex<Vec<u64>>,
    /// Two ranges of title memory taken whole, the last one and the longest,
    /// and the asking after which each was ([`Shadow::copy_stale`]). A page
    /// a range holds in part cannot say so in `copied`. Locked inside
    /// `copied`'s lock.
    ranged: Mutex<[(usize, usize, u64); 2]>,
    /// Whether the memory is write-watched: unknown, yes, no.
    watched: AtomicU8,
    /// For memory that is not watched ([`Shadow::copy_digested`]): the bytes
    /// last copied to the copy, by start address, in pieces cut at 64 KiB
    /// lines. What the copy holds there, exactly, as long as nothing else
    /// writes those bytes of the copy (each other writer drops its range
    /// from here).
    whole_held: Mutex<HeldPieces>,
    /// Whether `whole_held` may hold something (read without its lock).
    has_held: std::sync::atomic::AtomicBool,
    /// Ranges shaders of a submission not yet copied back may be writing:
    /// title memory there is older than the copy.
    pending: Mutex<Vec<(usize, usize)>>,
    /// With [`relay`]: how many submissions not yet copied back declared
    /// each range of `pending` ([`Flights`]). Locked inside `pending`'s
    /// lock.
    flights: Mutex<Flights>,
    /// The copy's bytes before the submission ran, for the ranges its
    /// shaders write (`pending`), each at its offset in the copy: what the
    /// GPU wrote differs. Room for the whole copy; only those ranges' bytes
    /// are set (and read).
    before: Mutex<Option<Vec<u8>>>,
    /// Held shared while pieces of the copy are landed (`crate::land`), each
    /// its own bytes of it on several threads, and alone while title bytes
    /// go in under shader writes ([`Shadow::merge_under_writes`]), which
    /// takes `before`'s lock too. Taken ahead of that one.
    merging: RwLock<()>,
    /// With snapshots kept ([`keeps`]): which 64 KiB pieces of the snapshot
    /// hold the copy's bytes as they are now, and whether the snapshot is
    /// counted in [`KEPT_BYTES`].
    kept: Mutex<(Vec<bool>, bool)>,
    /// When the copy was last asked for (`crate::host::moment`): a window
    /// outside buffers nothing asked for in a while, and nothing holds, is
    /// let go ([`let_go_idle`]).
    used: AtomicU64,
    /// The lowest and highest title address asked for in the copy (a
    /// window is 4 MiB whatever was asked: measured for the memory line).
    asked: [AtomicU64; 2],
    /// Asks for the copy that gave no length (root views: they read from
    /// their address to the copy's end, whatever lies there).
    unsized_asks: AtomicU64,
    /// Whether shaders were ever declared to write it.
    written: std::sync::atomic::AtomicBool,
    /// A number no other copy has had. Its address is no name for a copy:
    /// one let go and another made may share it.
    id: u64,
    /// With [`cards`], for a big title buffer: `buffer` is in the card's
    /// own memory, and this is the rest of the copy.
    card: Option<Card>,
    /// A window of title memory outside buffers, not a title buffer's copy.
    window: bool,
    /// Of a copy with two sides: only the dwords the title changed go up,
    /// as with [`send_changed`] ([`by_address`]).
    changes_only: std::sync::atomic::AtomicBool,
    /// A window in card memory the CPU maps ([`window_mapped_for`]).
    mapped: bool,
    /// With `crate::inplace`: not a copy at all. `buffer` is placed in a
    /// heap opened on the title memory itself, so shaders read and write
    /// the title's own bytes and nothing is copied either way. The heap,
    /// and the bytes from the buffer's first byte to `start` (the heap
    /// begins on a 64 KiB line; a title buffer need not).
    place: Option<(windows::Win32::Graphics::Direct3D12::ID3D12Heap, u64)>,
    /// The bytes of memory of ours `data` points to ([`plain_memory`], given
    /// back when the copy goes); 0 where `data` is a host buffer's mapping.
    plain: usize,
    /// With [`sparse::on`], of a window that is one 4 MiB cell of title
    /// addresses: which of its 64 KiB tiles have memory ([`sparse::Cell`]).
    sparse: Option<sparse::Cell>,
    /// Whether its title memory is write-combined, as last found
    /// ([`wc::cached`]; 0: not asked yet).
    wc: AtomicU64,
    /// Of a copy of a view's own bytes cut from a block ([`exact`],
    /// [`view_bytes_pool`]): its range of the block, given back when the
    /// copy goes. `buffer` is the block's, `data` and `gpu` the range's.
    cut: Option<viewblocks::Cut>,
    /// The bytes from `buffer`'s first byte to the copy's (the range's start
    /// in its block; 0 for a buffer of its own).
    base: u64,
}

/// The pieces memory that is not watched is copied in: 64 KiB, cut at
/// multiples of it in title addresses (a range's ends are shorter pieces).
const WHOLE_PIECE: usize = 64 << 10;

/// Whether memory that is not write-watched is copied by what changed in it
/// (on by default; `VICTORY_WHOLE_DIGEST=0` copies every such range whole
/// every time, as before). Copied whole, a 20 MB range went up about twice
/// a frame, nearly all of it unchanged.
fn whole_digest() -> bool {
    crate::toggled!("VICTORY_WHOLE_DIGEST")
}

/// The most bytes all copies together keep of what they copied last, for
/// [`copy_changed_pieces`] (`VICTORY_WHOLE_DIGEST_MB`, 128 MB by default);
/// a range that finds no room is copied whole each time.
fn whole_cap() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        let mb = std::env::var("VICTORY_WHOLE_DIGEST_MB").ok().and_then(|v| v.trim().parse::<usize>().ok());
        mb.unwrap_or(128) << 20
    })
}

/// The bytes kept now by all copies.
static WHOLE_HELD: AtomicU64 = AtomicU64::new(0);

/// Room left under the cap.
fn whole_room() -> usize {
    whole_cap().saturating_sub(WHOLE_HELD.load(Ordering::Relaxed) as usize)
}

/// Bytes of memory not watched looked at and copied since the start, for
/// the once-a-second line.
static WHOLE_LOOKED: AtomicU64 = AtomicU64::new(0);
static WHOLE_COPIED: AtomicU64 = AtomicU64::new(0);

/// Of memory that is not write-watched: the bytes looked at and copied since
/// the start, and the bytes kept to tell what changed.
#[cfg(feature = "diagnostics")]
pub(crate) fn whole_digest_counts() -> [u64; 3] {
    [
        WHOLE_LOOKED.load(Ordering::Relaxed),
        WHOLE_COPIED.load(Ordering::Relaxed),
        WHOLE_HELD.load(Ordering::Relaxed),
    ]
}

/// The bytes last copied, pieces by start address; counted in
/// [`WHOLE_HELD`] while they are held.
#[derive(Default)]
struct HeldPieces(BTreeMap<usize, Box<[u8]>>);

impl Drop for HeldPieces {
    fn drop(&mut self) {
        WHOLE_HELD.fetch_sub(self.0.values().map(|b| b.len() as u64).sum(), Ordering::Relaxed);
    }
}

/// Drops the pieces of `held` that overlap `[from, to)` except the one
/// starting at `keep`; adds their bytes to `freed`.
fn drop_overlapping(
    held: &mut BTreeMap<usize, Box<[u8]>>,
    from: usize,
    to: usize,
    keep: Option<usize>,
    freed: &mut usize,
) {
    let first = held.range(..from).next_back().filter(|(at, b)| **at + b.len() > from).map(|(at, _)| *at);
    let inside = held.range(from..to).map(|(at, _)| *at);
    let gone: Vec<usize> = first.into_iter().chain(inside).filter(|at| Some(*at) != keep).collect();
    for at in gone {
        if let Some(b) = held.remove(&at) {
            *freed += b.len();
        }
    }
}

/// Copies `[from, to)` by pieces cut at 64 KiB lines, only those whose bytes
/// differ from `held`, the bytes last copied (which are what the destination
/// holds, so the destination equals the source afterwards); returns the
/// bytes put. `fetch(at, into)` reads source bytes, `put(at, bytes)` writes
/// them to the destination; each piece is read once, and what is put is what
/// is kept, so the two cannot differ if the source changes meanwhile. `room`
/// is what may still be added to `held` (a piece that does not fit is put
/// every time).
fn copy_changed_pieces(
    from: usize,
    to: usize,
    held: &mut BTreeMap<usize, Box<[u8]>>,
    room: &mut usize,
    fetch: &mut dyn FnMut(usize, &mut [u8]),
    put: &mut dyn FnMut(usize, &[u8]),
) -> usize {
    let mut scratch = vec![0u8; WHOLE_PIECE];
    let (mut at, mut copied) = (from, 0);
    while at < to {
        let end = (at / WHOLE_PIECE * WHOLE_PIECE + WHOLE_PIECE).min(to);
        let n = end - at;
        let now = &mut scratch[..n];
        fetch(at, now);
        match held.get_mut(&at) {
            Some(was) if was.len() == n => {
                if **was != *now {
                    was.copy_from_slice(now);
                    put(at, now);
                    copied += n;
                }
            }
            _ => {
                let mut freed = 0;
                drop_overlapping(held, at, end, None, &mut freed);
                *room += freed;
                put(at, now);
                copied += n;
                if n <= *room {
                    held.insert(at, now.to_vec().into_boxed_slice());
                    *room -= n;
                }
            }
        }
        at = end;
    }
    copied
}

/// Whether the CPU's side of a copy with two sides (a title buffer's copy in
/// the card's memory, a copy found by address, a window on the card) is
/// pageable memory of ours instead of a host buffer the CPU maps
/// (`VICTORY_CPU_SIDES=plain`; the default on a PC of 24 GiB or less;
/// `=shared`: a host buffer, as before, and the default elsewhere).
///
/// A host buffer the CPU maps is the PC's memory shared with the card, all of
/// it resident for as long as the buffer lives: when the shared budget was full,
/// hundreds of MB of it were CPU sides of card copies and of copies found by
/// address, which no shader ever reads. With
/// `VICTORY_SEND_OWN` (the default) the card does not read them either: what
/// goes up is copied out of [`Shadow::card_data`] into the submission's own
/// memory. So only with that switch on; with `VICTORY_SEND_OWN=0` the sides
/// are host buffers whatever is set here.
pub(crate) fn plain_sides() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let set = std::env::var("VICTORY_CPU_SIDES").ok();
        let send_own = std::env::var_os("VICTORY_SEND_OWN").is_none_or(|v| v != "0");
        let on = plain_of(set.as_deref(), crate::host::total_physical_ram(), send_own);
        tracing::info!(
            plain = on,
            set = set.as_deref().unwrap_or("(not set)"),
            send_own,
            "the CPU's sides of copies in the card's memory: pageable memory of ours, or host buffers as before (VICTORY_CPU_SIDES)"
        );
        on
    })
}

/// [`plain_sides`] for `VICTORY_CPU_SIDES` as set, a PC of `total_ram` bytes,
/// and whether sends are taken into the submission's own memory.
fn plain_of(set: Option<&str>, total_ram: Option<u64>, send_own: bool) -> bool {
    send_own
        && match set.map(str::trim) {
            Some("plain") => true,
            Some("shared") => false,
            _ => total_ram.is_some_and(|bytes| bytes <= 24 << 30),
        }
}

/// Copies whose CPU side is memory of ours alive, and their bytes.
static PLAIN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// [`PLAIN`]: the copies with a CPU side of pageable memory and its bytes.
pub(crate) fn plain_stats() -> [u64; 2] {
    [0, 1].map(|i| PLAIN[i].load(Ordering::Relaxed))
}

/// `size` bytes of pageable memory of ours, zeroed, for a CPU side
/// ([`plain_sides`]): committed, and in the PC's memory only where touched.
fn plain_memory(size: u64) -> Option<*mut u8> {
    use windows_sys::Win32::System::Memory as mem;
    let how = mem::MEM_RESERVE | mem::MEM_COMMIT;
    // SAFETY: a plain allocation of fresh pages.
    let data = unsafe { mem::VirtualAlloc(std::ptr::null(), size.max(1) as usize, how, mem::PAGE_READWRITE) };
    if data.is_null() {
        tracing::warn!(size, "no memory for the CPU's side of a copy");
        return None;
    }
    PLAIN[0].fetch_add(1, Ordering::Relaxed);
    PLAIN[1].fetch_add(size, Ordering::Relaxed);
    crate::memwalk::note(data.cast(), size as usize, crate::memwalk::Ours::PlainSides);
    Some(data.cast())
}

/// Gives [`plain_memory`] of `size` bytes back.
fn plain_free(data: *mut u8, size: usize) {
    use windows_sys::Win32::System::Memory as mem;
    crate::memwalk::forget(data);
    // SAFETY: an allocation of `plain_memory` (or a cell's reservation), with
    // its copy gone: nothing reads it any more.
    unsafe { mem::VirtualFree(data.cast(), 0, mem::MEM_RELEASE) };
    PLAIN[0].fetch_sub(1, Ordering::Relaxed);
    PLAIN[1].fetch_sub(size as u64, Ordering::Relaxed);
}

/// What a copy in the card's memory ([`cards`]) has beside the buffer
/// shaders see.
struct Card {
    /// The CPU's side, in the PC's memory: what `data` maps. Title memory
    /// is copied into it as into any copy, and what changed in it goes to
    /// the card's side before the next submission. `None` with
    /// [`plain_sides`]: `data` is then pageable memory of ours and no buffer
    /// of the host's (what goes up is copied out of it by
    /// `crate::host::send`, never by the card).
    staging: Option<ID3D12Resource>,
    /// The card side's bytes as they were when the submission's shaders
    /// started, in the card's memory too: made when shader writes are
    /// first declared for the copy, and compared with the card's side, on
    /// the card, after each submission that declares some.
    before: Mutex<Option<ID3D12Resource>>,
    /// Offsets of the copy whose bytes changed on the CPU's side and have
    /// not gone to the card's side yet.
    dirty: Mutex<Vec<(usize, usize)>>,
    /// With [`relay`]: the offsets that went from `dirty` to the card's
    /// side, each with the number of the send that took it
    /// ([`card_dirty`]), kept until a fetch sent after it has been merged.
    /// Locked inside `dirty`'s lock.
    sent: Mutex<SentRuns>,
    /// Whether something was put into `dirty` since it was last taken.
    touched: std::sync::atomic::AtomicBool,
    /// The copy itself, once it is among [`CARDED`]: what [`TOUCHED`] is told.
    me: std::sync::OnceLock<std::sync::Weak<Shadow>>,
    /// The buffers' bytes (the title buffer's, rounded up to 64 KiB).
    size: u64,
}

impl Card {
    /// The rest of a copy of `size` bytes whose CPU side is `staging` (`None`:
    /// memory of ours).
    fn new(staging: Option<ID3D12Resource>, size: u64) -> Card {
        Card {
            staging,
            before: Mutex::default(),
            dirty: Mutex::default(),
            sent: Mutex::default(),
            touched: Default::default(),
            me: std::sync::OnceLock::new(),
            size,
        }
    }
}

/// With [`plain_sides`]: the card's side `on_card` gives for a copy of `size`
/// bytes, and pageable memory for its CPU side. `None` if the card's side is
/// turned down (the caller makes the copy as before) or there is no memory
/// (the card side's bytes are then counted out again; `window`: among the
/// windows').
fn plain_two(size: u64, on_card: impl FnOnce() -> Option<ID3D12Resource>, window: bool) -> Option<(ID3D12Resource, *mut u8)> {
    let buffer = on_card()?;
    match plain_memory(size) {
        Some(data) => Some((buffer, data)),
        None => {
            if window { &WINDOW_CARD_BYTES } else { &CARD_BYTES[0] }.fetch_sub(size, Ordering::Relaxed);
            None
        }
    }
}

/// Whether the host copies of big title buffers are in the card's own
/// memory (on by default since testing showed it holds: a skinning list ran
/// ten times faster on the card; `VICTORY_CARD_BUFFERS=0`
/// keeps every copy in the PC's memory, as before. Read when a copy is
/// made, so it takes a fresh start).
///
/// Every host copy was a buffer in the PC's memory that the card reads
/// and writes over the bus, so that our code can fill it and compare it.
/// The title's shaders read almost all their buffer data from a few big
/// title buffers (in a busy frame nearly all of a list's distinct ranges
/// lay in one big heap), and a skinning dispatch of ONE group of 32 threads
/// took milliseconds on the card: the time of its loads one after the
/// other, not of the arithmetic.
///
/// With the switch, a title buffer of [`card_limits`]' size or more has two
/// sides. Shaders see `Shadow::buffer`, in the card's memory. The CPU's
/// side (`Card::staging`, what `Shadow::data` maps) takes title memory as
/// before, and the ranges that changed in it are copied to the card's side
/// before each submission (`Host::card_before`). What shaders wrote is
/// found on the card: after the submission's lists a compute pass of ours
/// compares each declared range, by 64 KiB piece, with the card side's
/// bytes from before (`Card::before`), and only the pieces that differ are
/// fetched and merged into title memory, byte by byte as
/// [`Shadow::copy_back`] does (`Host::card_back`, [`Shadow::card_merge`]).
/// No snapshot is taken and nothing is compared on the CPU for such a copy.
///
/// What it assumes is what [`keeps`] assumes: shaders write a copy only in
/// ranges declared as written. A write outside them is seen by later
/// shaders, as before, and goes back to the title the next time a declared
/// range holds its piece (before: never).
pub(crate) fn cards() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_BUFFERS").is_none_or(|v| v != "0"))
}

/// Default `(min_mb, max_mb)` for [`card_limits`] chosen from the adapter's
/// local VRAM budget (`DXGI_QUERY_VIDEO_MEMORY_INFO.Budget`), in bytes.
///
/// - Unknown (`None`, e.g. WARP) or `<= 12 GiB` (8–12 GB cards, whose WDDM
///   budget is below 12 GiB): `(16, 512)` MiB, matching the 12 GB baseline.
/// - `> 12 GiB` and `< 20 GiB` (16 GB cards, whose WDDM budget is typically
///   ~13.5–15.2 GiB): `(4, 2048)` MiB.
/// - `>= 20 GiB` (24–32+ GB cards): `(1, (budget_mb / 4).min(8192))` MiB,
///   capping at 25% of local budget (at most 8 GiB) so "before" twins (up to 2x)
///   still leave headroom for textures and render targets.
fn default_card_limits_mb(local_vram_budget: Option<u64>) -> (u64, u64) {
    let Some(budget_bytes) = local_vram_budget else {
        return (16, 512);
    };
    let budget_mb = budget_bytes >> 20;
    const TWELVE_GIB_MB: u64 = 12 * 1024;
    const TWENTY_GIB_MB: u64 = 20 * 1024;
    if budget_mb <= TWELVE_GIB_MB {
        (16, 512)
    } else if budget_mb < TWENTY_GIB_MB {
        (4, 2048)
    } else {
        (1, (budget_mb / 4).min(8192))
    }
}

/// Resolve `(min_bytes, max_bytes)` from the adapter's local VRAM budget and
/// optional explicit MiB overrides from `VICTORY_CARD_BUFFERS_MIN_MB` /
/// `VICTORY_CARD_BUFFERS_MB`.
fn resolve_card_limits(
    local_vram_budget: Option<u64>,
    min_mb_override: Option<u64>,
    max_mb_override: Option<u64>,
) -> (u64, u64) {
    const MIB: u64 = 1 << 20;
    let (default_min_mb, default_max_mb) = default_card_limits_mb(local_vram_budget);
    let min_bytes = min_mb_override.unwrap_or(default_min_mb).saturating_mul(MIB).max(MIB);
    let max_bytes = max_mb_override.unwrap_or(default_max_mb).saturating_mul(MIB);
    (min_bytes, max_bytes)
}

/// The smallest title buffer whose copy goes to the card's memory, and the
/// most bytes of such copies (their "before" twins not counted: a copy
/// shaders write takes its size twice), both in bytes:
/// `VICTORY_CARD_BUFFERS_MIN_MB` and `VICTORY_CARD_BUFFERS_MB`.
/// Defaults scale with the adapter's local VRAM budget (16 MiB / 512 MiB on
/// `<= 12 GiB` budgets, 4 MiB / 2048 MiB on 16 GB cards, 1 MiB / up to 8192 MiB
/// on `>= 20 GiB` budgets), and explicit env vars always override.
fn card_limits() -> (u64, u64) {
    static LIMITS: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *LIMITS.get_or_init(|| {
        let env_mb = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok());
        let vram_budget = crate::host::host().and_then(|h| h.video_memory()).map(|[budget, ..]| budget);
        // With plain CPU sides (`plain_sides`) a copy on the card costs the
        // PC's shared memory nothing, so every title buffer from 1 MiB goes
        // there while the card has room (`card_room_for`'s lines, unchanged):
        // of the bytes the CPU compared each frame to find shader writes,
        // most lay in copies under 16 MiB. A setting wins.
        let min_mb = env_mb("VICTORY_CARD_BUFFERS_MIN_MB").or_else(|| plain_sides().then_some(1));
        let (mut min_bytes, max_bytes) = resolve_card_limits(vram_budget, min_mb, env_mb("VICTORY_CARD_BUFFERS_MB"));
        // `VICTORY_CARD_BUFFERS_MIN_KB` (after fxceless c36971b2) says the
        // least size in KiB, so that it can go under 1 MiB: 64 is every title
        // buffer. Copies under 1 MiB are nearly all there are and few bytes;
        // in the PC's memory every load, store and atomic a shader does on
        // them crosses the bus.
        if let Some(kib) = std::env::var("VICTORY_CARD_BUFFERS_MIN_KB").ok().and_then(|v| v.trim().parse::<u64>().ok())
            && kib > 0
        {
            min_bytes = kib << 10;
        }
        if card_all() {
            min_bytes = 0;
        }
        tracing::info!(
            vram_budget_mb = vram_budget.map(|b| b >> 20),
            card_buffers_min_kb = min_bytes >> 10,
            card_buffers_max_mb = max_bytes >> 20,
            "card buffer limits"
        );
        (min_bytes, max_bytes)
    })
}

/// Bytes alive of copies' card sides, and of their "before" twins.
static CARD_BYTES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether the texture queue leaves room on the card for the card copies
/// of title buffers that are not made yet
/// (`VICTORY_CARD_ROOM_FOR_BUFFERS=1`; off by default).
///
/// The copies are made in one burst when a scene loads (nearly all within
/// two seconds, right before its first frame), and [`card_for`] makes one
/// only while the card is under eight tenths of its budget. That held as
/// long as the textures picked by index filled the card after the burst.
/// Since the texture queue keeps packed neighbours it fills the card while
/// the scene loads: with the card nearly full at the burst almost no copy
/// was made, the CPU looked for shader writes in twenty times the bytes,
/// and the frame took half as long again.
///
/// With the switch, the texture queue's rule (`resource::room`) counts the
/// part of [`card_limits`]' second number that no copy has taken yet as
/// used, and a copy may be made up to nine tenths of the budget: the room
/// it takes was kept for it. After the burst what is kept is what the
/// burst left of the limit.
///
/// On by default (`VICTORY_CARD_ROOM_FOR_BUFFERS=0`: off, as before). With it on only a third of the copies
/// were made at first: the copies and the scene's render targets arrive in the same first frame and raced for what
/// was left under the line, and a copy turned down is not asked for again (`lookup` asks once), while its
/// room went on being kept. So now: the texture
/// queue also keeps room for the targets (`resource::targets_room_kept`),
/// a copy is made up to 97 hundredths of the budget (its room was kept),
/// and the room of a copy turned down is given up ([`CARD_REFUSED`]).
fn card_room_kept_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_ROOM_FOR_BUFFERS").is_none_or(|v| v != "0"))
}

/// Title buffers big enough for a copy in the card's memory that were
/// turned down for want of room, since the start, and their bytes: their
/// copies stay in the PC's memory for as long as the title keeps the
/// buffers, so no room is kept for them any more.
static CARD_REFUSED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The bytes of the card's memory the texture queue leaves free for card
/// copies of title buffers not made yet ([`card_room_kept_on`]): 0 with
/// the switch off or without card copies.
pub(crate) fn card_room_kept() -> u64 {
    if !card_room_kept_on() || !cards() {
        return 0;
    }
    // Not more than such copies came to so far, whatever they may come to:
    // on a card of 24 GB a quarter of its budget was kept for them,
    // gigabytes that never came, and no texture was made any more with
    // gigabytes of the card free (passes refused, surfaces black).
    const SEEN: u64 = 1 << 30;
    card_limits().1.min(SEEN).saturating_sub(CARD_BYTES[0].load(Ordering::Relaxed) + CARD_REFUSED[1].load(Ordering::Relaxed))
}

/// The copies in the card's memory.
static CARDED: Mutex<Vec<std::sync::Weak<Shadow>>> = Mutex::new(Vec::new());

/// With [`touched_list`]: the copies of [`CARDED`] something was put into
/// the `dirty` of since [`card_dirty`] last took them, each once.
static TOUCHED: Mutex<Vec<std::sync::Weak<Shadow>>> = Mutex::new(Vec::new());

/// `shadow`, a copy in the card's memory, is one of [`CARDED`].
fn carded(shadow: &Arc<Shadow>) {
    if let Some(card) = &shadow.card {
        touch_register(&card.touched, &card.me, Arc::downgrade(shadow), touched_list().then_some(&TOUCHED));
    }
    CARDED.lock().unwrap_or_else(|e| e.into_inner()).push(Arc::downgrade(shadow));
}

/// A copy's `touched` flag was set (`flag`); with `list` it is told there
/// once, if it is registered (`me`): only the taker clears the flag, so a
/// copy is on a list that has not been taken whenever something waits in it.
fn touch_mark<T>(flag: &std::sync::atomic::AtomicBool, me: &std::sync::OnceLock<std::sync::Weak<T>>, list: Option<&Mutex<Vec<std::sync::Weak<T>>>>) {
    if !flag.swap(true, Ordering::AcqRel)
        && let Some(list) = list
        && let Some(me) = me.get()
    {
        list.lock().unwrap_or_else(|e| e.into_inner()).push(me.clone());
    }
}

/// The copies of `carded` still alive stay in it, the rest go; those whose
/// handle (`handle_of`) was never set (put there other than by [`carded`])
/// are given it and returned, for what waits in them to be taken.
fn prune_and_heal<T>(
    carded: &Mutex<Vec<std::sync::Weak<T>>>,
    handle_of: impl Fn(&Arc<T>) -> Option<&std::sync::OnceLock<std::sync::Weak<T>>>,
) -> Vec<Arc<T>> {
    let mut lost = Vec::new();
    carded.lock().unwrap_or_else(|e| e.into_inner()).retain(|weak| {
        let Some(copy) = weak.upgrade() else { return false };
        if handle_of(&copy).is_some_and(|me| me.set(weak.clone()).is_ok()) {
            lost.push(copy);
        }
        true
    });
    lost
}

/// A copy is registered as `me`. One touched BEFORE it was registered set
/// its flag without being told anywhere (it had no `me` yet), and every
/// later touch found the flag set: it is told now, or its changes never went
/// to the card (a title's first pictures stayed black). A copy told twice is
/// taken once: the taker clears the flag the first time.
fn touch_register<T>(
    flag: &std::sync::atomic::AtomicBool,
    me: &std::sync::OnceLock<std::sync::Weak<T>>,
    weak: std::sync::Weak<T>,
    list: Option<&Mutex<Vec<std::sync::Weak<T>>>>,
) {
    let _ = me.set(weak);
    if let Some(list) = list
        && flag.load(Ordering::Acquire)
        && let Some(me) = me.get()
    {
        list.lock().unwrap_or_else(|e| e.into_inner()).push(me.clone());
    }
}

/// Whether the copies in the card's memory that changed are told as they
/// change ([`TOUCHED`]), and [`card_dirty`] takes those (`VICTORY_CARD_TOUCHED`,
/// on unless `0`; `0`: it looks at every copy in the card's memory, as
/// before).
///
/// Every submission looked at all of them, thousands, each made strong and
/// asked whether it changed, under a lock: in a profile of a run in an open
/// area 1.7 ms a frame of the submitting thread's time, which is the frame's.
/// What is taken is the same, by the copies' numbers (the order of their
/// making, as the list's was).
fn touched_list() -> bool {
    crate::toggled!("VICTORY_CARD_TOUCHED")
}

/// Since the last frame line: bytes copied to card sides and the ranges
/// they were; pieces compared on the card, pieces fetched and their
/// bytes; the waits for the card the fetches added and their microseconds.
pub(crate) static CARD_STATS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// [`CARD_STATS`], taken; then the copies in the card's memory, their
/// bytes and their "before" twins' bytes.
pub(crate) fn card_stats() -> [u64; 10] {
    let mut out = [0u64; 10];
    for (i, stat) in CARD_STATS.iter().enumerate() {
        out[i] = stat.swap(0, Ordering::Relaxed);
    }
    {
        use victory_pipeline::report::Figure as F;
        crate::runreport::sync(&[
            (F::SyncUpCardSidesBytes, out[0]),
            (F::SyncBackCardPieces, out[2]),
            (F::SyncBackCardFetchedBytes, out[4]),
        ]);
    }
    out[7] = CARDED.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|w| w.strong_count() > 0).count() as u64;
    out[8] = CARD_BYTES[0].load(Ordering::Relaxed)
        + WINDOW_CARD_BYTES.load(Ordering::Relaxed)
        + WINDOW_MAPPED_BYTES.load(Ordering::Relaxed);
    out[9] = CARD_BYTES[1].load(Ordering::Relaxed);
    out
}

/// The bytes of the hashes kept on the card for a copy of `size` bytes: 16
/// for each 64 KiB piece (a copy that does not start on a piece boundary
/// has one piece more).
pub(crate) fn card_hash_bytes(size: u64) -> u64 {
    (size / PIECE as u64 + 2) * 16
}

/// A buffer of `size` bytes in the card's memory for a title buffer's
/// copy, if the copy is to be there: [`cards`] is on, the size is within
/// [`card_limits`] and below 1 GiB (the compare counts in 32 bits), and the
/// host has what it takes (`Host::card_ready`).
fn card_for(size: u64) -> Option<ID3D12Resource> {
    let there = card_room_for(size);
    if there.is_some() || !card_all() || size >= 1 << 30 {
        return there;
    }
    // Two sides all the same, the card's in the PC's memory.
    let host = host()?;
    if !cards() || !host.card_ready() {
        return None;
    }
    let (buffer, _) = {
        let _as = crate::host::SharedAs::new(crate::host::NewMemory::SharedTitleCopy);
        host.shared_buffer(size)?
    };
    CARD_BYTES[0].fetch_add(size, Ordering::Relaxed);
    Some(buffer)
}

/// Whether every title buffer's copy has two sides, however small
/// (`VICTORY_CARD_ALL=1`; off by default).
///
/// A copy with one side, in the PC's memory, is what the card reads while
/// our refreshes write it: a submission that is prepared changes it under
/// the ones in the air ahead of it. The title's CPU does not write what they
/// still read, but its own buffer copies are done by us at preparing
/// (`crate::host::send` has the order of those right for copies with two
/// sides), and so are the bytes put in beside shaders' writes.
fn card_all() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_ALL").is_some_and(|v| v == "1"))
}

/// [`card_for`] in the card's own memory.
fn card_room_for(size: u64) -> Option<ID3D12Resource> {
    if !cards() {
        return None;
    }
    let (least, most) = card_limits();
    if size < least || size >= 1 << 30 {
        return None;
    }
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    // Only while the card has room: with this copy on it, a fifth of the
    // budget the system gives us must still be free. Copies are made when
    // a scene loads, before the textures fill the card; the texture
    // queue's own rule (`resource::room`: nine tenths of the budget) counts
    // them, so the card's use stays where it was and the textures' share
    // shrinks by the copies' bytes, at most `card_limits`' second number.
    // (With `card_room_kept_on` the texture queue kept this copy's room
    // free, and the copy may go up to the queue's own line.)
    // As the budget governor places what may go either way, under that line
    // (`host::budget::card_has_room`).
    let hundredths = if card_room_kept_on() { 97 } else { 80 };
    let memory = host.video_memory();
    if let Some([budget, used, ..]) = memory
        && !crate::host::budget::card_has_room(memory, size, hundredths)
    {
        // Said, with the numbers it was decided by (no line named the
        // copies that were not made). The first 64, then every 32nd.
        let n = CARD_REFUSED[0].fetch_add(1, Ordering::Relaxed) + 1;
        let bytes = CARD_REFUSED[1].fetch_add(size, Ordering::Relaxed) + size;
        if n <= 64 || n.is_multiple_of(32) {
            tracing::info!(
                "no card copy for a title buffer of {} KiB: the card has {} MB in use of a budget of {} MB and a copy is made up to \
                 {} MB; the copies made hold {} MB of at most {} MB; {} buffers turned down so far ({} MB), frame {}",
                size >> 10,
                used >> 20,
                budget >> 20,
                (budget / 100 * hundredths) >> 20,
                CARD_BYTES[0].load(Ordering::Relaxed) >> 20,
                most >> 20,
                n,
                bytes >> 20,
                crate::frame::current()
            );
        }
        return None;
    }
    if CARD_BYTES[0].fetch_add(size, Ordering::Relaxed) + size > most {
        CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
        return None;
    }
    let buffer = host.uav_buffer(size);
    match &buffer {
        // Its bytes are on the CPU's side too: the system's normal priority
        // unless `VICTORY_RESIDENCY_CARD_COPIES` moves it sooner
        // (`crate::host::residency`).
        Some(b) => host.hint_residency(&[(b, crate::host::Host::card_copy_residency())]),
        None => {
            CARD_BYTES[0].fetch_sub(size, Ordering::Relaxed);
        }
    }
    buffer
}

/// The most bytes of windows outside buffers whose copies go to the card's
/// memory (`VICTORY_CARD_WINDOWS_MB`; 0, the default, none).
///
/// Windows are two thirds of the PC memory the card shares (hundreds of
/// windows, gigabytes), and every draw that takes vertices, indices or
/// constants from the title's own allocator reads them over the bus.
/// Shaders write none of them ("0.0 MB compared in 0 ranges of
/// windows"), so a window on the card needs only what a card copy has
/// already: the CPU's side takes title memory as before, and what changed
/// in it goes up before each submission. No hashes, no compare, no fetch,
/// unless a shader does declare a write to it one day.
///
/// A window goes to the card while there is room under this number and
/// while a fifth of the card's budget is free, as title buffers do
/// (`card_for`): textures keep their room, and once they have filled the
/// card later windows stay where they are. The CPU's side stays in the PC's
/// memory, so the memory shared with the card does not shrink by this
/// alone; what moves is what shaders read.
fn window_card_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_CARD_WINDOWS_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0) << 20
    })
}

/// Bytes alive of windows' card sides ([`window_card_most`]).
static WINDOW_CARD_BYTES: AtomicU64 = AtomicU64::new(0);

/// A buffer in the card's memory for a window of `size` bytes, if it is to
/// be there ([`window_card_most`]).
fn window_card_for(size: u64) -> Option<ID3D12Resource> {
    let there = window_room_for(size);
    if there.is_some() || !windows_own() || !cards() {
        return there;
    }
    // Two sides all the same, the card's in the PC's memory.
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    let (buffer, _) = {
        let _as = crate::host::SharedAs::new(crate::host::NewMemory::SharedWindow);
        host.shared_buffer(size)?
    };
    WINDOW_CARD_BYTES.fetch_add(size, Ordering::Relaxed);
    Some(buffer)
}

/// The most bytes of windows outside buffers that lie in the card's memory
/// and are filled by the CPU through the bus (`VICTORY_WINDOWS_BAR_MB`; 0, the
/// default, none): one buffer (`D3D12_HEAP_TYPE_GPU_UPLOAD`), no CPU's side, no
/// copy to send and no list of changes, unlike [`window_card_most`]. The CPU
/// only writes them, as no shader is declared to write a window; if one were,
/// its snapshot and compare would read through the bus, right but slow. In a
/// captured frame the lists take 26 ms of the card instead of 29, the frame 32
/// instead of 36; filling them costs the CPU what it did.
///
/// Windows go there while a fifth of the card's budget is free, as with
/// [`window_room_for`], which this comes before.
fn window_mapped_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_WINDOWS_BAR_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0) << 20
    })
}

/// Bytes alive of windows in card memory the CPU maps.
static WINDOW_MAPPED_BYTES: AtomicU64 = AtomicU64::new(0);

/// A buffer for a window of `size` bytes in card memory the CPU maps, if it is
/// to be there ([`window_mapped_most`]).
fn window_mapped_for(size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    let most = window_mapped_most();
    if most == 0 {
        return None;
    }
    let host = host()?;
    if let Some([budget, used, ..]) = host.video_memory()
        && used + size > budget / 10 * 8
    {
        return None;
    }
    if WINDOW_MAPPED_BYTES.fetch_add(size, Ordering::Relaxed) + size > most {
        WINDOW_MAPPED_BYTES.fetch_sub(size, Ordering::Relaxed);
        return None;
    }
    let made = host.mapped_card_buffer(size, true);
    if made.is_none() {
        WINDOW_MAPPED_BYTES.fetch_sub(size, Ordering::Relaxed);
    }
    made
}

/// Whether windows outside buffers have two sides too, so that submissions
/// in the air read the bytes they were prepared with (`VICTORY_WINDOWS_OWN=1`;
/// off by default: it takes the windows' bytes again, gigabytes, and what
/// changes in them under submissions in the air is what the
/// title's CPU writes, which it does not while they read it).
fn windows_own() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WINDOWS_OWN").is_some_and(|v| v == "1"))
}

/// [`window_card_for`] in the card's own memory.
fn window_room_for(size: u64) -> Option<ID3D12Resource> {
    let most = window_card_most();
    if most == 0 || !cards() {
        return None;
    }
    let host = host()?;
    if !host.card_ready() {
        return None;
    }
    if let Some([budget, used, ..]) = host.video_memory()
        && used + size > budget / 10 * 8
    {
        return None;
    }
    if WINDOW_CARD_BYTES.fetch_add(size, Ordering::Relaxed) + size > most {
        WINDOW_CARD_BYTES.fetch_sub(size, Ordering::Relaxed);
        return None;
    }
    let buffer = host.uav_buffer(size);
    match &buffer {
        // As a title buffer's card side (`card_room_for`).
        Some(b) => host.hint_residency(&[(b, crate::host::Host::card_copy_residency())]),
        None => {
            WINDOW_CARD_BYTES.fetch_sub(size, Ordering::Relaxed);
        }
    }
    buffer
}

/// What went up, by send: its number, and the offsets, in order and joined
/// (a refresh sends thousands of runs of a few words).
#[derive(Default)]
struct SentRuns(Vec<(u64, Vec<(usize, usize)>)>);

impl SentRuns {
    #[cfg(test)]
    fn note(&mut self, number: u64, ranges: Vec<(usize, usize)>) {
        self.note_joined(number, joined(ranges));
    }

    /// `ranges` are in order and joined.
    fn note_joined(&mut self, number: u64, ranges: Vec<(usize, usize)>) {
        if ranges.is_empty() {
            return;
        }
        match self.0.iter_mut().find(|s| s.0 == number) {
            Some((_, all)) => *all = joined([std::mem::take(all), ranges].concat()),
            None => self.0.push((number, ranges)),
        }
    }

    /// Sends up to `number` are of no use any more.
    fn forget(&mut self, number: u64) {
        self.0.retain(|s| s.0 > number);
    }

    /// Adds to `out` what sends after `number` took of `[from, to)`.
    fn near(&self, number: u64, from: usize, to: usize, out: &mut Vec<(usize, usize)>) {
        for (_, ranges) in self.0.iter().filter(|s| s.0 > number) {
            let first = ranges.partition_point(|r| r.1 <= from);
            out.extend(ranges[first..].iter().take_while(|r| r.0 < to).copied());
        }
    }

    #[cfg(test)]
    fn of(all: &[(usize, usize, u64)]) -> SentRuns {
        let mut sent = SentRuns::default();
        for &(a, b, number) in all {
            sent.note(number, vec![(a, b)]);
        }
        sent
    }
}

/// The copies in the card's memory whose CPU side changed since they were
/// last asked: each with the changed offsets, in order and joined where
/// they touch. The ranges are taken: the caller copies them to the card's
/// side (`Host::card_before`).
///
/// With [`relay`], `sent_as` is the number of the send that takes them
/// (`crate::host`'s order of the queue): each range is noted with it, in
/// the same lock that took it, so that a merge of pieces fetched before
/// that send knows the card did not hold these bytes yet
/// ([`Shadow::card_merge_relay`]). Notes of sends that every fetch still to
/// be merged came after are dropped.
pub(crate) fn card_dirty(sent_as: u64) -> Vec<(Arc<Shadow>, Vec<(usize, usize)>)> {
    let mut out = Vec::new();
    let fetched = RELAY_FETCHED.load(Ordering::Acquire);
    let take = |shadow: Arc<Shadow>, out: &mut Vec<(Arc<Shadow>, Vec<(usize, usize)>)>| {
        let ranges = shadow
            .card
            .as_ref()
            .filter(|c| c.touched.swap(false, Ordering::AcqRel))
            .map(|c| {
                let mut dirty = c.dirty.lock().unwrap_or_else(|e| e.into_inner());
                // (Of a sparse window: only what lies in tiles with memory.)
                let ranges = shadow.sparse_clip(joined(std::mem::take(&mut *dirty)));
                if relay() {
                    let mut sent = c.sent.lock().unwrap_or_else(|e| e.into_inner());
                    sent.forget(fetched);
                    sent.note_joined(sent_as, ranges.clone());
                }
                ranges
            })
            .unwrap_or_default();
        if !ranges.is_empty() {
            out.push((shadow, ranges));
        }
    };
    if touched_list() {
        let touched = std::mem::take(&mut *TOUCHED.lock().unwrap_or_else(|e| e.into_inner()));
        for shadow in touched.iter().filter_map(std::sync::Weak::upgrade) {
            take(shadow, &mut out);
        }
        // What [`CARDED`] holds of copies gone is let go now and then; and a
        // copy found there without its own handle (put there other than by
        // [`carded`]) is never told when it changes: it is given its handle,
        // what waits in it is taken now, and the log says so once. (Sparse
        // windows were put there so, and a title's first pictures stayed
        // black.)
        static CALLS: AtomicU64 = AtomicU64::new(0);
        if CALLS.fetch_add(1, Ordering::Relaxed).is_multiple_of(64) {
            let lost = prune_and_heal(&CARDED, |shadow: &Arc<Shadow>| shadow.card.as_ref().map(|c| &c.me));
            if !lost.is_empty() {
                static SAID: std::sync::Once = std::sync::Once::new();
                SAID.call_once(|| {
                    tracing::warn!(copies = lost.len(), "copies in the card's memory were not registered to be told of changes: registered now");
                });
                for shadow in lost {
                    take(shadow, &mut out);
                }
            }
        }
        // By the copies' numbers: the order of their making, as near that
        // of [`CARDED`] as threads that make copies at once allow.
        out.sort_unstable_by_key(|(shadow, _)| shadow.id);
        return out;
    }
    CARDED.lock().unwrap_or_else(|e| e.into_inner()).retain(|weak| {
        let Some(shadow) = weak.upgrade() else {
            return false;
        };
        take(shadow, &mut out);
        true
    });
    out
}

/// Diagnostics (`crate::host::upcheck`, nothing in the air): copies whose
/// pages the write watch and the guards hold for unchanged since they were
/// taken, compared with title memory, `most` bytes a call in turn. `say` gets
/// the copy, the title address of a page that is not the same, the words that
/// differ and the first of them (its address, the copy's value, title
/// memory's). Returns the bytes compared.
pub(crate) fn stale_pages(most: usize, say: &mut dyn FnMut(&Shadow, usize, usize, (usize, u32, u32))) -> usize {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut all: Vec<Arc<Shadow>> = buffers_read().values().filter_map(|e| e.shadow.clone()).collect();
    all.extend(LOOSE.read().unwrap_or_else(|e| e.into_inner()).values().cloned());
    all.retain(|s| s.place.is_none() && s.watched.load(Ordering::Relaxed) == 1);
    all.sort_by_key(|s| s.id);
    let next = NEXT.load(Ordering::Relaxed);
    let turn = all.partition_point(|s| s.id < next);
    let mut done = 0;
    let mut title = vec![0u8; PAGE];
    for shadow in all[turn..].iter().chain(&all[..turn]) {
        if done >= most {
            NEXT.store(shadow.id, Ordering::Relaxed);
            break;
        }
        let (start, end) = (shadow.start as usize, (shadow.start + shadow.len) as usize);
        // (What it finds written stays noted for the next refresh.)
        let Some((_, written)) = crate::watch::writes(start, end, true) else {
            continue;
        };
        let written: std::collections::HashMap<usize, u64> = written.into_iter().collect();
        let copied = shadow.copied.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for (i, &at) in copied.iter().enumerate() {
            let page = start / PAGE + i;
            if at == 0 || written.get(&page).is_some_and(|&w| w > at) {
                continue;
            }
            let (lo, hi) = ((page * PAGE).max(start), ((page + 1) * PAGE).min(end));
            let title = &mut title[..hi - lo];
            if !crate::host::read_into(lo as *const u8, title) {
                continue;
            }
            done += hi - lo;
            // SAFETY: inside the mapping; nothing is in the air and the
            // submission lock is held.
            let held = unsafe { std::slice::from_raw_parts(shadow.data.add(lo - start).cast_const(), hi - lo) };
            if held == title {
                continue;
            }
            let word = |b: &[u8], k: usize| u32::from_le_bytes([b[k], b[k + 1], b[k + 2], b[k + 3]]);
            let differ: Vec<usize> = (0..(hi - lo) & !3).step_by(4).filter(|&k| word(held, k) != word(title, k)).collect();
            // Written meanwhile: not stale, and the next refresh sees it.
            let again = crate::watch::writes(lo, hi, true).is_none_or(|(_, w)| w.iter().any(|&(p, w)| p == page && w > at));
            if let Some(&k) = differ.first()
                && !again
            {
                say(shadow, lo, differ.len(), (lo + k, word(held, k), word(title, k)));
            }
        }
    }
    done
}

/// Copies of memory (from, to, bytes: apart), on several threads if they are
/// many.
pub(crate) fn copy_all(copies: Vec<(usize, usize, usize)>) {
    let bytes: usize = copies.iter().map(|c| c.2).sum();
    if bytes > 4 << 20 {
        wide(copy_jobs(copies, WIDE_JOB));
        return;
    }
    for (src, dst, len) in copies {
        // SAFETY: the caller's ranges.
        unsafe { std::ptr::copy_nonoverlapping(src as *const u8, dst as *mut u8, len) };
    }
}

/// A title buffer copy was done on the CPU into `[dst, dst + len)`: all of it
/// goes up to the copies in the card's memory that hold it, whether their
/// CPU side held the same before or not. Left out is what shaders in the air
/// may be writing (such a copy waits for them, or is done on the card).
pub(crate) fn send_copied(dst: usize, len: usize) {
    for shadow in carded_copies() {
        let (start, end) = (shadow.start as usize, (shadow.start + shadow.len) as usize);
        let (from, to) = (dst.max(start), (dst + len).min(end));
        if from >= to {
            continue;
        }
        let busy: Vec<(usize, usize)> =
            shadow.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().copied().filter(|&(a, b)| a < to && b > from).collect();
        for (a, b) in outside(from, to, busy) {
            shadow.copy(a, b);
        }
    }
}

/// The copies in the card's memory (diagnostics: `crate::host::upcheck`).
pub(crate) fn carded_copies() -> Vec<Arc<Shadow>> {
    CARDED.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(std::sync::Weak::upgrade).collect()
}

/// Ranges in order, those that overlap or touch as one.
fn joined(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    // (The sort that finds what is in order already: they come as a few
    // stretches of tens of thousands in order, put behind one another.)
    ranges.sort();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (from, to) in ranges {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    out
}

/// Runs of pieces to hash again (`Host::card_before`), those that overlap
/// or touch as one, in order: every piece of `runs` is in the result once
/// and no other piece is. Ranges sent up lie close together (hundreds a
/// frame), and each had a pass of its own over its pieces,
/// so a piece that held several ranges was hashed once for each.
pub(crate) fn joined_piece_runs(mut runs: Vec<CardSpan>) -> Vec<CardSpan> {
    runs.sort_unstable_by_key(|r| r.first);
    let mut out: Vec<CardSpan> = Vec::new();
    for run in runs {
        match out.last_mut() {
            Some(last) if run.first <= last.first + last.pieces => {
                last.pieces = last.pieces.max(run.first + run.pieces - last.first);
                last.to = last.to.max(run.to);
            }
            _ => out.push(run),
        }
    }
    out
}

/// A declared range of a copy in the card's memory, as the compare on the
/// card takes it: its offsets in the copy, its first 64 KiB piece (pieces
/// are cut at multiples of 64 KiB of title memory; piece 0 holds offset
/// 0), how many pieces hold it, and where the copy starts in piece 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardSpan {
    pub(crate) from: u32,
    pub(crate) to: u32,
    pub(crate) first: u32,
    pub(crate) pieces: u32,
    pub(crate) skew: u32,
}

/// [`CardSpan`] for offsets `[from, to)` (`from < to`) of a copy of title
/// memory from `start` on.
fn card_span_of(start: usize, from: usize, to: usize) -> CardSpan {
    let pieces = pieces_of(start, from, to);
    CardSpan {
        from: from as u32,
        to: to as u32,
        first: pieces.start as u32,
        pieces: pieces.len() as u32,
        skew: (start % PIECE) as u32,
    }
}

/// The offsets of piece `i` of `span` that lie in the span, for a copy of
/// `len` bytes of title memory from `start` on: what is fetched and merged
/// of a piece the compare found differing.
fn card_piece_of(start: usize, len: usize, span: &CardSpan, i: u32) -> (usize, usize) {
    let (lo, hi) = piece_at(start, len, (span.first + i) as usize);
    (lo.max(span.from as usize), hi.min(span.to as usize))
}

/// The offsets [`Shadow::card_hashed`] gives, for a card's buffer of `size`
/// bytes for title memory from `start` on.
fn card_hashed_of(start: usize, size: usize, piece: usize) -> (usize, usize) {
    let (lo, hi) = piece_at(start, size, piece);
    (lo & !15, hi.next_multiple_of(16))
}

#[cfg(test)]
mod card_tests {
    use super::{CardSpan, PIECE, card_hashed_of, card_piece_of, card_span_of, joined, joined_piece_runs};

    /// Joined runs hold every piece of the runs given, once, and no other.
    #[test]
    fn piece_runs_join_without_losing_or_adding_pieces() {
        let run = |first: u32, pieces: u32| CardSpan {
            from: first * 65536,
            to: (first + pieces) * 65536,
            first,
            pieces,
            skew: 7,
        };
        let runs = vec![run(40, 1), run(3, 2), run(4, 1), run(5, 3), run(40, 1), run(9, 1), run(41, 2), run(100, 1)];
        let mut wanted: Vec<u32> = runs.iter().flat_map(|r| r.first..r.first + r.pieces).collect();
        wanted.sort_unstable();
        wanted.dedup();
        let joined = joined_piece_runs(runs);
        let got: Vec<u32> = joined.iter().flat_map(|r| r.first..r.first + r.pieces).collect();
        assert_eq!(got, wanted);
        assert_eq!(joined.iter().map(|r| (r.first, r.pieces)).collect::<Vec<_>>(), [(3, 5), (9, 1), (40, 3), (100, 1)]);
        assert!(joined.iter().all(|r| r.skew == 7));
        assert!(joined_piece_runs(Vec::new()).is_empty());
    }

    /// The offsets the compare's shader takes for a piece (`CARD_COMPARE`
    /// in host.rs), before it widens them to 16 bytes.
    fn shader_piece(span: &CardSpan, i: u32) -> (u32, u32) {
        let piece = span.first + i;
        let lo = piece * 65536;
        let lo = if lo > span.skew { lo - span.skew } else { 0 };
        let hi = (piece + 1) * 65536 - span.skew;
        (lo.max(span.from), hi.min(span.to))
    }

    /// The pieces of a span cover it without gaps, and the shader's
    /// arithmetic names the same bytes as ours.
    #[test]
    fn the_shader_and_the_merge_cut_the_same_pieces() {
        for start in [0usize, 4096, PIECE - 16, PIECE, 3 * PIECE + 0x1f00, 0xd_b790_df00] {
            let len = 5 * PIECE + 4096;
            for (from, to) in [(0, len), (0, 1), (16, PIECE), (PIECE - 4, PIECE + 4), (2 * PIECE, len), (12345, 4 * PIECE + 7)] {
                let span = card_span_of(start, from, to);
                let mut at = from;
                for i in 0..span.pieces {
                    let (lo, hi) = card_piece_of(start, len, &span, i);
                    assert_eq!(lo, at, "{start:#x} {from} {to} piece {i}");
                    assert!(hi > lo && hi - lo <= PIECE);
                    assert_eq!(shader_piece(&span, i), (lo as u32, hi as u32), "{start:#x} {from} {to} piece {i}");
                    at = hi;
                }
                assert_eq!(at, to, "{start:#x} {from} {to}");
            }
        }
    }

    /// Changed ranges are joined where they overlap or touch, and only there.
    /// What is fetched of a piece to hash it is what the shader hashes.
    #[test]
    fn a_piece_is_hashed_here_as_on_the_card() {
        for start in [0usize, 0x10_0000, 0xd_5edb_c780, 0x12_3456_7008] {
            for size in [1usize << 16, 5 << 16, 0x20_0000] {
                let span = card_span_of(start, 0, size);
                for i in 0..span.pieces {
                    // As `CARD_COMPARE` has it.
                    let (piece, skew, size) = (span.first + i, span.skew, size as u32);
                    let lo = (piece * 65536).saturating_sub(skew);
                    let hi = ((piece + 1) * 65536 - skew).min(size);
                    let shader = (lo & !15, (hi + 15) & !15);
                    let here = card_hashed_of(start, size as usize, piece as usize);
                    assert_eq!((here.0 as u32, here.1 as u32), shader, "start {start:#x} size {size:#x} piece {piece}");
                }
            }
        }
    }

    #[test]
    fn ranges_join_where_they_touch() {
        assert_eq!(joined(vec![(8, 12), (0, 4), (4, 6), (10, 20), (30, 31)]), [(0, 6), (8, 20), (30, 31)]);
        assert!(joined(Vec::new()).is_empty());
    }
}

/// Whether the copy-back of what shaders wrote runs on a thread of its own,
/// beside the submitting thread and outside the submission lock
/// (`VICTORY_RELAY=1` or `2`; off by default; not with kept snapshots,
/// [`keeps`]). `crate::host::relay` says what it does; here it changes
/// what a copy keeps:
///
/// - the ranges shaders may be writing are counted per submission
///   ([`Flights`]): a range two flights declared stays closed to refreshes
///   until both have been copied back;
/// - the merge of what the card wrote never stores into memory the card
///   may be writing ([`merge_piece`]): what it learns goes into title
///   memory and into the copy's reference (the snapshot, or the CPU's side
///   of a copy in the card's memory), under that reference's lock;
/// - what goes up to a copy in the card's memory is numbered
///   ([`card_dirty`]), so that a merge can tell the title's bytes the card
///   had not received from bytes the card wrote.
pub(crate) fn relay() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // On by default (stage 2, `crate::host::relay_exact`); `VICTORY_RELAY=0`
    // turns it off, `=1` asks for the first stage.
    // The crate's own tests run without it unless they ask: several of
    // them look at title memory right after a submission, which the
    // relay's landing thread may still be writing.
    *ON.get_or_init(|| std::env::var("VICTORY_RELAY").map_or(!cfg!(test), |v| v == "1" || v == "2") && !keeps())
}

/// The submission being prepared (its number among those started): what
/// [`Shadow::writing`] counts a declared range for ([`Flights`]).
static PREPARED: AtomicU64 = AtomicU64::new(0);

/// A submission's preparing begins (`crate::host`, under the submission
/// lock).
pub(crate) fn preparing(number: u64) {
    PREPARED.store(number, Ordering::Relaxed);
}

/// With [`relay`]: the number of the last send of changed ranges to the
/// card (`crate::host`'s order of the queue) that every fetch still to be
/// merged came after. Notes of sends up to it are of no use any more.
static RELAY_FETCHED: AtomicU64 = AtomicU64::new(0);

/// A fetch sent after send `number` is the oldest one that may still be
/// merged ([`RELAY_FETCHED`]).
pub(crate) fn relay_fetched(number: u64) {
    RELAY_FETCHED.fetch_max(number, Ordering::AcqRel);
}

/// With [`relay`]: how many submissions that are not copied back yet
/// declared each range shaders may be writing (range, count, the last
/// submission that declared it).
///
/// Without it a range declared by two flights was one entry, and the end
/// of the first flight's copy-back removed it while the second was still
/// writing: the next refresh would have put title bytes over what the
/// second flight's shaders were writing.
#[derive(Default)]
struct Flights(std::collections::HashMap<(usize, usize), (u32, u64)>);

impl Flights {
    /// Submission `number` declares `range`: counted once for it, however
    /// often it declares it.
    fn declare(&mut self, range: (usize, usize), number: u64) {
        let f = self.0.entry(range).or_insert((0, number));
        if f.0 == 0 || f.1 != number {
            *f = (f.0 + 1, number);
        }
    }

    /// One submission that declared `ranges` (each once) is copied back:
    /// the ranges no other submission still holds, in order.
    fn done(&mut self, ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
        let mut free = Vec::new();
        for range in ranges {
            match self.0.get_mut(range) {
                Some(f) if f.0 > 1 => f.0 -= 1,
                Some(_) => {
                    self.0.remove(range);
                    free.push(*range);
                }
                // Not counted (declared before anything counted): free.
                None => free.push(*range),
            }
        }
        free.sort_unstable();
        free
    }
}

/// The relay's merge of a stretch of a copy ([`relay`]). `now` is what the
/// card's memory holds, read once; `held` is the copy's reference for the
/// stretch (its snapshot, or the CPU's side of a copy in the card's
/// memory): what the card's memory held when it was last looked at;
/// `title` is title memory as just read. Every byte the card changed
/// (`now` differs from `held`) goes into `title` and into `held`; every
/// other byte of both stays as it is, so a byte the title wrote and the
/// card did not keeps the title's value. Whether `title` changed.
///
/// Nothing is stored into `now`'s source: the card may be writing it for a
/// later flight at this moment, and a store there, even of the value just
/// read, could undo that write. (The merge of a waited-for submission
/// stores every byte of a differing stretch back into the copy.)
fn merge_piece(now: &[u8], held: &mut [u8], title: &mut [u8]) -> bool {
    let mut differs = 0u8;
    for ((n, h), t) in now.iter().zip(held.iter_mut()).zip(title.iter_mut()) {
        let wrote = if *n != *h { 0xffu8 } else { 0 };
        let merged = (*t & !wrote) | (*n & wrote);
        differs |= merged ^ *t;
        *t = merged;
        *h = (*h & !wrote) | (*n & wrote);
    }
    differs != 0
}

/// `[from, to)` without the ranges of `skip`, in order.
fn outside(from: usize, to: usize, mut skip: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    skip.sort_unstable();
    let mut out = Vec::new();
    let mut at = from;
    for (a, b) in skip {
        if b <= at {
            continue;
        }
        if a >= to {
            break;
        }
        if a > at {
            out.push((at, a));
        }
        at = at.max(b);
    }
    if at < to {
        out.push((at, to));
    }
    out
}

#[cfg(test)]
mod relay_tests {
    use super::{Flights, changed_runs, merge_piece, outside};

    /// A range two flights declared is free only when both are done, in
    /// either order; a submission that declares it many times counts once.
    #[test]
    fn a_range_stays_closed_until_every_flight_that_declared_it_is_done() {
        let (a, b) = ((0x1000, 0x2000), (0x1800, 0x3000));
        let mut flights = Flights::default();
        for _ in 0..3 {
            flights.declare(a, 7);
        }
        flights.declare(b, 7);
        flights.declare(a, 8);
        // Flight 7 lands: `a` is still flight 8's, `b` was only flight 7's.
        assert_eq!(flights.done(&[a, b]), vec![b]);
        // Declared again meanwhile by a third.
        flights.declare(a, 9);
        assert_eq!(flights.done(&[a]), vec![]);
        assert_eq!(flights.done(&[a]), vec![a]);
        assert!(flights.0.is_empty());
        // The later flight first: the same.
        flights.declare(a, 1);
        flights.declare(a, 2);
        assert_eq!(flights.done(&[a]), vec![]);
        assert_eq!(flights.done(&[a]), vec![a]);
        // A range never counted is free at once.
        assert_eq!(flights.done(&[b]), vec![b]);
    }

    /// The merge moves exactly the bytes the card changed, into title
    /// memory and into the reference, and stores nothing else.
    #[test]
    fn the_merge_stores_only_what_the_card_changed() {
        let held0: Vec<u8> = (0..200u32).map(|i| (i * 5 + 1) as u8).collect();
        let mut now = held0.clone();
        for at in [0usize, 3, 4, 5, 64, 199] {
            now[at] ^= 0x33;
        }
        // The title wrote other bytes meanwhile, and one the card wrote too.
        let mut title = held0.clone();
        for at in [1usize, 5, 100] {
            title[at] = 0xee;
        }
        let title0 = title.clone();
        let mut held = held0.clone();
        assert!(merge_piece(&now, &mut held, &mut title));
        for at in 0..200 {
            if now[at] != held0[at] {
                assert_eq!((title[at], held[at]), (now[at], now[at]), "the card's byte at {at}");
            } else {
                assert_eq!((title[at], held[at]), (title0[at], held0[at]), "untouched at {at}");
            }
        }
        // Again with nothing new: nothing changes and nothing is reported.
        let (title1, held1) = (title.clone(), held.clone());
        assert!(!merge_piece(&now, &mut held, &mut title));
        assert_eq!((title, held), (title1, held1));
    }

    #[test]
    fn ranges_are_cut_out() {
        assert_eq!(outside(10, 50, vec![]), vec![(10, 50)]);
        assert_eq!(outside(10, 50, vec![(0, 10), (50, 60)]), vec![(10, 50)]);
        assert_eq!(outside(10, 50, vec![(30, 35), (0, 12), (34, 40), (48, 99)]), vec![(12, 30), (40, 48)]);
        assert_eq!(outside(10, 50, vec![(0, 99)]), vec![]);
    }

    /// A model of a copy in the PC's memory under the relay: the card
    /// writes `copy` directly; `snap` is the snapshot; `title` is title
    /// memory. Flight A and flight B declare overlapping ranges and both
    /// are in the air; the title's CPU writes in between and its bytes are
    /// put in beside the flights' (`merge_under_writes`: into the copy and
    /// the snapshot); A lands while B is still writing; then B lands.
    #[test]
    fn two_flights_overlapping_ranges_and_a_cpu_write_in_between() {
        const N: usize = 64;
        let base: Vec<u8> = (0..N as u32).map(|i| i as u8).collect();
        let (mut copy, mut title) = (base.clone(), base.clone());
        // A declares [0, 40), B declares [24, 64): each byte's snapshot is
        // taken when the first range that holds it is declared.
        let (a, b) = ((0usize, 40usize), (24usize, 64usize));
        let mut snap = base.clone();
        // The card runs A: writes 4..12 and 30..34.
        for at in (4..12).chain(30..34) {
            copy[at] = 0xa0;
        }
        // The title's CPU writes 8..10 (over A's bytes), 20 and 50, after
        // A's refresh: the next submission's preparing finds them against
        // the snapshot and puts them in, into the copy and the snapshot.
        for at in [8usize, 9, 20, 50] {
            title[at] = 0x77;
        }
        for (at, n) in changed_runs(&title, &snap) {
            copy[at..at + n].copy_from_slice(&title[at..at + n]);
            snap[at..at + n].copy_from_slice(&title[at..at + n]);
        }
        // The card starts B: it has written 32..36 so far, over A's 32..34.
        for at in 32..36 {
            copy[at] = 0xb0;
        }
        // A lands (B still on the card): its range is merged. The copy is
        // read once and not written.
        let seen = copy.clone();
        {
            let mut t = title[a.0..a.1].to_vec();
            assert!(merge_piece(&seen[a.0..a.1], &mut snap[a.0..a.1], &mut t));
            title[a.0..a.1].copy_from_slice(&t);
        }
        assert_eq!(copy, seen, "the merge stores nothing into the copy");
        // A's bytes are in title memory, except where the title wrote
        // after A's shaders did (8, 9: the title's); B's first bytes came
        // along; nothing of B's range beyond A's was touched.
        for at in (4..8).chain(10..12).chain(30..32) {
            assert_eq!(title[at], 0xa0, "A's byte at {at}");
        }
        assert_eq!((title[8], title[9], title[20], title[50]), (0x77, 0x77, 0x77, 0x77));
        for at in 32..36 {
            assert_eq!(title[at], 0xb0, "B's byte so far at {at}");
        }
        // The card finishes B: 36..44.
        for at in 36..44 {
            copy[at] = 0xb1;
        }
        // The title's CPU writes 40 after B's shader did: found against
        // the snapshot at the next preparing, which is before B lands.
        title[40] = 0x55;
        for (at, n) in changed_runs(&title[b.0..b.1], &snap[b.0..b.1]) {
            let at = at + b.0;
            copy[at..at + n].copy_from_slice(&title[at..at + n]);
            snap[at..at + n].copy_from_slice(&title[at..at + n]);
        }
        // B lands.
        let seen = copy.clone();
        {
            let mut t = title[b.0..b.1].to_vec();
            assert!(merge_piece(&seen[b.0..b.1], &mut snap[b.0..b.1], &mut t));
            title[b.0..b.1].copy_from_slice(&t);
        }
        // B's results are there, never replaced by A's older ones.
        for at in 32..36 {
            assert_eq!(title[at], 0xb0);
        }
        for at in (36..40).chain(41..44) {
            assert_eq!(title[at], 0xb1, "B's byte at {at}");
        }
        assert_eq!(title[40], 0x55, "the title wrote it last");
        // In the declared ranges the copy, the snapshot and title memory
        // now agree byte for byte: nothing is left to hand back, and
        // nothing was lost.
        assert_eq!(copy[a.0..b.1], title[a.0..b.1]);
        assert_eq!(snap[a.0..b.1], title[a.0..b.1]);
        // A third merge finds nothing.
        let mut t = title.clone();
        assert!(!merge_piece(&copy, &mut snap, &mut t));
    }

    /// A model of a copy in the card's memory under the relay: `card` is
    /// the card's side, `cpu` the CPU's side, `title` title memory. The
    /// title's changed bytes go into the CPU's side at once and up to the
    /// card with a later send; pieces fetched before that send must not
    /// take the card's older bytes there for something the card wrote.
    /// A copy touched before it is registered is told when it is registered
    /// (else its bytes never reached the card: black pictures in a run), a
    /// copy touched after is told once, and one told twice is taken once.
    #[test]
    fn a_copy_touched_before_it_is_registered_is_not_lost() {
        use super::{touch_mark, touch_register};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex, OnceLock};
        let list: Mutex<Vec<std::sync::Weak<u32>>> = Mutex::new(Vec::new());
        let taken = |list: &Mutex<Vec<std::sync::Weak<u32>>>, flag: &AtomicBool| {
            let all = std::mem::take(&mut *list.lock().unwrap());
            all.iter().filter_map(std::sync::Weak::upgrade).filter(|_| flag.swap(false, Ordering::AcqRel)).count()
        };
        // Touched first, registered after.
        let (flag, me, copy) = (AtomicBool::new(false), OnceLock::new(), Arc::new(1u32));
        touch_mark(&flag, &me, Some(&list));
        assert!(list.lock().unwrap().is_empty(), "not registered yet: nowhere to be told");
        touch_mark(&flag, &me, Some(&list));
        touch_register(&flag, &me, Arc::downgrade(&copy), Some(&list));
        assert_eq!(taken(&list, &flag), 1, "told at registration");
        // Touched again after being taken: told again, once.
        touch_mark(&flag, &me, Some(&list));
        touch_mark(&flag, &me, Some(&list));
        assert_eq!(list.lock().unwrap().len(), 1);
        assert_eq!(taken(&list, &flag), 1);
        // Registered first and never touched: not told.
        let (flag2, me2, copy2) = (AtomicBool::new(false), OnceLock::new(), Arc::new(2u32));
        touch_register(&flag2, &me2, Arc::downgrade(&copy2), Some(&list));
        assert!(list.lock().unwrap().is_empty());
        // Told twice (a touch racing the registration): taken once.
        flag2.store(true, Ordering::Release);
        touch_register(&flag2, &me2, Arc::downgrade(&copy2), Some(&list));
        list.lock().unwrap().push(me2.get().unwrap().clone());
        assert_eq!(taken(&list, &flag2), 1);
    }

    /// A copy put among the copies in the card's memory without its handle
    /// (as sparse windows once were: their changes never reached the card) is
    /// found, given its handle once and returned; gone copies are let go, and
    /// registered ones are left as they are.
    #[test]
    fn a_copy_registered_without_its_handle_is_found_and_healed() {
        use super::prune_and_heal;
        use std::sync::{Arc, Mutex, OnceLock, Weak};
        struct Copy {
            me: OnceLock<Weak<Copy>>,
        }
        let make = || Arc::new(Copy { me: OnceLock::new() });
        let (registered, stray, gone) = (make(), make(), make());
        let _ = registered.me.set(Arc::downgrade(&registered));
        let carded = Mutex::new(vec![Arc::downgrade(&registered), Arc::downgrade(&stray), Arc::downgrade(&gone)]);
        drop(gone);
        let lost = prune_and_heal(&carded, |c: &Arc<Copy>| Some(&c.me));
        assert_eq!(lost.len(), 1);
        assert!(Arc::ptr_eq(&lost[0], &stray));
        assert!(stray.me.get().is_some_and(|w| w.ptr_eq(&Arc::downgrade(&stray))));
        assert_eq!(carded.lock().unwrap().len(), 2, "the gone copy is let go");
        // Healed once: not found again.
        assert!(prune_and_heal(&carded, |c: &Arc<Copy>| Some(&c.me)).is_empty());
    }

    #[test]
    fn title_bytes_not_yet_on_the_card_are_not_taken_for_shader_writes() {
        const N: usize = 48;
        let base: Vec<u8> = (0..N as u32).map(|i| (i + 100) as u8).collect();
        let (mut card, mut cpu, mut title) = (base.clone(), base.clone(), base.clone());
        // Flight A's shaders write 10..14 on the card.
        for at in 10..14 {
            card[at] = 0xa0;
        }
        // The title's CPU writes 12 (over A's) and 30; the preparing of
        // the next submission puts both into the CPU's side and notes them
        // to go up (send 5). They are not on the card yet.
        title[12] = 0x77;
        title[30] = 0x78;
        let mut noted = Vec::new();
        for (at, n) in changed_runs(&title, &cpu) {
            cpu[at..at + n].copy_from_slice(&title[at..at + n]);
            noted.push((at, at + n, 5u64));
        }
        // A's pieces are fetched after send 4, before send 5: the fetch
        // holds A's bytes and the card's old bytes at 12 and 30.
        let fetched = card.clone();
        let fetched_after = 4u64;
        // Send 5 goes up behind it.
        for &(a, b, _) in &noted {
            card[a..b].copy_from_slice(&cpu[a..b]);
        }
        // The merge leaves out what went up after the fetch.
        let skip: Vec<(usize, usize)> = noted.iter().filter(|s| s.2 > fetched_after).map(|s| (s.0, s.1)).collect();
        let mut changed = false;
        for (a, b) in outside(0, N, skip) {
            let mut t = title[a..b].to_vec();
            changed |= merge_piece(&fetched[a..b], &mut cpu[a..b], &mut t);
            title[a..b].copy_from_slice(&t);
        }
        assert!(changed);
        // A's bytes arrived; the title's two writes stand, in title memory
        // and on both sides of the copy.
        for at in [10usize, 11, 13] {
            assert_eq!((title[at], cpu[at]), (0xa0, 0xa0));
        }
        assert_eq!((title[12], cpu[12], card[12]), (0x77, 0x77, 0x77));
        assert_eq!((title[30], cpu[30], card[30]), (0x78, 0x78, 0x78));
        assert_eq!(card, cpu);
        assert_eq!(card, title);
        // Without the leaving out, the card's old byte at 30 would have
        // been taken for a shader write and put over the title's.
        let mut wrong_title = title.clone();
        let mut wrong_cpu = cpu.clone();
        merge_piece(&fetched, &mut wrong_cpu, &mut wrong_title);
        assert_eq!(wrong_title[30], base[30]);
    }
}

/// Snapshot memory kept for reuse (already touched, so no page faults).
static POOL: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// An empty buffer with room for `n` bytes, from the pool if it has one
/// of about that size: a small copy's snapshot took the big buffer kept for
/// the big heap's, which then got another, until eight of them were
/// reserved.
fn pooled(n: usize) -> Vec<u8> {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let most = n.saturating_mul(4).max(1 << 20);
    let fit = pool
        .iter()
        .enumerate()
        .filter(|(_, v)| v.capacity() >= n && v.capacity() <= most)
        .min_by_key(|(_, v)| v.capacity())
        .map(|(i, _)| i);
    let mut v = match fit {
        Some(i) => pool.swap_remove(i),
        None => Vec::with_capacity(n),
    };
    v.clear();
    v
}

/// How many snapshot buffers are kept (`VICTORY_SNAPSHOT_POOL`; `8`: as
/// before).
///
/// A frame gives some 330 ranges of copies in the PC's memory to shaders, and
/// most are of copies of their own; with two or three frames in the air eight
/// buffers were the eight largest, and every other snapshot was memory fresh
/// from the kernel and given back to it: a tenth of the submitting thread's
/// time (`NtAllocateVirtualMemory` under [`Shadow::writing`]), and the page
/// faults of filling it.
fn snapshots_kept() -> usize {
    static MOST: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| std::env::var("VICTORY_SNAPSHOT_POOL").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1024))
}

/// Returns a snapshot buffer to the pool: at most [`snapshots_kept`] kept,
/// the largest, and of those the largest one and the next ones up to `KEPT`
/// bytes in all.
fn give_back(v: Vec<u8>) {
    const KEPT: usize = 512 << 20;
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    pool.push(v);
    pool.sort_by_key(|v| std::cmp::Reverse(v.capacity()));
    let (mut kept, mut total) = (0, 0usize);
    for v in pool.iter().take(snapshots_kept()) {
        total = total.saturating_add(v.capacity());
        if kept > 0 && total > KEPT {
            break;
        }
        kept += 1;
    }
    // (Given back to the kernel without the lock: milliseconds.)
    let gone = pool.split_off(kept);
    drop(pool);
    drop(gone);
}

const NOT_WATCHED: u8 = 2;
/// Watched, not by the kernel but by the guards, when last asked about.
const GUARDED: u8 = 3;

// Fixed-size equality compiles to two SIMD comparisons on Windows x64.
// Only the first or last unequal chunk needs a byte-wise search.
const DIFF_CHUNK: usize = 32;

/// Where `a` and `b` first differ within their common length.
fn first_difference(a: &[u8], b: &[u8]) -> Option<usize> {
    let len = a.len().min(b.len());
    let (a_chunks, a_tail) = a[..len].as_chunks::<DIFF_CHUNK>();
    let (b_chunks, b_tail) = b[..len].as_chunks::<DIFF_CHUNK>();
    let (offset, a, b) = match a_chunks.iter().zip(b_chunks).position(|(x, y)| x != y) {
        Some(i) => (i * DIFF_CHUNK, &a_chunks[i][..], &b_chunks[i][..]),
        None => (len - a_tail.len(), a_tail, b_tail),
    };
    a.iter().zip(b).position(|(x, y)| x != y).map(|i| offset + i)
}

/// Where `a` and `b` last differ within their common length.
fn last_difference(a: &[u8], b: &[u8]) -> Option<usize> {
    let len = a.len().min(b.len());
    let (a_chunks, a_tail) = a[..len].as_chunks::<DIFF_CHUNK>();
    let (b_chunks, b_tail) = b[..len].as_chunks::<DIFF_CHUNK>();
    if let Some(i) = a_tail.iter().zip(b_tail).rposition(|(x, y)| x != y) {
        return Some(len - a_tail.len() + i);
    }
    let chunk = a_chunks.iter().zip(b_chunks).rposition(|(x, y)| x != y)?;
    a_chunks[chunk]
        .iter()
        .zip(&b_chunks[chunk])
        .rposition(|(x, y)| x != y)
        .map(|i| chunk * DIFF_CHUNK + i)
}

#[cfg(test)]
mod difference_tests {
    use super::{first_difference, last_difference};

    /// The chunk searches agree with a byte-wise scan across chunk boundaries.
    #[test]
    fn differences_are_found_as_byte_by_byte() {
        let base: Vec<u8> = (0..98u32).map(|i| (i * 7 + 3) as u8).collect();
        for len in [0, 1, 31, 32, 33, 63, 64, 65, 97] {
            let a = &base[1..1 + len];
            let same = a.to_vec();
            assert_eq!(first_difference(&same, a), None);
            assert_eq!(last_difference(&same, a), None);
            for at in 0..len {
                for other in at..len {
                    let mut b = a.to_vec();
                    b[at] ^= 0x80;
                    b[other] ^= 0x01;
                    let first = a.iter().zip(&b).position(|(x, y)| x != y);
                    let last = a.iter().zip(&b).rposition(|(x, y)| x != y);
                    assert_eq!(first_difference(a, &b), first, "{len} {at} {other}");
                    assert_eq!(last_difference(a, &b), last, "{len} {at} {other}");
                }
            }
        }
    }

    #[test]
    fn differences_ignore_bytes_past_the_shorter_slice() {
        let a = [0; 65];
        let mut b = [0; 67];
        b[65] = 1;
        assert_eq!(first_difference(&a, &b), None);
        assert_eq!(last_difference(&b, &a), None);
        b[32] = 1;
        b[64] = 1;
        assert_eq!(first_difference(&b, &a), Some(32));
        assert_eq!(last_difference(&a, &b), Some(64));
    }
}

/// The unit shader writes are looked for and put back in.
const PIECE: usize = 64 << 10;

/// Calls `f` with `[from, to)` cut at multiples of [`PIECE`].
fn for_pieces_of(from: usize, to: usize, mut f: impl FnMut(usize, usize)) {
    let mut at = from;
    while at < to {
        let next = ((at / PIECE + 1) * PIECE).min(to);
        f(at, next);
        at = next;
    }
}

/// Copies `len` bytes, on several threads if they are many: a snapshot of
/// a title's big heap is 100 MB and more per submission, gigabytes a frame, and
/// one thread copies some 8 GB/s.
///
/// # Safety
/// Both ranges are valid for `len` bytes and do not overlap.
unsafe fn copy_wide(src: *const u8, dst: *mut u8, len: usize) {
    const PER_THREAD: usize = 16 << 20;
    let threads = (len / PER_THREAD).clamp(1, 6);
    if threads == 1 {
        // SAFETY: the caller's.
        unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
        return;
    }
    let (src, dst, each) = (src as usize, dst as usize, len.div_ceil(threads));
    std::thread::scope(|s| {
        for i in 0..threads {
            let at = (i * each).min(len);
            let n = each.min(len - at);
            s.spawn(move || {
                // SAFETY: a part of the caller's ranges.
                unsafe { std::ptr::copy_nonoverlapping((src + at) as *const u8, (dst + at) as *mut u8, n) };
            });
        }
    });
}

/// Whether the snapshots of a submission's shader-written ranges, and the
/// compare that finds what the shaders wrote, run on several threads
/// across ranges (`VICTORY_WIDE_BACK=1`; off by default).
///
/// Both ran range by range on the submitting thread, a range on several
/// threads only if it was 16 MiB or more. The ranges left on the CPU's side
/// since the big buffers went to the card are small and many: thousands of
/// declared ranges a frame, hundreds of MB of them compared after the card
/// ran in hundreds of pieces of work, none of 16 MiB: tens of milliseconds
/// a frame of snapshots and of comparing, one thread, bound by one core's
/// memory speed.
///
/// With the switch a submission's snapshots are noted as it is prepared
/// and taken together when its refreshes are done, just before it goes to
/// the card ([`take_snapshots`]), and the compares of everything declared
/// run together after the card ([`find_all`]), both cut into pieces of
/// work of about 1 MiB for a few threads that are kept ([`wide`]). The
/// bytes taken and the bytes compared are the same ones: a range's bytes
/// cannot change between the moment it is declared and the end of the
/// preparing (a declared range is left alone by every refresh, the title's
/// own copies write title memory and not the copy, and the card runs the
/// lists only afterwards).
pub(crate) fn wide_back() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // On by default; `VICTORY_WIDE_BACK=0` turns it off.
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_BACK").is_none_or(|v| v != "0"))
}

type Job = Box<dyn FnOnce() + Send>;

/// Threads kept for [`wide`]: what they are to do, and the word that there
/// is something.
struct Workers {
    jobs: Mutex<std::collections::VecDeque<Job>>,
    more: std::sync::Condvar,
    /// How many jobs there are, for [`spin`].
    there: std::sync::atomic::AtomicUsize,
}

/// How long a thread that has nothing to do waits awake before it sleeps,
/// in microseconds: `set` (`VICTORY_WIDE_SPIN_US`), else `older` (the
/// setting's name before, `VICTORY_WIDE_SPIN`), else 50. 0: not at all, as
/// before.
fn spin_us_of(set: Option<&str>, older: Option<&str>) -> u64 {
    const MOST_US: u64 = 2_000;
    let us = |v: Option<&str>| v.and_then(|v| v.trim().parse::<u64>().ok());
    us(set).or(us(older)).unwrap_or(50).min(MOST_US)
}

/// Waits awake until `there` says so, at most [`spin_us_of`] microseconds
/// (50 unless set): asleep, a thread is woken in 50 us and more, about a
/// hundred times a frame, and the thread that submits did what the sleepers
/// were to do (waiting for them, and doing most of the snapshots' copying
/// itself). A kept thread waits so only after a piece of
/// work it has just done: while a submission's work comes, not between
/// frames.
fn spin(there: impl Fn() -> bool) {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let most = *MOST.get_or_init(|| {
        let var = |name: &str| std::env::var(name).ok();
        spin_us_of(var("VICTORY_WIDE_SPIN_US").as_deref(), var("VICTORY_WIDE_SPIN").as_deref())
    });
    if most == 0 {
        return;
    }
    let began = std::time::Instant::now();
    while !there() && (began.elapsed().as_micros() as u64) < most {
        for _ in 0..16 {
            std::hint::spin_loop();
        }
    }
}

/// How many threads are kept for [`wide`].
fn wide_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get() / 4).clamp(2, 6)
}

fn workers() -> &'static Workers {
    static WORKERS: std::sync::OnceLock<Workers> = std::sync::OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let workers = WORKERS.get_or_init(|| Workers {
        jobs: Mutex::new(std::collections::VecDeque::new()),
        more: std::sync::Condvar::new(),
        there: std::sync::atomic::AtomicUsize::new(0),
    });
    STARTED.call_once(|| {
        for i in 0..wide_threads() {
            let _ = std::thread::Builder::new().name(format!("victory-wide-{i}")).spawn(move || {
                crate::cores::keep_helper_on_fast_cores("victory-wide");
                let workers = WORKERS.get().expect("made above");
                loop {
                    let job = {
                        // A little while awake first: the next work comes
                        // within microseconds more often than not.
                        spin(|| workers.there.load(Ordering::Acquire) > 0);
                        let mut jobs = workers.jobs.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(job) = jobs.pop_front() {
                                workers.there.fetch_sub(1, Ordering::AcqRel);
                                break job;
                            }
                            jobs = workers.more.wait(jobs).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    let _working = crate::timeline::span("a job for another thread");
                    job();
                }
            });
        }
    });
    workers
}

/// Runs `jobs` on the kept threads and on this one, and returns when all
/// of them are done. The jobs copy and compare memory; they do not panic.
fn wide(jobs: Vec<Job>) {
    if jobs.len() < 2 {
        for job in jobs {
            job();
        }
        return;
    }
    let _wide = crate::timeline::span("work spread over threads");
    wide_join(&wide_begin(jobs));
}

/// How many of a [`wide_begin`]'s jobs are left, and the word that none is.
type Left = Arc<(Mutex<usize>, std::sync::Condvar)>;

/// Gives `jobs` to the kept threads and returns: [`wide_join`] waits for them.
fn wide_begin(jobs: Vec<Job>) -> Left {
    let workers = workers();
    let left = Arc::new((Mutex::new(jobs.len()), std::sync::Condvar::new()));
    {
        let mut queue = workers.jobs.lock().unwrap_or_else(|e| e.into_inner());
        for job in jobs {
            let left = left.clone();
            workers.there.fetch_add(1, Ordering::AcqRel);
            queue.push_back(Box::new(move || {
                job();
                let mut n = left.0.lock().unwrap_or_else(|e| e.into_inner());
                *n -= 1;
                if *n == 0 {
                    left.1.notify_all();
                }
            }));
        }
    }
    workers.more.notify_all();
    left
}

/// Does jobs of the queue here (any caller's, as the kept threads do) until
/// it is empty, then waits until those of `left` are done.
fn wide_join(left: &Left) {
    let workers = workers();
    loop {
        let job = workers.jobs.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        match job {
            Some(job) => {
                workers.there.fetch_sub(1, Ordering::AcqRel);
                job()
            }
            None => break,
        }
    }
    spin(|| left.0.try_lock().is_ok_and(|n| *n == 0));
    let mut n = left.0.lock().unwrap_or_else(|e| e.into_inner());
    while *n > 0 {
        n = left.1.wait(n).unwrap_or_else(|e| e.into_inner());
    }
}

/// [`wide`], for the host's own work on host copies (a submission's
/// refreshes, the merge of what shaders wrote to card copies).
pub(crate) fn wide_run(jobs: Vec<Box<dyn FnOnce() + Send>>) {
    wide(jobs);
}

/// Calls `work` with every number under `n`, on the kept threads and on
/// this one, the next number to whichever is free: for thousands of small
/// pieces of work, where a job each ([`wide`]) is mostly the jobs' queue.
pub(crate) fn wide_each(n: usize, work: impl Fn(usize) + Send + Sync + 'static) {
    let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let work = Arc::new(work);
    let threads = (wide_threads() + 1).min(n);
    let jobs = (0..threads)
        .map(|_| {
            let (next, work) = (next.clone(), work.clone());
            Box::new(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    work(i);
                }
            }) as Job
        })
        .collect();
    wide(jobs);
}

/// About this many bytes to a piece of work for [`wide`].
const WIDE_JOB: usize = 1 << 20;

/// About this many bytes to a piece of a submission's snapshots, from the
/// setting `set` in KiB (`VICTORY_WIDE_JOB_KB`; 64 to 16,384): 256 KiB
/// unless set, `1024` as before. A submission snapshots about 9 MB: in
/// pieces of 1 MiB that is nine, and the thread that submits had taken most
/// of them before a kept thread was awake.
fn snap_job_of(set: Option<&str>) -> usize {
    let kb = set.and_then(|v| v.trim().parse::<usize>().ok()).filter(|kb| (64..=16 << 10).contains(kb));
    kb.unwrap_or(256) << 10
}

/// [`snap_job_of`] the environment, read once.
fn snap_job() -> usize {
    static BYTES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| snap_job_of(std::env::var("VICTORY_WIDE_JOB_KB").ok().as_deref()))
}

/// With [`wide_back`]: the snapshots noted while a submission is prepared
/// (from, to, bytes), taken by [`take_snapshots`].
static SNAPS: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());

/// With [`wide_back`], when a submission's refreshes are done and before
/// its lists go to the card: takes the snapshots [`Shadow::writing`] noted.
/// Nothing to do without the switch.
pub(crate) fn take_snapshots() {
    let snaps = std::mem::take(&mut *SNAPS.lock().unwrap_or_else(|e| e.into_inner()));
    if snaps.is_empty() {
        return;
    }
    wide(copy_jobs(snaps, snap_job()));
}

/// Whether a submission's snapshots ([`take_snapshots`]) are taken by the
/// kept threads while the submitting thread prepares the copies in the card's
/// memory, and waited for before anything writes a snapshot or the lists go
/// to the card (`VICTORY_SNAPSHOTS_BESIDE`, on unless `0`; `0`: taken there and
/// then, the submitting thread doing its share, as before).
///
/// The snapshots are megabytes of copying a submission: 5 ms a frame of the
/// submitting thread in a profile, most of it its own share of the copying,
/// while the kept threads stood idle through what came next (the plan of the
/// copies in the card's memory, the same again). The bytes taken are the same:
/// a declared range's bytes do not change between the end of the refreshes and
/// the lists' send (`wide_back`), the copies in the card's memory have no
/// snapshot (`Shadow::writing`), and the one thing in between that writes a
/// snapshot, the sends the lists' copies put (`Shadow::placed_copy`), comes
/// after the wait ([`Taking::wait`]).
pub(crate) fn snapshots_beside() -> bool {
    crate::toggled!("VICTORY_SNAPSHOTS_BESIDE")
}

/// A submission's snapshots being taken ([`begin_snapshots`]): done when this
/// is waited for or dropped, whichever comes first.
pub(crate) struct Taking {
    left: Option<Left>,
    began: std::time::Instant,
}

impl Taking {
    /// Waits until the snapshots are taken. The microseconds since they began
    /// and those of the wait.
    pub(crate) fn wait(mut self) -> (u64, u64) {
        self.join()
    }

    fn join(&mut self) -> (u64, u64) {
        let Some(left) = self.left.take() else {
            return (0, 0);
        };
        let beside = self.began.elapsed().as_micros() as u64;
        let waiting = std::time::Instant::now();
        let _wait = crate::timeline::span("waiting for the snapshots taken beside");
        wide_join(&left);
        let waited = waiting.elapsed().as_micros() as u64;
        BESIDE_STATS[0].fetch_add(1, Ordering::Relaxed);
        BESIDE_STATS[1].fetch_add(beside, Ordering::Relaxed);
        BESIDE_STATS[2].fetch_add(waited, Ordering::Relaxed);
        (beside + waited, waited)
    }
}

impl Drop for Taking {
    fn drop(&mut self) {
        // (The copies read and write memory the caller holds only so long.)
        self.join();
    }
}

/// Since the last frame line: submissions whose snapshots were taken beside,
/// the microseconds they were taken beside the submitting thread's work, and
/// the microseconds it then waited for them.
static BESIDE_STATS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// [`BESIDE_STATS`], taken.
pub(crate) fn snapshots_beside_taken() -> [u64; 3] {
    std::array::from_fn(|i| BESIDE_STATS[i].swap(0, Ordering::Relaxed))
}

/// [`take_snapshots`], begun on the kept threads ([`snapshots_beside`]); the
/// caller waits for them before anything writes a snapshot or the lists go
/// to the card.
pub(crate) fn begin_snapshots() -> Taking {
    let snaps = std::mem::take(&mut *SNAPS.lock().unwrap_or_else(|e| e.into_inner()));
    begin_copies(snaps, snap_job())
}

/// `copies` (from, to, bytes) begun on the kept threads in pieces of about
/// `job` bytes ([`copy_jobs`]); done when the result is waited for or
/// dropped.
fn begin_copies(copies: Vec<(usize, usize, usize)>, job: usize) -> Taking {
    let began = std::time::Instant::now();
    if copies.is_empty() {
        return Taking { left: None, began };
    }
    Taking { left: Some(wide_begin(copy_jobs(copies, job))), began }
}

/// `copies` (from, to, bytes) as pieces of work of about `job` bytes each
/// ([`snap_job`]): long ones cut, short ones together.
fn copy_jobs(copies: Vec<(usize, usize, usize)>, job: usize) -> Vec<Job> {
    let job = job.max(1);
    let mut jobs: Vec<Job> = Vec::new();
    let mut group: Vec<(usize, usize, usize)> = Vec::new();
    let mut bytes = 0;
    let flush = |group: &mut Vec<(usize, usize, usize)>, jobs: &mut Vec<Job>| {
        let group = std::mem::take(group);
        if !group.is_empty() {
            jobs.push(Box::new(move || {
                for (src, dst, len) in group {
                    // SAFETY: the caller's ranges: a host copy's mapping and
                    // its snapshot, which do not overlap.
                    unsafe { std::ptr::copy_nonoverlapping(src as *const u8, dst as *mut u8, len) };
                }
            }));
        }
    };
    for (src, dst, len) in copies {
        let mut at = 0;
        while at < len {
            let n = (job - bytes).min(len - at);
            group.push((src + at, dst + at, n));
            at += n;
            bytes += n;
            if bytes >= job {
                flush(&mut group, &mut jobs);
                bytes = 0;
            }
        }
    }
    flush(&mut group, &mut jobs);
    jobs
}

/// With [`wide_back`]: for each of `work` (a copy not in the card's memory
/// and a range `[address, end)` its shaders may have written, declared and
/// not yet done), the 64 KiB pieces that differ from the snapshot, as
/// [`Shadow::copy_back_with`] takes them; found on several threads.
pub(crate) fn find_all(work: &[(Arc<Shadow>, usize, usize)]) -> Vec<Vec<(usize, usize)>> {
    let scans = work
        .iter()
        .map(|(shadow, address, end)| {
            let (from, to) = shadow.inside(*address, end.saturating_sub(*address));
            // The snapshot's memory stays until the range is done with
            // (`copy_back_done`), which comes after this.
            match shadow.before.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                Some(before) => (shadow.data as usize, before.as_ptr() as usize, shadow.start as usize, from, to),
                None => (0, 0, 0, 0, 0),
            }
        })
        .collect();
    find_pieces(scans)
}

/// For each of `scans` (where a copy's bytes are, where its snapshot's
/// are, the title address the copy starts at, offsets from and to): the
/// 64 KiB pieces (cut at multiples of 64 KiB of title memory, as
/// [`Shadow::differing`] cuts them) of `[from, to)` whose bytes differ, as
/// (offset, bytes) in order. On several threads ([`wide`]), in pieces of
/// work of about [`WIDE_JOB`] bytes that hold whole pieces.
fn find_pieces(scans: Vec<(usize, usize, usize, usize, usize)>) -> Vec<Vec<(usize, usize)>> {
    // What a job finds: (which scan, its place among that scan's jobs, the
    // pieces).
    type Found = Vec<(usize, usize, Vec<(usize, usize)>)>;
    // A job's part of a scan: the scan, then which and place.
    type Part = (usize, usize, usize, usize, usize, usize, usize);
    let found: Arc<Mutex<Found>> = Arc::default();
    let mut jobs: Vec<Job> = Vec::new();
    let mut group: Vec<Part> = Vec::new();
    let mut bytes = 0;
    let flush = |group: &mut Vec<Part>, jobs: &mut Vec<Job>| {
        let group = std::mem::take(group);
        if group.is_empty() {
            return;
        }
        let found = found.clone();
        jobs.push(Box::new(move || {
            let mut mine: Found = Vec::with_capacity(group.len());
            for (data, before, start, from, to, which, place) in group {
                let mut pieces = Vec::new();
                let mut at = from;
                while at < to {
                    let n = (PIECE - (start + at) % PIECE).min(to - at);
                    // SAFETY: inside the copy's mapping and its snapshot
                    // (which holds the copy's bytes at the copy's offsets);
                    // nothing writes either while a submission's results
                    // are compared.
                    let (now, old) = unsafe {
                        (
                            std::slice::from_raw_parts((data + at) as *const u8, n),
                            std::slice::from_raw_parts((before + at) as *const u8, n),
                        )
                    };
                    if now != old {
                        pieces.push((at, n));
                    }
                    at += n;
                }
                mine.push((which, place, pieces));
            }
            found.lock().unwrap_or_else(|e| e.into_inner()).extend(mine);
        }));
    };
    let count = scans.len();
    for (which, (data, before, start, from, to)) in scans.into_iter().enumerate() {
        let (mut at, mut place) = (from, 0);
        while at < to {
            // Cut where pieces end, so that every job sees whole pieces.
            let room = (WIDE_JOB - bytes).max(PIECE);
            let mut next = (at + room).min(to);
            if next < to {
                next -= (start + next) % PIECE;
                if next <= at {
                    next = (at + PIECE - (start + at) % PIECE).min(to);
                }
            }
            group.push((data, before, start, at, next, which, place));
            bytes += next - at;
            place += 1;
            at = next;
            if bytes >= WIDE_JOB {
                flush(&mut group, &mut jobs);
                bytes = 0;
            }
        }
    }
    flush(&mut group, &mut jobs);
    wide(jobs);
    let mut found = std::mem::take(&mut *found.lock().unwrap_or_else(|e| e.into_inner()));
    found.sort_unstable_by_key(|f| (f.0, f.1));
    let mut out = vec![Vec::new(); count];
    for (which, _, pieces) in found {
        out[which].extend(pieces);
    }
    out
}

/// Since the last frame-rate line, of the shader-written ranges looked for
/// on the CPU (copies not in the card's memory): bytes snapshotted in
/// windows outside buffers and in title buffers' copies; bytes compared in
/// windows, in buffers' copies, and of those in copies of 1 MiB or more;
/// ranges compared in windows and in buffers' copies.
static BACK_CLASS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// For the frame-rate line: where the CPU's search for shader writes goes
/// (per frame). A copy of a title buffer can go to the card's memory,
/// where the card does the search (`VICTORY_CARD_BUFFERS_MIN_MB`); a
/// window outside buffers cannot as the code stands.
pub(crate) fn back_line(frames: f64) {
    let c = BACK_CLASS.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let d = DECLARED.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    {
        use victory_pipeline::report::Figure as F;
        crate::runreport::sync(&[
            (F::SyncBackDeclaredBytes, d[1] + d[3]),
            (F::SyncBackSnapshotBytes, c[0] + c[1]),
            (F::SyncBackComparedBytes, c[2] + c[3]),
        ]);
    }
    let c: Vec<f64> = c.iter().map(|&c| c as f64 / frames).collect();
    let d = d.map(|c| c as f64 / frames);
    if c.iter().all(|&v| v == 0.0) {
        return;
    }
    let mb = |v: f64| v / (1 << 20) as f64;
    tracing::info!(
        "shader writes looked for on the CPU per frame: {:.1} MB compared in {:.0} ranges of windows outside buffers ({:.1} MB \
         snapshotted), {:.1} MB in {:.0} ranges of title buffers' copies ({:.1} MB snapshotted), of them {:.1} MB in copies \
         of 1 MiB or more (VICTORY_CARD_BUFFERS_MIN_MB=1 would have the card look there)",
        mb(c[2]),
        c[5],
        mb(c[0]),
        mb(c[3]),
        c[6],
        mb(c[1]),
        mb(c[4]),
    );
    tracing::info!(
        "shader writes declared by draws and dispatches per frame (each declaration, repeats counted): {:.0} through root \
         views, {:.1} MB (a root view has no size: to the end of its buffer, VICTORY_ROOT_UAV_MB), {:.0} through views in \
         tables, {:.1} MB",
        d[0],
        mb(d[1]),
        d[2],
        mb(d[3]),
    );
}

/// Since the last frame-rate line: shader writes declared through root
/// views (count, bytes) and through unordered views in tables (count,
/// bytes), as the draws and dispatches declare them (`crate::draw`). Whether
/// a narrower declaration would pay depends on which of them holds the
/// bytes compared for nothing: a root view's range is the rest of its
/// buffer whatever its shaders write, a table's view its own range.
static DECLARED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// A draw or dispatch declares `len` bytes written through a root view
/// (`root`) or a view in a table.
pub(crate) fn declared(root: bool, len: u64) {
    let at = if root { 0 } else { 2 };
    DECLARED[at].fetch_add(1, Ordering::Relaxed);
    DECLARED[at + 1].fetch_add(len, Ordering::Relaxed);
}

#[cfg(test)]
mod wide_tests {
    use super::{Job, PIECE, WIDE_JOB, begin_copies, copy_jobs, find_pieces, snap_job_of, spin_us_of, wide};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Every job runs once, however many there are, and `wide` returns
    /// only when all have.
    #[test]
    fn all_jobs_run_before_wide_returns() {
        for n in [0usize, 1, 2, 7, 300] {
            let ran = Arc::new(AtomicUsize::new(0));
            let jobs: Vec<Job> = (0..n)
                .map(|i| {
                    let ran = ran.clone();
                    Box::new(move || {
                        ran.fetch_add(i + 1, Ordering::Relaxed);
                    }) as Job
                })
                .collect();
            wide(jobs);
            assert_eq!(ran.load(Ordering::Relaxed), n * (n + 1) / 2, "{n} jobs");
        }
    }

    /// Copies cut into jobs copy every byte once: long ones, short ones
    /// and empty ones.
    #[test]
    fn copies_cut_into_jobs_copy_the_same_bytes() {
        let len = 3 * WIDE_JOB + 12345;
        let src: Vec<u8> = (0..len).map(|i| (i * 31 + i / 977) as u8).collect();
        let mut dst = vec![0u8; len];
        let (s, d) = (src.as_ptr() as usize, dst.as_mut_ptr() as usize);
        // Ranges of the buffer, each to the same offsets of the other.
        let cuts = [0, 1, 1, 4096, 70_000, WIDE_JOB + 3, 2 * WIDE_JOB + 3, 2 * WIDE_JOB + 9, len];
        let copies: Vec<(usize, usize, usize)> = cuts.windows(2).map(|w| (s + w[0], d + w[0], w[1] - w[0])).collect();
        let jobs = copy_jobs(copies, WIDE_JOB);
        assert!(jobs.len() >= 3);
        wide(jobs);
        assert!(src == dst);
    }

    /// Snapshots are byte for byte the same whatever the size of a piece of
    /// work (256 KiB, and 1 MiB as before), for ranges of odd sizes around
    /// it: one byte less, as many, one more, several pieces and a rest, and
    /// short ones that share a piece; nothing outside a range is written, and
    /// the pieces of work are as many as the bytes need.
    #[test]
    fn snapshots_are_the_same_bytes_for_any_size_of_job() {
        let small = snap_job_of(None);
        assert_eq!((small, snap_job_of(Some("1024")), snap_job_of(Some(" 64 "))), (256 << 10, WIDE_JOB, 64 << 10));
        // Not a size: the default.
        for bad in ["", "x", "0", "63", "16385", "-1"] {
            assert_eq!(snap_job_of(Some(bad)), small, "{bad:?}");
        }
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut sizes: Vec<usize> = Vec::new();
        for job in [small, WIDE_JOB] {
            sizes.extend([job - 1, job, job + 1, job / 2 + 1, 2 * job - 1, 2 * job + 1, 3 * job + 12345]);
        }
        sizes.extend([0, 1, 3, 4095, 4097, 65_537]);
        // About 9 MB in 40 ranges, as a submission has, of odd sizes too.
        sizes.extend((0..21).map(|_| 1 + (next() as usize) % (400 << 10)));
        assert_eq!(sizes.len(), 41);
        // Each range in a place of its own, with a gap before the next that
        // no copy may touch.
        const GAP: usize = 29;
        let total: usize = sizes.iter().map(|n| n + GAP).sum();
        let src: Vec<u8> = (0..total).map(|_| next() as u8).collect();
        let mut places = Vec::new();
        let mut at = 0;
        for &n in &sizes {
            places.push((at, n));
            at += n + GAP;
        }
        let mut wanted = vec![0xa5u8; total];
        for &(at, n) in &places {
            wanted[at..at + n].copy_from_slice(&src[at..at + n]);
        }
        let bytes: usize = sizes.iter().sum();
        let mut taken: Vec<Vec<u8>> = Vec::new();
        for job in [small, WIDE_JOB, 64 << 10, 1, 4097] {
            // (A job of one byte or of 4097: only that the cut is right
            // anywhere; too many pieces of work for all the ranges.)
            let places: Vec<(usize, usize)> =
                if job < 64 << 10 { places.iter().copied().filter(|p| p.1 < 70_000).collect() } else { places.clone() };
            let mut dst = vec![0xa5u8; total];
            let (s, d) = (src.as_ptr() as usize, dst.as_mut_ptr() as usize);
            let jobs = copy_jobs(places.iter().map(|&(at, n)| (s + at, d + at, n)).collect(), job);
            if job >= 64 << 10 {
                assert_eq!(jobs.len(), bytes.div_ceil(job), "pieces of {job}");
            }
            wide(jobs);
            if job >= 64 << 10 {
                assert!(dst == wanted, "pieces of {job}");
                taken.push(dst);
            } else {
                assert!(places.iter().all(|&(at, n)| dst[at..at + n] == src[at..at + n]), "pieces of {job}");
                let untouched = |&(at, n): &(usize, usize)| dst[at + n..at + n + GAP].iter().all(|&b| b == 0xa5);
                assert!(places.iter().all(untouched), "pieces of {job}");
            }
        }
        // The two ways of the switch, and a third: the same bytes.
        assert!(taken.windows(2).all(|w| w[0] == w[1]));
    }

    /// Snapshots taken beside other work (`VICTORY_SNAPSHOTS_BESIDE`) are
    /// byte for byte those taken there and then (the switch off): waited for,
    /// or only dropped, and with other spread work run by the caller in
    /// between (the plan of the copies in the card's memory does some).
    #[test]
    fn snapshots_taken_beside_are_the_snapshots_taken_there_and_then() {
        let job = snap_job_of(None);
        let sizes = [0usize, 1, 4095, job - 1, job, job + 1, 3 * job + 12345, 70_001, 2 * job + 9];
        const GAP: usize = 17;
        let total: usize = sizes.iter().map(|n| n + GAP).sum();
        let src: Vec<u8> = (0..total).map(|i| (i * 131 + i / 4093) as u8).collect();
        let mut places = Vec::new();
        let mut at = 0;
        for &n in &sizes {
            places.push((at, n));
            at += n + GAP;
        }
        let copies = |dst: &mut Vec<u8>| -> Vec<(usize, usize, usize)> {
            let (s, d) = (src.as_ptr() as usize, dst.as_mut_ptr() as usize);
            places.iter().map(|&(at, n)| (s + at, d + at, n)).collect()
        };
        // The switch off: there and then.
        let mut there = vec![0x5au8; total];
        wide(copy_jobs(copies(&mut there), job));
        // On, waited for.
        let mut waited = vec![0x5au8; total];
        begin_copies(copies(&mut waited), job).wait();
        // On, with other spread work done by the caller before, and only
        // dropped.
        let mut dropped = vec![0x5au8; total];
        let other_src = vec![7u8; 3 * WIDE_JOB];
        let mut other_dst = vec![0u8; 3 * WIDE_JOB];
        {
            let _taking = begin_copies(copies(&mut dropped), job);
            let (s, d) = (other_src.as_ptr() as usize, other_dst.as_mut_ptr() as usize);
            wide(copy_jobs(vec![(s, d, other_src.len())], WIDE_JOB));
        }
        assert!(other_src == other_dst);
        assert!(there == waited && waited == dropped);
        // Every range taken, and nothing between them touched.
        assert!(places.iter().all(|&(at, n)| there[at..at + n] == src[at..at + n]));
        assert!(places.iter().all(|&(at, n)| there[at + n..at + n + GAP].iter().all(|&b| b == 0x5a)));
        // Nothing to take: nothing begun, nothing waited for.
        assert_eq!(begin_copies(Vec::new(), job).wait(), (0, 0));
    }

    /// The time a thread waits awake: 50 us unless set, the setting's older
    /// name still read, 0 for not at all, and never longer than 2 ms.
    #[test]
    fn the_wait_awake_is_50_us_unless_set() {
        assert_eq!(spin_us_of(None, None), 50);
        assert_eq!(spin_us_of(Some("0"), None), 0);
        assert_eq!(spin_us_of(Some(" 120 "), Some("7")), 120);
        assert_eq!(spin_us_of(None, Some("7")), 7);
        assert_eq!(spin_us_of(Some("x"), None), 50);
        assert_eq!(spin_us_of(Some("1000000"), None), 2_000);
    }

    /// The time 9 MB of snapshots in 40 ranges take in pieces of 256 KiB and
    /// of 1 MiB, with the wait awake as the environment sets it
    /// (`VICTORY_WIDE_SPIN_US`). Ignored by default; run it with
    /// `cargo test -p victory-gpu --release --lib snapshots_bench -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn snapshots_bench() {
        const RANGES: usize = 40;
        const EACH: usize = 9 * (1 << 20) / RANGES + 4097;
        let src: Vec<u8> = (0..RANGES * EACH).map(|i| (i * 31 + i / 977) as u8).collect();
        let mut dst = vec![0u8; RANGES * EACH];
        let (s, d) = (src.as_ptr() as usize, dst.as_mut_ptr() as usize);
        for job in [snap_job_of(None), WIDE_JOB, snap_job_of(None), WIDE_JOB] {
            let mut times: Vec<u128> = (0..200)
                .map(|_| {
                    let copies = (0..RANGES).map(|i| (s + i * EACH, d + i * EACH, EACH)).collect();
                    let began = std::time::Instant::now();
                    wide(copy_jobs(copies, job));
                    let us = began.elapsed().as_micros();
                    // (About what lies between two of a submission's.)
                    std::thread::sleep(std::time::Duration::from_micros(300));
                    us
                })
                .collect();
            times.sort_unstable();
            let (kib, median, ninetieth) = ((RANGES * EACH) >> 10, times[100], times[180]);
            let job = job >> 10;
            println!("snapshots of {RANGES} ranges, {kib} KiB in pieces of {job} KiB: median {median} us, 90th {ninetieth} us");
        }
        assert!(src == dst);
    }

    /// The pieces found on several threads are the ones a walk piece by
    /// piece finds, for copies that start anywhere in a 64 KiB piece of
    /// title memory and ranges that start and end anywhere.
    #[test]
    fn pieces_found_wide_are_those_found_one_by_one() {
        let len = 5 * WIDE_JOB / 2 + 777;
        let old: Vec<u8> = (0..len).map(|i| (i * 7 + i / 513) as u8).collect();
        let mut now = old.clone();
        // Changes: single bytes at piece edges, a run across two pieces,
        // the last byte, and nothing in between.
        for at in [0usize, 1, PIECE - 1, PIECE, 3 * PIECE + 5, WIDE_JOB - 1, WIDE_JOB, WIDE_JOB + PIECE / 2, 2 * WIDE_JOB + 9, len - 1] {
            now[at] ^= 0x5a;
        }
        for byte in &mut now[9 * PIECE - 40..9 * PIECE + 40] {
            *byte ^= 0x01;
        }
        let (data, before) = (now.as_ptr() as usize, old.as_ptr() as usize);
        let mut scans = Vec::new();
        let mut wanted = Vec::new();
        for start in [0usize, 4096, PIECE - 16, 0xd_b790_df00] {
            for (from, to) in [(0, len), (0, 1), (1, 2), (PIECE - 1, PIECE + 1), (3 * PIECE, 3 * PIECE), (12345, len - 1), (WIDE_JOB - 3, 2 * WIDE_JOB + 10)] {
                scans.push((data, before, start, from, to));
                let mut pieces = Vec::new();
                let mut at = from;
                while at < to {
                    let n = (PIECE - (start + at) % PIECE).min(to - at);
                    if now[at..at + n] != old[at..at + n] {
                        pieces.push((at, n));
                    }
                    at += n;
                }
                wanted.push(pieces);
            }
        }
        // A scan of nothing (a range whose snapshot is gone).
        scans.push((0, 0, 0, 0, 0));
        wanted.push(Vec::new());
        assert_eq!(find_pieces(scans), wanted);
    }
}

/// What [`Shadow::copy_back`] does with a piece that differs from the
/// snapshot: `host` is the copy's bytes there, `old` the snapshot's. From
/// the first byte that differs to the last, title memory is read into
/// `title` (scratch, sized to that stretch) by `read` (the stretch's offset
/// in the piece, where to), the GPU's bytes are put in and `host` takes the
/// result. The stretch's offset in the piece and its length if that changed
/// title memory; none if nothing differs or title memory is not there.
/// `runs` takes the runs of the stretch (offsets into `title`, lengths)
/// whose bytes are the GPU's and differ from the title's as read: only
/// those are to be written, so a title write that lands between the read
/// and the write elsewhere in the stretch stays (upstream VIctory #2009).
/// `mask` is scratch.
fn back_piece(
    host: &mut [u8],
    old: &[u8],
    title: &mut Vec<u8>,
    mask: &mut Vec<u8>,
    runs: &mut Vec<(usize, usize)>,
    read: impl FnOnce(usize, &mut [u8]) -> bool,
) -> Option<(usize, usize)> {
    runs.clear();
    // From the first byte that differs to the last: title memory is read
    // and written there only (a shader that sets a few words of a piece
    // cost a read, a walk and a write of all 64 KiB of it).
    let first = first_difference(host, old)?;
    let last = last_difference(host, old).unwrap_or(first);
    let n = last + 1 - first;
    let (host, old) = (&mut host[first..=last], &old[first..=last]);
    title.clear();
    title.resize(n, 0);
    if !read(first, title) {
        return None;
    }
    // Title memory with the GPU's bytes put in; the copy takes the title's
    // bytes in turn.
    // Without a branch, so the loop runs many bytes at a time: the GPU's
    // byte where the copy's byte is not what it was before the submission
    // and the title left its byte as it was, else the title's. (With the
    // two searches above this was tens of milliseconds a frame.)
    // Where the shader and the title both changed a byte while the GPU ran,
    // the title's stays: the shader computed its byte from the copy's older
    // data (one cleared a bit of a record the title had already replaced,
    // and copying it back broke the title's object: an access violation
    // through offset; PalmVIDev e0b70476, VIctory f39c6c2).
    mask.clear();
    mask.resize(n, 0);
    let mut differs = 0u8;
    for (((t, h), o), m) in title.iter_mut().zip(host.iter_mut()).zip(old).zip(mask.iter_mut()) {
        let gpu = if (*h != *o) & (*t == *o) { 0xffu8 } else { 0 };
        let merged = (*t & !gpu) | (*h & gpu);
        *m = merged ^ *t;
        differs |= *m;
        *t = merged;
        *h = merged;
    }
    if differs == 0 {
        return None;
    }
    let mut i = 0;
    while i < n {
        while i < n && mask[i] == 0 {
            i += 1;
        }
        let start = i;
        while i < n && mask[i] != 0 {
            i += 1;
        }
        if i > start {
            runs.push((start, i - start));
        }
    }
    Some((first, n))
}

/// Since the last frame-rate line, of [`Shadow::merge_under_writes`]: pages
/// compared, changed runs put in, and their bytes.
static MERGED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Why [`Shadow::merge_under_writes`] last left the caller to wait.
static STALE_WHY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Since the last frame-rate line: how often [`Shadow::merge_under_writes`]
/// left the caller to wait, by why (the places of [`stale_why`]); then the
/// ranges and bytes of memory nothing watches that it compared whole
/// instead ([`under_unwatched_bytes`]). In every build: the log of a run
/// without diagnostics said how long the submitting thread waited for
/// "title memory changed under shader writes", and nothing of why.
static STALE_LEFT: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

fn note_stale(why: usize) {
    STALE_WHY.store(why, Ordering::Relaxed);
    STALE_LEFT[why.min(3)].fetch_add(1, Ordering::Relaxed);
}

/// [`STALE_LEFT`], taken.
pub(crate) fn stale_left() -> [u64; 6] {
    std::array::from_fn(|i| STALE_LEFT[i].swap(0, Ordering::Relaxed))
}

/// The bytes of memory that is not write-watched (nor guarded) that one
/// submission's [`Shadow::merge_under_writes`] compares whole, page by
/// page, where flights' shaders may write it and the submission refreshes
/// it (`VICTORY_UNDER_UNWATCHED_MB`, MiB; 0, the default: none, the
/// flights are waited for as before).
///
/// Of such memory nothing says which pages the title wrote, so a range of
/// it under a flight's declared writes was always left to a wait: the
/// submitting thread stood until the flights that declared it had landed,
/// most of the card's work of a frame each time. The refresh of that
/// memory copies all of it outside the declared ranges anyway; inside
/// them each page is compared with the copy's reference (its CPU side, or
/// the snapshot), as a page the journal names is, and only the bytes that
/// differ go in. Within the budget; a range past what is left of it waits
/// as before.
///
/// What changes when it is on: as with the pages the journal names
/// (`crate::host::late_exact`), the title's bytes of such memory reach a
/// copy in the PC's memory while a flight's shaders may read it there (a
/// copy in the card's memory takes them in the next submission's sends, behind the
/// flight), and a byte both wrote is the title's if the shader wrote it
/// first. Off by default until a run has compared both.
pub(crate) fn under_unwatched_bytes() -> usize {
    static MB: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MB.get_or_init(|| std::env::var("VICTORY_UNDER_UNWATCHED_MB").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
        << 20
}

/// [`STALE_WHY`] in words (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn stale_why() -> &'static str {
    const WHY: [&str; 4] = [
        "the memory is not watched",
        "the journal does not say what was written",
        "more changed runs than a submission sends up",
        "no snapshot",
    ];
    WHY[STALE_WHY.load(Ordering::Relaxed).min(3)]
}

/// [`MERGED`], taken.
pub(crate) fn merged_stats() -> [u64; 3] {
    let merged = [0, 1, 2].map(|i| MERGED[i].swap(0, Ordering::Relaxed));
    use victory_pipeline::report::Figure as F;
    crate::runreport::sync(&[(F::SyncUpUnderWritesPages, merged[0]), (F::SyncUpUnderWritesBytes, merged[2])]);
    merged
}

/// The runs of bytes where `now` differs from `was` (of one length), as
/// (offset, bytes) in order: every differing byte is in a run and no equal
/// byte is.
fn changed_runs(now: &[u8], was: &[u8]) -> Vec<(usize, usize)> {
    let n = now.len().min(was.len());
    let mut runs = Vec::new();
    let mut i = 0;
    while i < n {
        // Equal bytes, many at a time while they last (a page looked at
        // under a flight's writes hardly ever differs at all).
        while i + 512 <= n && now[i..i + 512] == was[i..i + 512] {
            i += 512;
        }
        while i + 8 <= n && now[i..i + 8] == was[i..i + 8] {
            i += 8;
        }
        while i < n && now[i] == was[i] {
            i += 1;
        }
        if i >= n {
            break;
        }
        let first = i;
        while i < n && now[i] != was[i] {
            i += 1;
        }
        runs.push((first, i - first));
    }
    runs
}

/// The kernel's page.
const KERNEL_PAGE: usize = 4096;

/// Whether a refresh looks if what counts as written is only what a landing
/// put there, and then sends nothing of it up (`VICTORY_LAND_ECHO=0`: it copies
/// and sends it, as before).
///
/// What shaders wrote comes down, goes into title memory and into the CPU's
/// side of the copy alike. In memory the kernel watches that is a write like
/// any other (it cannot be told as the guards' blocks can, `crate::land`), and
/// the next refresh of it copied the pages and sent them up again: megabytes a frame of
/// one copy whose pieces were all fetched and all sent. Only pages a
/// landing was noted in are compared, 4 KiB at a time: a page that is not the
/// same goes up whole, as before, and so does every other.
fn land_echo() -> bool {
    crate::toggled!("VICTORY_LAND_ECHO")
}

/// Since the last frame-rate line: bytes found to be a landing's alone, and
/// bytes a landing was noted in that were the title's too.
pub(crate) static ECHO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether a refresh of a copy in the card's memory takes, and sends up,
/// the dwords that title memory changed and no others
/// (`VICTORY_SEND_CHANGED=1`; off: the 64 KiB pages written since it last
/// took them, whole). Off: with it a scene lost its indirect light and its
/// geometry was wrong, and without it the same scene was right.
///
/// A page that counts as written is mostly not the title's doing, or not all
/// of it: a word the title wrote, and around it what shaders wrote and the
/// title never touched; or only what the relay put into title memory, which
/// the card and the CPU's side hold already ([`Shadow::card_merge_relay`]).
/// Sent up whole, such a page goes over whatever the card holds there that
/// did not come back yet, or never will (a write through a view nobody
/// declared): what stood on the card, newer, was gone.
///
/// What it rests on: the CPU's side is what the card's side was last known
/// to hold, for every range no shader may be writing (no refresh touches
/// the others). So a dword goes up only if title memory holds another value
/// of it than the CPU's side, which then holds it too; title memory is read
/// once, what is compared is what is stored and sent. Dwords, not bytes:
/// no shader writes less, and the title's bytes beside a changed one in its
/// dword are those the CPU's side holds.
///
/// A page never taken goes up whole as long as no shader's write was ever
/// declared for the copy. After that it is compared as any other: the CPU's
/// side and the card's began as zeros, both.
///
/// What it cannot know: that the title wrote a value over the same value.
/// Where a shader wrote in between, through a view nobody declared, the
/// shader's stays.
fn send_changed() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        #[cfg(feature = "diagnostics")]
        if crate::copystat::mode() != 0 {
            return false;
        }
        std::env::var_os("VICTORY_SEND_CHANGED").is_some_and(|v| v != "0")
    })
}

/// Since the last frame-rate line, of pages taken into copies in the
/// card's memory ([`send_changed`]): bytes compared, those of pages that
/// held the same, bytes to go up, and the runs they are.
static SEND: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// [`SEND`], taken.
#[cfg(feature = "diagnostics")]
pub(crate) fn send_stats() -> [u64; 4] {
    [0, 1, 2, 3].map(|i| SEND[i].swap(0, Ordering::Relaxed))
}

/// Whether what shaders wrote goes into title memory run by run
/// ([`put_changed`]; on by default, `VICTORY_EXACT_BACK=0` writes the whole
/// stretch from the first changed byte to the last, as before).
pub(crate) fn exact_back() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_EXACT_BACK").is_none_or(|v| v != "0"))
}

/// Since the last frame-rate line: pieces put back by [`put_changed`], the
/// writes they took, the bytes written, and the pieces whose runs were
/// joined over bytes that had not changed.
pub(crate) static PUT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The dwords (of title memory from `at` on) where `merged` differs from
/// `title`, as (offset, bytes) in order, joined where at most `gap` bytes
/// lie between.
fn dword_runs(at: usize, title: &[u8], merged: &[u8], gap: usize) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (from, n) in changed_runs(merged, title) {
        // Shaders write dwords: the whole of each.
        let lo = ((at + from) & !3).max(at) - at;
        let hi = ((at + from + n + 3) & !3).min(at + title.len()) - at;
        match runs.last_mut() {
            Some((a, len)) if lo <= *a + *len + gap => *len = (*len).max(hi - *a),
            _ => runs.push((lo, hi - lo)),
        }
    }
    runs
}

/// [`dword_runs`] with no gap, the fast way where it can be: a frame compares
/// 12 MB this way and finds 80,000 runs.
fn word_runs(at: usize, title: &[u8], held: &[u8]) -> Vec<(usize, usize)> {
    #[cfg(target_arch = "x86_64")]
    if at.is_multiple_of(4) && title.len().is_multiple_of(4) && title.len() == held.len() && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: the processor has AVX2, and the lengths are the same.
        return unsafe { word_runs_avx2(title, held) };
    }
    dword_runs(at, title, held, 0)
}

/// # Safety
/// AVX2, and two slices of one length, whole words.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn word_runs_avx2(title: &[u8], held: &[u8]) -> Vec<(usize, usize)> {
    use std::arch::x86_64::*;
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut push = |from: usize, len: usize| match runs.last_mut() {
        Some((a, n)) if *a + *n == from => *n += len,
        _ => runs.push((from, len)),
    };
    let n = title.len();
    let mut i = 0;
    while i + 256 <= n {
        let mut differ = 0u64;
        for k in 0..8 {
            // SAFETY: inside both slices (`i + 256 <= n`).
            let same = unsafe {
                _mm256_cmpeq_epi32(
                    _mm256_loadu_si256(title.as_ptr().add(i + 32 * k).cast()),
                    _mm256_loadu_si256(held.as_ptr().add(i + 32 * k).cast()),
                )
            };
            differ |= u64::from(!_mm256_movemask_ps(_mm256_castsi256_ps(same)) as u8) << (8 * k);
        }
        while differ != 0 {
            let first = differ.trailing_zeros();
            let count = (differ >> first).trailing_ones();
            push(i + 4 * first as usize, 4 * count as usize);
            if first + count >= 64 {
                break;
            }
            differ &= u64::MAX << (first + count);
        }
        i += 256;
    }
    while i + 4 <= n {
        if title[i..i + 4] != held[i..i + 4] {
            push(i, 4);
        }
        i += 4;
    }
    runs
}

/// Whether the pages of [`Shadow::merge_under_writes`] are compared on several
/// threads (`VICTORY_UNDER_WIDE=0`: on the submitting one).
fn under_wide() -> bool {
    crate::toggled!("VICTORY_UNDER_WIDE")
}

/// What shaders wrote goes into title memory from `at` on: `title` is what
/// was read there, `merged` the same with their bytes put in. Only the
/// dwords that differ are written. The whole stretch from the first changed
/// byte to the last was: between the read and the write the title's own
/// threads, or data streamed in, may have written the bytes between (a heap
/// holds what shaders write beside what the CPU does), and those writes were
/// undone. Beside running title threads (the relay) that is a piece of
/// memory going back in time now and then: runs ended in the title decoding
/// garbage.
///
/// shortcut: a piece with very many runs has them joined over small gaps,
/// where the old race is left.
fn put_changed(at: usize, title: &[u8], merged: &[u8]) -> usize {
    crate::watch::landing(at, title.len());
    if !exact_back() {
        crate::host::write_mapped(at as *mut u8, merged.as_ptr(), merged.len());
        return merged.len();
    }
    if crate::safecopy::on() {
        PUT[0].fetch_add(1, Ordering::Relaxed);
        PUT[2].fetch_add(merged.len() as u64, Ordering::Relaxed);
        let since = crate::watch::changes();
        // SAFETY: title memory; a page of it that is not there fails the
        // put, and the rest is put page by page.
        if unsafe { crate::safecopy::put_changed(at as *mut u8, title, merged) } {
            return merged.len();
        }
        let mut from = 0;
        while from < merged.len() {
            let n = (4096 - (at + from) % 4096).min(merged.len() - from);
            let (was, now) = (&title[from..from + n], &merged[from..from + n]);
            // SAFETY: as above.
            let put = || unsafe { crate::safecopy::put_changed((at + from) as *mut u8, was, now) };
            // A page that is away only while the runtime changes a mapping
            // beside it gets its bytes when that is done.
            if !put() && !crate::watch::again_after_change(since, put) {
                crate::watch::lost("what shaders wrote", at + from, n);
            }
            from += n;
        }
        return merged.len();
    }
    let mut runs = dword_runs(at, title, merged, 0);
    if runs.len() > 64 {
        runs = dword_runs(at, title, merged, 32);
        PUT[3].fetch_add(1, Ordering::Relaxed);
    }
    let mut written = 0;
    for &(from, n) in &runs {
        crate::host::write_mapped((at + from) as *mut u8, merged[from..].as_ptr(), n);
        written += n;
    }
    PUT[0].fetch_add(1, Ordering::Relaxed);
    PUT[1].fetch_add(runs.len() as u64, Ordering::Relaxed);
    PUT[2].fetch_add(written as u64, Ordering::Relaxed);
    written
}

/// For `crate::land`'s measurement: a piece as [`Shadow::card_merge_relay`]
/// lands it without `VICTORY_LAND`: `n` bytes at `now`, `held` what the CPU's
/// side held, both the caller's alone.
#[cfg(test)]
pub(crate) fn land_as_before(start: usize, now: usize, held: usize, n: usize, title: &mut Vec<u8>) {
    // SAFETY: the caller's.
    let (gpu, held) = unsafe { (std::slice::from_raw_parts(now as *const u8, n), std::slice::from_raw_parts_mut(held as *mut u8, n)) };
    let Some(first) = first_difference(gpu, held) else {
        return;
    };
    let last = last_difference(gpu, held).unwrap_or(first);
    let n = last + 1 - first;
    title.clear();
    title.resize(n, 0);
    assert!(crate::host::read_into((start + first) as *const u8, title));
    let was = title.clone();
    if merge_piece(&gpu[first..=last], &mut held[first..=last], title) {
        put_changed(start + first, &was, title);
    }
}

#[cfg(test)]
mod merge_tests {
    use super::{PIECE, back_piece, changed_runs, dword_runs, put_changed, word_runs};

    /// A piece put back takes the GPU's bytes where the copy changed and
    /// the title's everywhere else, reads and writes title memory only from
    /// the first change to the last, and its scratch holds that stretch and
    /// no more: not the 64 KiB per range it once was.
    #[test]
    fn a_piece_put_back_reads_only_its_stretch() {
        let old: Vec<u8> = (0..PIECE).map(|i| (i * 7 + i / 251) as u8).collect();
        // The title wrote 7 and 40,000 since the snapshot; the GPU wrote 5,
        // 9 and 40,000 (the GPU's byte wins where both wrote).
        let mut title_memory = old.clone();
        title_memory[7] ^= 0x11;
        title_memory[40_000] ^= 0x22;
        let mut host = old.clone();
        for at in [5, 9] {
            host[at] ^= 0x33;
        }
        let gpu = host.clone();
        let mut scratch = Vec::new();
        let (mut mask, mut runs) = (Vec::new(), Vec::new());
        let mut asked = None;
        let read = |first: usize, into: &mut [u8]| {
            asked = Some((first, into.len()));
            into.copy_from_slice(&title_memory[first..first + into.len()]);
            true
        };
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, read), Some((5, 5)));
        assert_eq!(asked, Some((5, 5)));
        let mut wanted = title_memory[5..10].to_vec();
        wanted[0] = gpu[5];
        wanted[4] = gpu[9];
        assert_eq!(scratch, wanted);
        assert_eq!(host[5..10], wanted);
        // Only the GPU's two bytes are written back (upstream #2009).
        assert_eq!(runs, [(0, 1), (4, 1)]);
        // The copy outside the stretch is left as it was.
        assert!(host[..5] == gpu[..5] && host[10..] == gpu[10..]);
        assert!(scratch.capacity() < PIECE / 2, "scratch of {} bytes for a stretch of 5", scratch.capacity());

        // Nothing differs: title memory is not read.
        let mut same = old.clone();
        assert_eq!(back_piece(&mut same, &old, &mut scratch, &mut mask, &mut runs, |_, _| unreachable!()), None);
        // Title memory not there: nothing to write, the copy unchanged.
        let mut host = gpu.clone();
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, |_, _| false), None);
        assert!(host == gpu);
        // The GPU wrote what the title holds already: nothing to write.
        let mut title_memory = old.clone();
        title_memory[5] = gpu[5];
        title_memory[9] = gpu[9];
        let mut host = gpu.clone();
        let read = |first: usize, into: &mut [u8]| {
            into.copy_from_slice(&title_memory[first..first + into.len()]);
            true
        };
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, read), None);
        // A whole piece changed: the scratch grows to it.
        let mut host: Vec<u8> = old.iter().map(|b| !b).collect();
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, |_, into| into.len() == PIECE), Some((0, PIECE)));
        assert_eq!(scratch.len(), PIECE);
    }

    /// A byte the shader and the title both changed while the GPU ran keeps
    /// the title's (the shader computed it from the copy's older data); a
    /// byte only the shader changed goes back, and only such bytes are in
    /// the runs to write (after PalmVIDev, upstream #2009).
    #[test]
    fn a_byte_both_changed_keeps_the_titles_and_only_gpu_bytes_are_written() {
        let old = vec![1u8, 2, 3, 4, 5, 6];
        let mut host = old.clone();
        host[1] = 20; // the GPU alone
        host[3] = 40; // both
        host[4] = 50; // the GPU alone
        let mut title_memory = old.clone();
        title_memory[3] = 44;
        title_memory[5] = 66; // the title alone
        let (mut scratch, mut mask, mut runs) = (Vec::new(), Vec::new(), Vec::new());
        let read = |first: usize, into: &mut [u8]| {
            into.copy_from_slice(&title_memory[first..first + into.len()]);
            true
        };
        assert_eq!(back_piece(&mut host, &old, &mut scratch, &mut mask, &mut runs, read), Some((1, 4)));
        assert_eq!(scratch, [20, 3, 44, 50], "the title's byte where both changed");
        assert_eq!(host[1..5], [20, 3, 44, 50], "the copy takes the result");
        assert_eq!(runs, [(0, 1), (3, 1)], "the GPU's bytes only");
    }


    /// What shaders wrote reaches a page that is away only while the runtime
    /// changes a mapping; a page that stays away loses it, and nothing else.
    #[test]
    fn a_put_waits_for_a_change_of_mapping() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        // SAFETY: a reservation of ours, nothing of it committed.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE, PAGE_NOACCESS) } as usize;
        assert_ne!(at, 0);
        put_changed(at, &[0; 64], &[3; 64]);
        let (began, wait) = std::sync::mpsc::channel();
        let change = std::thread::spawn(move || {
            let _changing = crate::watch::title_memory_remapping();
            began.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
            // SAFETY: the reservation's first page.
            assert!(!unsafe { VirtualAlloc(at as _, 4096, MEM_COMMIT, PAGE_READWRITE) }.is_null());
        });
        wait.recv().unwrap();
        put_changed(at, &[0; 64], &[1; 64]);
        change.join().unwrap();
        // SAFETY: committed by now.
        assert_eq!(unsafe { std::slice::from_raw_parts(at as *const u8, 64) }, [1; 64]);
        // SAFETY: our reservation.
        unsafe { VirtualFree(at as _, 0, MEM_RELEASE) };
    }

    /// Whole dwords around every changed byte and no other, whatever the
    /// alignment; small gaps joined only when asked.
    #[test]
    fn dword_runs_hold_the_dwords_that_changed() {
        let title: Vec<u8> = (0..200u32).map(|i| (i * 7 + 3) as u8).collect();
        for at in [0x1000usize, 0x1001, 0x1002, 0x1003] {
            for changes in [vec![0], vec![199], vec![5, 6], vec![8, 12, 40, 41, 43, 120]] {
                let mut merged = title.clone();
                for &c in &changes {
                    merged[c] ^= 0x55;
                }
                let runs = dword_runs(at, &title, &merged, 0);
                let held: Vec<usize> = runs.iter().flat_map(|&(a, n)| a..a + n).collect();
                let mut expect: Vec<usize> = (0..200).filter(|i| changes.iter().any(|c| (at + c) / 4 == (at + i) / 4)).collect();
                expect.dedup();
                assert_eq!(held, expect, "{at:#x} {changes:?}");
                let joined = dword_runs(at, &title, &merged, 32);
                assert!(joined.len() <= runs.len());
                assert!(runs.iter().all(|r| joined.iter().any(|j| j.0 <= r.0 && r.0 + r.1 <= j.0 + j.1)));
            }
        }
        assert!(dword_runs(0, &title, &title, 0).is_empty());
    }

    /// The runs hold exactly the bytes that differ: putting them into the
    /// old bytes gives the new ones, and no run holds an equal byte.
    /// What looking at a page that did not change costs, against the look
    /// eight bytes at a time that it was (a frame has some 250 of them, on
    /// the submitting thread). Run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn runs_of_equal_pages() {
        let (a, b) = (vec![7u8; 64 << 10], vec![7u8; 64 << 10]);
        let eights = || {
            let (now, was) = (std::hint::black_box(&a), std::hint::black_box(&b));
            let mut i = 0;
            while i + 8 <= now.len() && now[i..i + 8] == was[i..i + 8] {
                i += 8;
            }
            std::hint::black_box(i);
        };
        let best = |f: &dyn Fn()| {
            (0..500)
                .map(|_| {
                    let t = std::time::Instant::now();
                    f();
                    t.elapsed().as_secs_f64() * 1e6
                })
                .fold(f64::MAX, f64::min)
        };
        let runs = || drop(std::hint::black_box(changed_runs(std::hint::black_box(&a), std::hint::black_box(&b))));
        println!("64 KiB that are the same: {:.1} us by eights, {:.1} us now", best(&eights), best(&runs));
    }

    #[test]
    fn word_runs_are_the_dword_runs() {
        let mut seed = 7u32;
        let mut random = move || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 8
        };
        for round in 0..200 {
            let n = 4 * (random() as usize % 400);
            let was: Vec<u8> = (0..n).map(|_| random() as u8).collect();
            let mut now = was.clone();
            for _ in 0..random() % 200 {
                if n == 0 {
                    break;
                }
                let at = random() as usize % n;
                let len = (random() as usize % 24).min(n - at);
                for b in &mut now[at..at + len] {
                    *b = random() as u8;
                }
            }
            assert_eq!(word_runs(0x1000, &now, &was), dword_runs(0x1000, &now, &was, 0), "round {round}");
        }
    }

    #[test]
    fn changed_runs_are_exactly_the_bytes_that_differ() {
        let was: Vec<u8> = (0..300u32).map(|i| (i * 13 + 5) as u8).collect();
        for changes in [vec![], vec![0], vec![299], vec![7, 8, 9], vec![7, 9], vec![15, 16, 17, 23, 24, 64, 65, 66, 67, 68, 69, 70, 71, 72, 298, 299]] {
            let mut now = was.clone();
            for &at in &changes {
                now[at] ^= 0x41;
            }
            let runs = changed_runs(&now, &was);
            let mut put = was.clone();
            let mut held = Vec::new();
            for &(at, n) in &runs {
                assert!(n > 0);
                put[at..at + n].copy_from_slice(&now[at..at + n]);
                held.extend(at..at + n);
            }
            assert_eq!(put, now, "{changes:?}");
            assert_eq!(held, changes, "{changes:?}");
            // Runs do not touch: two that did would be one.
            assert!(runs.windows(2).all(|w| w[0].0 + w[0].1 < w[1].0), "{changes:?}");
        }
        assert!(changed_runs(&[], &[]).is_empty());
    }
}

/// Host copies alive (also those only a list, a descriptor pass or a
/// snapshot still holds) and the bytes of title memory they copy.
static LIVE: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

impl Drop for Shadow {
    fn drop(&mut self) {
        if self.place.is_some() {
            // Never counted with the copies (`Shadow::placed`).
            crate::inplace::gone(self.window, self.len);
            return;
        }
        LIVE[0].fetch_sub(1, Ordering::Relaxed);
        LIVE[1].fetch_sub(self.len, Ordering::Relaxed);
        if let Some(cut) = self.cut.take() {
            // Nothing holds the copy: its range is another's once what may
            // still read it has run ([`viewblocks`]).
            blocks_give(cut, self.len);
        }
        let sparse = self.sparse.take();
        let was_sparse = sparse.is_some();
        if let Some(cell) = sparse {
            // Its tiles go back to the pool (nothing on the card reads the
            // buffer any more: it goes with the copy, as any copy's), and
            // the CPU side's addresses to the system.
            cell.gone(self.data);
        }
        if self.plain != 0 {
            plain_free(self.data, self.plain);
        }
        if self.kept.get_mut().unwrap_or_else(|e| e.into_inner()).1 {
            KEPT_BYTES.fetch_sub(self.len, Ordering::Relaxed);
        }
        let window = self.window;
        if self.mapped {
            WINDOW_MAPPED_BYTES.fetch_sub(self.len, Ordering::Relaxed);
        }
        if let Some(card) = &mut self.card {
            if was_sparse {
                // (Never counted: its bytes on the card are its tiles'.)
            } else if window {
                WINDOW_CARD_BYTES.fetch_sub(card.size, Ordering::Relaxed);
            } else {
                CARD_BYTES[0].fetch_sub(card.size, Ordering::Relaxed);
            }
            if card.before.get_mut().unwrap_or_else(|e| e.into_inner()).is_some() {
                CARD_BYTES[1].fetch_sub(card_hash_bytes(card.size), Ordering::Relaxed);
            }
        }
    }
}

/// Whether a copy's snapshot is kept from one submission to the next and
/// only the pieces that changed in between are taken again
/// (`VICTORY_KEEP_SNAPSHOTS=1`; off by default).
///
/// A snapshot is the copy's bytes before a submission, to find what its
/// shaders wrote. Taken anew for every submission it is a gigabyte of
/// copying a frame (tens of milliseconds) for buffers of which a tenth
/// changed. Kept, a piece of it is taken again only after something
/// changed the copy there: a refresh from title memory ([`Shadow::copy`]),
/// shader writes found after a submission, or the bytes put back then
/// ([`Shadow::copy_back`]).
///
/// What it assumes, and why it is not on by default: that nothing else
/// writes a copy. A shader that writes a buffer through a view we did not
/// declare as written (we declare the unordered-access views of shaders
/// that can store) changes the copy unseen; with a fresh snapshot that
/// write is simply never put back, with a kept one it would be taken for a
/// write of a later submission and put back then, over whatever the title
/// wrote there since.
fn keeps() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_KEEP_SNAPSHOTS").is_some_and(|v| v == "1"))
}

/// Bytes of the snapshots kept, and the most that may be.
static KEPT_BYTES: AtomicU64 = AtomicU64::new(0);
/// `VICTORY_KEEP_SNAPSHOTS_MB`, 256 unless set (it was 768, which with kept
/// snapshots beside copies in the card's memory ran a PC out of memory
/// within half a minute; kept snapshots are the PC's memory, all of it
/// resident).
fn kept_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_KEEP_SNAPSHOTS_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(256) << 20
    })
}

/// The 64 KiB pieces, cut at multiples of 64 KiB of title memory, that
/// hold offsets `[from, to)` of a copy of memory from `start` on
/// (`from < to`); piece 0 holds offset 0.
fn pieces_of(start: usize, from: usize, to: usize) -> std::ops::Range<usize> {
    let first = start / PIECE;
    (start + from) / PIECE - first..(start + to - 1) / PIECE - first + 1
}

/// The offsets that piece `piece` holds of a copy of `len` bytes of memory
/// from `start` on.
fn piece_at(start: usize, len: usize, piece: usize) -> (usize, usize) {
    let first = start / PIECE;
    let lo = ((first + piece) * PIECE).saturating_sub(start);
    let hi = ((first + piece + 1) * PIECE - start).min(len);
    (lo, hi)
}

#[cfg(test)]
mod piece_tests {
    use super::{PIECE, piece_at, pieces_of};

    /// The pieces cover a copy without gaps, each cut where the compare
    /// cuts (at multiples of 64 KiB of title memory).
    #[test]
    fn pieces_cover_the_copy_as_the_compare_cuts_it() {
        for start in [0usize, 1, 4096, PIECE - 1, PIECE, PIECE + 77, 5 * PIECE + 12345] {
            for len in [1usize, 100, PIECE - 1, PIECE, PIECE + 1, 3 * PIECE + 500] {
                let count = pieces_of(start, 0, len).end;
                let mut at = 0;
                for piece in 0..count {
                    let (lo, hi) = piece_at(start, len, piece);
                    assert_eq!(lo, at, "{start} {len} {piece}");
                    // As `Shadow::differing` cuts: to the next multiple.
                    let n = (PIECE - (start + at) % PIECE).min(len - at);
                    assert_eq!(hi, at + n, "{start} {len} {piece}");
                    assert_eq!(pieces_of(start, lo, hi), piece..piece + 1);
                    assert_eq!(pieces_of(start, hi - 1, hi), piece..piece + 1);
                    at = hi;
                }
                assert_eq!(at, len, "{start} {len}");
                assert_eq!(pieces_of(start, 0, len), 0..count);
            }
        }
    }
}

/// The pages of `[a, e)` (title addresses, `a < e`) that a copy whose
/// first page is `base` must take from title memory before it holds the
/// title's bytes: those it never took (`copied` 0), whether or not the
/// title wrote them since tracking began, and those `written` (as
/// `crate::watch::writes` gives it, by page in order) shows written after
/// the copy took them. As [`Shadow::copy_stale`] decides it.
///
/// [`Shadow::stale_under_writes`] and [`Shadow::merge_under_writes`] looked
/// at `written` alone, so a page of a range shaders may be writing that the
/// copy never took, and the title had not written lately, was neither
/// merged nor a reason to settle; the refresh leaves such ranges alone, and
/// shaders read zeros there (fxceless/victory-fork#206: missing geometry
/// with `VICTORY_LATE_WAIT`/`VICTORY_RELAY`).
fn stale_pages_in(base: usize, copied: &[u64], a: usize, e: usize, written: &[(usize, u64)]) -> Vec<usize> {
    (a / PAGE..e.div_ceil(PAGE))
        .filter(|&page| page >= base)
        .filter(|&page| match copied.get(page - base) {
            None => false,
            Some(0) => true,
            Some(&at) => written
                .binary_search_by_key(&page, |&(p, _)| p)
                .is_ok_and(|i| written[i].1 > at),
        })
        .collect()
}

/// `runs` (from, to, whether the copy held it before), cut in those of pages
/// held before (`pages`: page number and asking, in order) to the parts of
/// each page that were written since (`parts`: a bit for each 4 KiB).
fn by_parts(runs: Vec<(usize, usize, bool)>, pages: &[(usize, u64)], parts: &[u16]) -> Vec<(usize, usize, bool)> {
    const PART: usize = PAGE / 16;
    if parts.iter().all(|&p| p == u16::MAX) {
        return runs;
    }
    let mut out: Vec<(usize, usize, bool)> = Vec::with_capacity(runs.len() + pages.len());
    let mut pages = pages.iter().zip(parts).peekable();
    for (from, to, known) in runs {
        if !known {
            out.push((from, to, known));
            continue;
        }
        while let Some((&(page, _), &parts)) = pages.next_if(|((page, _), _)| page * PAGE < to) {
            for k in (0..16).filter(|k| parts >> k & 1 != 0) {
                let (a, b) = ((page * PAGE + k * PART).max(from), (page * PAGE + (k + 1) * PART).min(to));
                if a >= b {
                    continue;
                }
                match out.last_mut() {
                    Some((_, end, true)) if *end == a => *end = b,
                    _ => out.push((a, b, true)),
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod landing_tests {
    use super::{KERNEL_PAGE, Shadow};

    /// A page that only a landing wrote is not sent up again; one the title
    /// wrote too is, and so is every page no landing was noted in.
    #[test]
    fn what_a_landing_wrote_is_not_sent_up_again() {
        const PAGES: usize = 6;
        let room = vec![7u8; (PAGES + 1) * KERNEL_PAGE];
        let title = room.as_ptr() as usize;
        let title = title.next_multiple_of(KERNEL_PAGE);
        let mut side = vec![7u8; PAGES * KERNEL_PAGE];
        let copy = Shadow::unbacked(title as u64, side.as_mut_ptr(), side.len() as u64, true);
        let write = |page: usize| {
            // SAFETY: in `room`.
            unsafe { ((title + page * KERNEL_PAGE + 9) as *mut u8).write_volatile(8) }
        };
        let page = |from: usize, to: usize| (title + from * KERNEL_PAGE, title + to * KERNEL_PAGE);
        copy.note_landing(KERNEL_PAGE, 4 * KERNEL_PAGE);
        // Page 2: the title's too.
        write(2);
        let (from, to) = page(0, 6);
        copy.take_landed(from, to);
        let mut dirty = copy.take_dirty();
        dirty.sort_unstable();
        let part = |a: usize, b: usize| (a * KERNEL_PAGE, b * KERNEL_PAGE);
        assert_eq!(super::joined(dirty), [part(0, 1), part(2, 3), part(4, 6)]);
        assert_eq!(side[2 * KERNEL_PAGE + 9], 8);
        // Looked at: from here on as any other.
        let (from, to) = page(1, 2);
        copy.take_landed(from, to);
        assert_eq!(copy.take_dirty(), [part(1, 2)]);
        // In part: looked at again when the rest is.
        copy.note_landing(3 * KERNEL_PAGE, 3 * KERNEL_PAGE + 1);
        let (from, to) = page(3, 4);
        copy.take_landed(from, from + 100);
        copy.take_landed(from, to);
        assert_eq!(copy.take_dirty(), []);
        drop(room);
    }
}

#[cfg(test)]
mod parts_tests {
    use super::{PAGE, by_parts};

    #[test]
    fn runs_are_cut_to_the_parts_written() {
        const P: usize = PAGE / 16;
        let at = |page: usize, part: usize| page * PAGE + part * P;
        // Pages 10 and 11 again (from the middle of 10's part 1 on), 12
        // never taken, 14 again.
        let runs = vec![
            (at(10, 1) + 100, at(12, 0), true),
            (at(12, 0), at(13, 0), false),
            (at(14, 0), at(14, 9) + 7, true),
        ];
        let pages = [(10, 5), (11, 5), (14, 6)];
        assert_eq!(by_parts(runs.clone(), &pages, &[u16::MAX; 3]), runs);
        assert_eq!(
            by_parts(runs, &pages, &[0b1000_0000_0000_0011, 0b11, 0b10_0000_0000]),
            [
                (at(10, 1) + 100, at(10, 2), true),
                (at(10, 15), at(11, 2), true),
                (at(12, 0), at(13, 0), false),
                (at(14, 9), at(14, 9) + 7, true),
            ]
        );
    }
}

#[cfg(test)]
mod stale_tests {
    use super::*;

    #[test]
    fn pages_never_taken_are_stale_written_or_not() {
        let base = 0x100;
        let copied = [5, 0, 5, 5];
        let at = |page: usize| page * PAGE;
        // Page 0x101 was never taken; page 0x102 was written after it was
        // taken, page 0x103 before.
        let written = [(0x102, 6), (0x103, 4)];
        assert_eq!(stale_pages_in(base, &copied, at(0x100), at(0x104), &written), [0x101, 0x102]);
        // Part of a page counts as the page; pages outside the copy do not.
        assert_eq!(stale_pages_in(base, &copied, at(0x101) + 8, at(0x101) + 16, &[]), [0x101]);
        assert!(stale_pages_in(base, &copied, at(0x104), at(0x106), &[(0x104, 9)]).is_empty());
    }
}

/// Copies of windows outside buffers let go since the start, and their
/// bytes.
static LET_GO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// For the memory line: the windows let go since the start and their
/// bytes, and of the bytes of the windows alive, how many lie between the
/// lowest and the highest address ever asked for in each.
#[cfg(feature = "diagnostics")]
pub(crate) fn windows() -> [u64; 3] {
    let asked: u64 = {
        let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        loose
            .values()
            .map(|s| {
                let low = s.asked[0].load(Ordering::Relaxed);
                let high = s.asked[1].load(Ordering::Relaxed);
                high.saturating_sub(low)
            })
            .sum()
    };
    [LET_GO[0].load(Ordering::Relaxed), LET_GO[1].load(Ordering::Relaxed), asked]
}

/// For the memory line, of the windows alive: those asked for with a length
/// only and their bytes, those asked for without (root views) and their
/// bytes, the bytes of the windows that lie over title buffers, the bytes of
/// title buffers they lie over (each window's overlap counted, the union of
/// the buffers), and how many windows lie over some.
#[cfg(feature = "diagnostics")]
pub(crate) fn window_census() -> [u64; 7] {
    // The title buffers' ranges, joined.
    let mut ranges: Vec<(u64, u64)> = BUFFERS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(&(start, _), e)| (start, e.end))
        .collect();
    ranges.sort_unstable();
    let mut joined: Vec<(u64, u64)> = Vec::new();
    for (a, b) in ranges {
        match joined.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => joined.push((a, b)),
        }
    }
    let mut out = [0u64; 7];
    let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    // Each copy once: a window may stand under several keys.
    let mut seen = std::collections::HashSet::new();
    for s in loose.values().filter(|s| seen.insert(Arc::as_ptr(s) as usize)) {
        let kind = if s.unsized_asks.load(Ordering::Relaxed) > 0 { 2 } else { 0 };
        out[kind] += 1;
        out[kind + 1] += s.len;
        let (a, b) = (s.start, s.start + s.len);
        let from = joined.partition_point(|r| r.1 <= a);
        let over: u64 = joined[from..].iter().take_while(|r| r.0 < b).map(|r| r.1.min(b) - r.0.max(a)).sum();
        if over > 0 {
            out[4] += s.len;
            out[5] += over;
            out[6] += 1;
        }
    }
    out
}

/// For the memory line, of the windows alive: the bytes of their pages
/// ever copied from title memory (the rest of each window is memory the
/// host zeroed and nothing read: what a window made no bigger than what is
/// read would not hold); the windows a descriptor slot shows and their
/// bytes (they stay until the title writes the slot again); the windows a
/// list or a pass over the heap holds and their bytes; the windows asked
/// for without a length (root views, which keep the 4 MiB grid) and their
/// bytes; and the window grid in bytes ([`window`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn window_use() -> [u64; 8] {
    let mut out = [0u64; 8];
    let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    for s in loose.values() {
        let copied = s.copied.lock().unwrap_or_else(|e| e.into_inner());
        let pages = copied.iter().filter(|&&at| at != 0).count() as u64;
        out[0] += (pages * PAGE as u64).min(s.len);
        if crate::host::references(&s.buffer) > 1 {
            out[1] += 1;
            out[2] += s.len;
        }
        if Arc::strong_count(s) > 1 {
            out[3] += 1;
            out[4] += s.len;
        }
        if s.unsized_asks.load(Ordering::Relaxed) > 0 {
            out[5] += 1;
            out[6] += s.len;
        }
    }
    out[7] = window();
    out
}

/// The card is being relieved (`crate::host::budget`): cells of sparse
/// windows idle for half a second lose their tiles at the next submission.
pub(crate) fn hurry_sparse() {
    sparse::hurry();
}

/// For the run report, in bytes: host copies of title buffers (the bytes
/// alive less the windows' lengths: an estimate), windows outside buffers
/// that are not sparse, snapshot buffers kept (their capacity), card sides of
/// copies, and tiles given to sparse windows. The tables are looked at
/// without waiting for their locks; a look that finds one held gives what it
/// found last.
/// The CPU sides of sparse windows committed now (their tiles), for the
/// run report's memory map: in no other category.
pub(crate) fn report_sparse_sides() -> u64 {
    sparse::cpu_sides_now()
}

pub(crate) fn report_memory() -> [u64; 5] {
    // Windows not sparse, windows in all (their lengths), snapshot buffers.
    static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
    if let Ok(loose) = LOOSE.try_read() {
        // Each copy once: a window may stand under several keys; those in
        // place are not counted with the copies (`Shadow::placed`).
        let mut seen = std::collections::HashSet::new();
        let (mut plain, mut all) = (0u64, 0u64);
        for s in loose.values().filter(|s| s.place.is_none() && seen.insert(Arc::as_ptr(s) as usize)) {
            all += s.len;
            if s.sparse.is_none() {
                plain += s.len;
            }
        }
        LAST[0].store(plain, Ordering::Relaxed);
        LAST[1].store(all, Ordering::Relaxed);
    }
    if let Ok(pool) = POOL.try_lock() {
        LAST[2].store(pool.iter().map(|v| v.capacity() as u64).sum(), Ordering::Relaxed);
    }
    [
        // (With the bytes of the blocks copies of views' own bytes are cut
        // from that no copy holds: the blocks are what is held.)
        LIVE[1].load(Ordering::Relaxed).saturating_sub(LAST[1].load(Ordering::Relaxed)) + blocks_slack(),
        LAST[0].load(Ordering::Relaxed),
        LAST[2].load(Ordering::Relaxed),
        CARD_BYTES[0].load(Ordering::Relaxed)
            + WINDOW_CARD_BYTES.load(Ordering::Relaxed)
            + WINDOW_MAPPED_BYTES.load(Ordering::Relaxed),
        sparse::given_now(),
    ]
}

/// Lets go of the copies of windows outside buffers that nothing names any
/// more. They were never freed, and a title's streaming keeps asking for
/// new ones: hundreds of windows and gigabytes, growing by half within
/// minutes. A window goes when
/// - only the table of windows holds its copy: no list not yet reset reads
///   or writes it, no pass over the heap keeps its range, no submission is
///   comparing it;
/// - only the copy holds its host buffer: no descriptor slot views it (a
///   slot keeps the buffer it views, `HostHeap::kept`), so no draw can read
///   it through a slot made earlier;
/// - nothing asked for it for `IDLE_MS` and `IDLE_FRAMES` frames.
///
/// The next read of that memory makes a new copy and copies the window
/// again. Called before a submission starts, by the thread that submits.
/// How long nothing asked for a window, and how many bytes of them go at
/// most in one sweep (the longest idle first), is [`ram_rule`]'s.
pub(crate) fn let_go_idle() {
    // (Asked before the lock: it asks the system.)
    let (idle_ms, most) = ram_rule();
    let gone = {
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        let_go_from(&mut map, idle_ms, most)
    };
    retire_gone(gone);
}

/// How long a window must have been idle to be let go in an emergency (the
/// shortest time of [`ram_keep`]).
const EMERGENCY_IDLE_MS: u64 = 1_500;

/// When [`let_go_short`] last looked, and the least time between two looks
/// (ms).
static LET_GO_SHORT_AT: AtomicU64 = AtomicU64::new(0);
const LET_GO_SHORT_EVERY_MS: u64 = 250;

/// [`let_go_idle`] for a PC that has run out of memory: the windows idle for
/// [`EMERGENCY_IDLE_MS`] and not held (as the sweep's rule says), with no
/// limit, at most once in 250 ms. It may be called from any thread, with
/// other locks held (`Host::shared_buffer`), and finds the table of windows
/// by trying: if it is held (by this thread, making a window) nothing is
/// done and the look is not counted. The windows and their bytes let go.
pub(crate) fn let_go_short() -> (u64, u64) {
    let now = crate::host::now_ms().max(1);
    let last = LET_GO_SHORT_AT.load(Ordering::Relaxed);
    if last != 0 && now < last.saturating_add(LET_GO_SHORT_EVERY_MS) {
        return (0, 0);
    }
    let mut map = match LOOSE.try_write() {
        Ok(map) => map,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return (0, 0),
    };
    if LET_GO_SHORT_AT.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return (0, 0);
    }
    let gone = let_go_from(&mut map, EMERGENCY_IDLE_MS, u64::MAX);
    drop(map);
    retire_gone(gone)
}

/// [`let_go_idle`]'s work on the table `map`, held by the caller from the
/// look to the removal: `loose` hands a copy out under the same lock, so
/// none is handed out in between.
fn let_go_from(map: &mut BTreeMap<(u64, u64), Arc<Shadow>>, idle_ms: u64, most: u64) -> Vec<Arc<Shadow>> {
    const IDLE_FRAMES: u64 = 4;
    let_go_where(map, most, |_, s| {
        Arc::strong_count(s) == 1
            && crate::host::long_ago(s.used.load(Ordering::Relaxed), idle_ms, IDLE_FRAMES)
            && crate::host::references(&s.buffer) == 1
    })
}

/// [`let_go_from`] with the rule as `idle` (a window's key and its copy:
/// whether nothing holds it and nothing asked for it for long).
///
/// A thread that remembers a window ([`loose_found`]) takes it without the
/// table's lock, so the lock alone no longer keeps one from being handed
/// out between the look and the removal. The count of changes moves first
/// ([`loose_moved`]): whoever takes a remembered window after that finds
/// the count moved and asks the table, which waits for this lock; whoever
/// took one before holds it, and `idle` finds it held.
fn let_go_where(
    map: &mut BTreeMap<(u64, u64), Arc<Shadow>>,
    most: u64,
    idle: impl Fn(&(u64, u64), &Arc<Shadow>) -> bool,
) -> Vec<Arc<Shadow>> {
    if map.is_empty() {
        return Vec::new();
    }
    loose_moved();
    let gone: Vec<Arc<Shadow>> = {
        let mut idle: Vec<(u64, (u64, u64))> = map
            .iter()
            .filter(|(key, s)| idle(key, s))
            .map(|(key, s)| (s.used.load(Ordering::Relaxed) & 0xffff_ffff, *key))
            .collect();
        if most != u64::MAX {
            idle.sort_unstable();
        }
        let mut bytes = 0;
        idle.into_iter()
            .take_while(|&(_, (_, len))| {
                let room = bytes < most;
                bytes += len;
                room
            })
            .filter_map(|(_, key)| map.remove(&key))
            .collect()
    };
    gone
}

/// Retires the windows [`let_go_from`] took out of the table, with the lock
/// let go; how many and their bytes.
fn retire_gone(gone: Vec<Arc<Shadow>>) -> (u64, u64) {
    let (went, bytes) = (gone.len() as u64, gone.iter().map(|s| s.len).sum::<u64>());
    if went > 0 {
        crate::host::trail(|| {
            format!("sweep: {went} host copies of windows of title memory let go ({} KiB), held by no list and no slot", bytes >> 10)
        });
    }
    for shadow in gone {
        LET_GO[0].fetch_add(1, Ordering::Relaxed);
        LET_GO[1].fetch_add(shadow.len, Ordering::Relaxed);
        // Nothing runs now and nothing names it: freed at once unless a
        // submission is running after all.
        crate::host::retire(shadow);
    }
    (went, bytes)
}

/// How long windows of title memory ([`let_go_idle`]) and staging buffers
/// of textures (`crate::texture::let_go_idle`) must have been idle to be let
/// go, in milliseconds, and how many bytes of them go at most in one sweep:
/// [`ram_keep`] for the PC's memory now (`VICTORY_RAM_KEEP=0`: the older
/// rule, `crate::host::ram_idle_ms`, with no limit, as before).
pub(crate) fn ram_rule() -> (u64, u64) {
    let avail = crate::host::available_physical_ram();
    if !crate::toggled!("VICTORY_RAM_KEEP") {
        return (crate::host::ram_idle_ms(avail), u64::MAX);
    }
    let [_, _, budget, used] = host().and_then(|h| h.video_memory()).unwrap_or_default();
    ram_keep(avail, used, budget)
}

/// [`ram_rule`] by the PC's memory, as `crate::host::vram_keep` is by the
/// card's: `avail` bytes of physical memory free, and the use and budget
/// of the PC's memory shared with the card (the system's non-local
/// group: our buffers the card reads in the PC's memory, which the system
/// counts as "shared GPU memory"). Ten minutes and no limit while 1.5 GiB
/// is free and the shared memory is under 85 % of its budget; past either
/// line 5 s, and 1.5 s with less than 768 MiB free or the shared memory at
/// 95 % of its budget; and then at most what brings both back under their
/// lines (64 MiB at least). On a PC short of memory, windows nothing had
/// asked for went after 2 s, however long they had been used before; with
/// 12 GiB free the older rule kept them five minutes, and between 4 and 12
/// GiB 10 s.
/// Unknown memory (no query): 10 s and no limit, as the older rule.
pub(crate) fn ram_keep(avail: Option<u64>, nonlocal_used: u64, nonlocal_budget: u64) -> (u64, u64) {
    const KEPT_MS: u64 = 600_000;
    const IDLE_MS: u64 = 5_000;
    const SHORT_MS: u64 = 1_500;
    const UNKNOWN_MS: u64 = 10_000;
    const FREE: u64 = 1536 << 20;
    const LEAST: u64 = 64 << 20;
    if avail.is_none() && nonlocal_budget == 0 {
        return (UNKNOWN_MS, u64::MAX);
    }
    let share = |percent: u64| nonlocal_budget / 100 * percent;
    // (Without a budget the shared memory says nothing.)
    let over = |percent: u64| nonlocal_budget > 0 && nonlocal_used >= share(percent);
    let short = |below: u64| avail.is_some_and(|a| a < below);
    if !short(FREE) && !over(85) {
        return (KEPT_MS, u64::MAX);
    }
    let need = avail.map_or(0, |a| FREE.saturating_sub(a)).max(if over(85) { nonlocal_used - share(85) } else { 0 });
    let ms = if short(FREE / 2) || over(95) { SHORT_MS } else { IDLE_MS };
    (ms, need.max(LEAST))
}

/// For the memory line: host copies alive and their bytes, of them the
/// windows of memory outside buffers and their bytes, and the snapshot
/// buffers kept for reuse and the bytes they reserve.
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 6] {
    let (windows, window_bytes) = {
        let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        // Each copy once: a window may stand under several keys.
        let mut seen = std::collections::HashSet::new();
        // (Not the sparse ones: they hold none of the PC's memory the card
        // shares; `sparse` has a line of its own.)
        let bytes: u64 = loose
            .values()
            .filter(|s| s.sparse.is_none() && seen.insert(Arc::as_ptr(s) as usize))
            .map(|s| s.len)
            .sum();
        (seen.len() as u64, bytes)
    };
    let (kept, kept_bytes) = {
        let pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        (pool.len() as u64, pool.iter().map(|v| v.capacity() as u64).sum::<u64>())
    };
    [
        LIVE[0].load(Ordering::Relaxed),
        LIVE[1].load(Ordering::Relaxed),
        windows,
        window_bytes,
        kept,
        kept_bytes,
    ]
}

// SAFETY: D3D12 resources are free-threaded; `data` is a persistent mapping
// written only on the submitting thread.
unsafe impl Send for Shadow {}
// SAFETY: as above.
unsafe impl Sync for Shadow {}

impl Shadow {
    /// The host GPU address of a title address inside the buffer.
    pub(crate) fn gpu(&self, address: u64) -> u64 {
        self.gpu + (address - self.start)
    }

    /// The title memory the copy is of: its start and length.
    pub(crate) fn span(&self) -> (u64, u64) {
        (self.start, self.len)
    }

    /// The offset of a title address in the copy, if it lies in it.
    pub(crate) fn offset_in(&self, address: u64) -> Option<u64> {
        address.checked_sub(self.start).filter(|&at| at < self.len)
    }

    /// Bytes from a title address to the buffer's end.
    /// Of a sparse window: to the end of the run of memory the title has
    /// committed there ([`sparse`]), which is what a root view can read.
    pub(crate) fn left(&self, address: u64) -> u64 {
        if let Some(end) = self.sparse_end(address) {
            return end.saturating_sub(address);
        }
        (self.start + self.len).saturating_sub(address)
    }

    /// Whether the memory behind the copy turned out not to be write-watched:
    /// every refresh then copies its whole range.
    pub(crate) fn unwatched(&self) -> bool {
        self.watched.load(Ordering::Relaxed) == NOT_WATCHED
    }

    /// Whether a submission asks the kernel about the copy's ranges ahead:
    /// not of memory that is not watched, nor of view memory, which the
    /// kernel would refuse (and with it the ranges asked about together).
    pub(crate) fn asked_ahead(&self) -> bool {
        let watched = self.watched.load(Ordering::Relaxed);
        watched != NOT_WATCHED && (watched != GUARDED || !crate::watch::light())
    }

    /// The copy's own number (see the field).
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// Whether it is no copy but title memory in place (`crate::inplace`).
    pub(crate) fn in_place(&self) -> bool {
        self.place.is_some()
    }

    /// Offset of a title address from the buffer's start.
    pub(crate) fn offset(&self, address: u64) -> u64 {
        address - self.start + self.base + self.place.as_ref().map_or(0, |place| place.1)
    }

    /// Whether it is a copy of a view's own bytes cut from a block
    /// ([`view_bytes_pool`]): its buffer holds other copies too.
    pub(crate) fn pooled(&self) -> bool {
        self.cut.is_some()
    }

    /// Title memory `[start, start + len)` in place: `placed` is a buffer
    /// over it in a heap opened on it. Shaped as a copy so that everything
    /// that binds, views or keeps a copy works on it unchanged; what
    /// copies does nothing ([`Shadow::update`], [`Shadow::gpu_writes`]).
    fn placed(placed: crate::inplace::Placed, start: u64, len: u64, window: bool) -> Shadow {
        crate::host::name(&placed.buffer, || format!("title memory {start:#x}+{len:#x} in place"));
        let mut shadow = Shadow::new(placed.buffer, start as *mut u8, placed.gpu, start, len);
        // Not a copy: not counted with them, and nothing asks what the
        // title wrote there.
        LIVE[0].fetch_sub(1, Ordering::Relaxed);
        LIVE[1].fetch_sub(len, Ordering::Relaxed);
        *shadow.watched.get_mut() = NOT_WATCHED;
        shadow.window = window;
        shadow.place = Some((placed.heap, placed.bias));
        shadow
    }

    /// Brings `len` bytes at `address` up to date when `list` is submitted,
    /// and keeps the copy alive until the list is reset.
    pub(crate) fn refresh(self: &Arc<Self>, list: &HostList, address: u64, len: u64) {
        let len = len.min(self.start + self.len - address);
        // (A sparse window's tiles there get memory ahead of the submission.)
        self.sparse_ensure((address - self.start) as usize, (address - self.start + len) as usize);
        list.defer_refresh(self, address as usize, len as usize);
    }

    /// The bytes of the host buffer.
    pub(crate) fn width(&self) -> u64 {
        // SAFETY: a live buffer.
        *self.width.get_or_init(|| unsafe { self.buffer.GetDesc() }.Width)
    }

    fn new(buffer: ID3D12Resource, data: *mut u8, gpu: u64, start: u64, len: u64) -> Shadow {
        let pages = (start + len).div_ceil(PAGE as u64) - start / PAGE as u64;
        LIVE[0].fetch_add(1, Ordering::Relaxed);
        LIVE[1].fetch_add(len, Ordering::Relaxed);
        Shadow {
            landings: Mutex::default(),
            landing: Default::default(),
            width: Default::default(),
            buffer,
            data,
            gpu,
            start,
            len,
            copied: Mutex::new(vec![0; pages as usize]),
            ranged: Mutex::default(),
            watched: AtomicU8::new(0),
            whole_held: Mutex::default(),
            has_held: Default::default(),
            pending: Mutex::default(),
            flights: Mutex::default(),
            before: Mutex::default(),
            merging: RwLock::default(),
            kept: Mutex::default(),
            used: AtomicU64::new(crate::host::moment()),
            asked: [AtomicU64::new(u64::MAX), AtomicU64::new(0)],
            unsized_asks: AtomicU64::new(0),
            written: Default::default(),
            id: {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                NEXT.fetch_add(1, Ordering::Relaxed)
            },
            card: None,
            window: false,
            changes_only: Default::default(),
            mapped: false,
            place: None,
            plain: 0,
            sparse: None,
            wc: AtomicU64::new(0),
            cut: None,
            base: 0,
        }
    }

    /// `[address, address + len)` cut to the buffer, as offsets in the copy.
    fn inside(&self, address: usize, len: usize) -> (usize, usize) {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let from = address.clamp(start, end);
        (from - start, (address + len).clamp(from, end) - start)
    }

    /// Shaders of `list` may write `[address, address + len)` of the copy
    /// (unordered access): after the list's submission has run, the range
    /// is copied back into title memory, where the title reads it; until
    /// then no refresh copies title memory over it. Call after the
    /// [`Shadow::refresh`] that gives the shaders the title's data.
    ///
    /// shortcut: what shaders wrote is found by keeping the range's bytes
    /// before the submission (a copy per declared range and submission);
    /// a GPU-side dirty mask would save that if big ranges make it slow.
    pub(crate) fn gpu_writes(self: &Arc<Self>, list: &HostList, address: u64, len: u64) {
        // In place the shaders write title memory itself: no snapshot, no
        // compare, nothing to copy back, and no wait on its account.
        // shortcut: another host copy of the same bytes (a title buffer
        // inside this one with a copy of its own, a texture in it) is not
        // told: the card's writes are not seen by write watching. A window
        // of the page pool in place (`VICTORY_INPLACE_POOL`) is counted and
        // said (`inplace::pool_written`).
        if self.place.is_some() {
            crate::inplace::pool_written(address, len);
            return;
        }
        self.written.store(true, Ordering::Relaxed);
        let len = len.min(self.left(address));
        // Of write-combined memory, with `VICTORY_WC_NO_BACK=1`: what shaders
        // write stays on the card, nothing is declared ([`wc`]). (Still
        // `written`: copies in the lists read it from the card.)
        if self.leaves_on_card() {
            if list.left_on_card(self, address as usize, len as usize) {
                wc::left(len);
            }
            return;
        }
        list.defer_gpu_write(self, address as usize, len as usize);
    }

    /// Whether what shaders write into this copy stays on the card
    /// ([`wc::no_back`]).
    pub(crate) fn leaves_on_card(&self) -> bool {
        wc::leaves(wc::no_back(), wc::min_bytes(), self.card.is_some(), self.window, self.len, || {
            wc::cached(&self.wc, self.start, self.len)
        })
    }

    /// At submission, after the range's refresh: a submitted list's shaders
    /// write this range. Its bytes are kept to tell later what the GPU wrote:
    /// one snapshot per copy and submission, each byte taken once, when the
    /// first range holding it is declared (a title may declare overlapping
    /// views of one big heap dozens of times, from different offsets: a
    /// snapshot grown to cover each was copied whole every time), in reused
    /// memory (fresh snapshots cost millions of page faults a frame).
    pub(crate) fn writing(&self, address: usize, len: usize) {
        if self.place.is_some() {
            crate::inplace::pool_written(address as u64, len as u64);
            return;
        }
        let range = (address, address + len);
        if self.sparse.is_some() {
            let (from, to) = self.inside(address, len);
            self.sparse_ensure(from, to);
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        // With the copy-back on its own thread: counted for this submission
        // (once), whether or not an earlier one still holds the range.
        if relay() {
            self.flights.lock().unwrap_or_else(|e| e.into_inner()).declare(range, PREPARED.load(Ordering::Relaxed));
        }
        // Dispatches declare the same ranges thousands of times.
        if pending.contains(&range) {
            return;
        }
        // In the card's memory: no snapshot. What shaders wrote is found on
        // the card (`Host::card_before` reads the declared ranges from the
        // lists).
        if self.card.is_some() {
            pending.push(range);
            return;
        }
        // The parts no declared range holds yet: their bytes are taken now,
        // just after the range's refresh (a part declared earlier has not
        // been refreshed since, and keeps the bytes taken then).
        let mut parts = vec![self.inside(address, len)];
        for &(a, e) in pending.iter() {
            let (a, e) = self.inside(a, e - a);
            let mut rest = Vec::with_capacity(parts.len() + 1);
            for (from, to) in parts {
                if e <= from || a >= to {
                    rest.push((from, to));
                    continue;
                }
                if from < a {
                    rest.push((from, a));
                }
                if e < to {
                    rest.push((e, to));
                }
            }
            parts = rest;
        }
        pending.push(range);
        let taken: usize = parts.iter().map(|&(from, to)| to.saturating_sub(from)).sum();
        BACK_CLASS[usize::from(!self.window)].fetch_add(taken as u64, Ordering::Relaxed);
        let total = self.len as usize;
        let mut before = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = before.get_or_insert_with(|| pooled(total));
        if keeps() {
            // Piece by piece, and only the pieces not known current. A
            // piece the part holds whole is current from now on; of a
            // piece it holds partly only the part's bytes are taken, as
            // without the switch, and it is taken again next time (the
            // rest of it may belong to a range declared earlier, whose
            // bytes stay as they were taken).
            let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            if kept.0.is_empty() {
                kept.0 = vec![false; self.pieces(0, total.max(1)).end];
            }
            for (from, to) in parts {
                if from >= to {
                    continue;
                }
                for piece in self.pieces(from, to) {
                    if kept.0[piece] {
                        continue;
                    }
                    let (lo, hi) = self.piece(piece);
                    let whole = from <= lo && hi <= to;
                    let (lo, hi) = (lo.max(from), hi.min(to));
                    // SAFETY: as below; `hi <= total`.
                    unsafe {
                        std::ptr::copy_nonoverlapping(self.data.add(lo), snapshot.as_mut_ptr().add(lo), hi - lo);
                    }
                    kept.0[piece] = whole;
                }
            }
            return;
        }
        if wide_back() {
            // Noted, and taken with the submission's other snapshots when
            // its refreshes are done (`take_snapshots`): the range is
            // declared from here on, so nothing changes its bytes before
            // then. The snapshot's memory stays where it is until the
            // range is done with (`copy_back_done`).
            let mut snaps = SNAPS.lock().unwrap_or_else(|e| e.into_inner());
            let (data, snapshot) = (self.data as usize, snapshot.as_mut_ptr() as usize);
            snaps.extend(parts.into_iter().filter(|&(from, to)| from < to).map(|(from, to)| (data + from, snapshot + from, to - from)));
            return;
        }
        for (from, to) in parts {
            if from < to {
                // SAFETY: the copy's mapping and the snapshot's allocation
                // (`pooled`) both hold `total` bytes, and `to <= total`.
                unsafe {
                    copy_wide(self.data.add(from), snapshot.as_mut_ptr().add(from), to - from);
                }
            }
        }
    }

    /// After the submission ran: copies the bytes its shaders wrote back
    /// into title memory (unmapped pages left alone), and only those: the
    /// title's threads write the same buffers while the GPU runs (its
    /// command memory shares the big GPU heap with what shaders write), and
    /// putting back the copy's older bytes there broke the title's own
    /// records (a fence list read as -1, title code). Returns the bytes
    /// written. The range must lie in ranges declared with
    /// [`Shadow::writing`] and not yet done: `Host::execute` passes the
    /// union of a submission's ranges, each byte once, then calls
    /// [`Shadow::copy_back_done`].
    pub(crate) fn copy_back(&self, address: usize, len: usize) -> usize {
        self.copy_back_with(address, len, None)
    }

    /// [`Shadow::copy_back`]; `found`, if given, is the pieces of the range
    /// that differ from the snapshot, found beforehand ([`find_all`]).
    pub(crate) fn copy_back_with(&self, address: usize, len: usize, found: Option<Vec<(usize, usize)>>) -> usize {
        if self.place.is_some() {
            return 0;
        }
        let snapshot = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let mut written = 0;
        let (from, to) = self.inside(address, len);
        let start = self.start as usize;
        self.compared(from, to);
        if let Some(before) = &*snapshot
            && from < to
        {
            // SAFETY: `writing` set the snapshot's bytes of every declared
            // range, at the copy's offsets.
            let before = unsafe { std::slice::from_raw_parts(before.as_ptr().add(from), to - from) };
            // By 64 KiB piece: the copy compared with its bytes before the
            // submission (on several threads: gigabytes a frame, bound by
            // memory speed), title memory read only where the GPU wrote.
            #[cfg(feature = "diagnostics")]
            let scanning = std::time::Instant::now();
            let differing = match found {
                Some(found) => found,
                None => self.differing(from, to, before),
            };
            #[cfg(feature = "diagnostics")]
            let syncing = {
                use crate::copystat::{C, add};
                add(C::BackScanUs, scanning.elapsed().as_micros() as u64);
                add(C::BackDiffer, differing.len() as u64);
                std::time::Instant::now()
            };
            // Where the copy changes (the GPU wrote, and below the title's
            // bytes come in), a kept snapshot is no longer current.
            for &(at, n) in &differing {
                self.changed(at, at + n);
            }
            // Sized to each stretch read (`back_piece`): a zeroed 64 KiB per
            // range, most of whose ranges differ nowhere, was most of the
            // work for small ranges.
            let (mut title, mut mask, mut runs) = (Vec::new(), Vec::new(), Vec::new());
            for (at, n) in differing {
                // SAFETY: inside the mapping; only the submitting thread
                // writes it.
                let host = unsafe { std::slice::from_raw_parts_mut(self.data.add(at), n) };
                let old = &before[at - from..at - from + n];
                let read = |first: usize, title: &mut [u8]| crate::host::read_into((start + at + first) as *const u8, title);
                let Some((first, n)) = back_piece(host, old, &mut title, &mut mask, &mut runs, read) else {
                    continue;
                };
                // Title memory as read, beside it with the card's bytes put
                // in: only the dwords that differ are written.
                let was: Vec<u8> = title.iter().zip(&mask).map(|(now, changed)| now ^ changed).collect();
                if !runs.is_empty() {
                    written += put_changed(start + at + first, &was[..n], &title[..n]);
                }
            }
            // Our write shows as a title write at the copy's next refresh,
            // which copies those pages once more (some dozens of MB a
            // frame). Asking about the whole range here, to note them
            // current, cost more: 19-31 askings a frame over 110-174 MB of
            // view memory, each a walk of its guards.
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::BackSyncUs, syncing.elapsed().as_micros() as u64);
        }
        written
    }

    /// Offsets `[from, to)` of the copy are compared with the snapshot: for
    /// the frame line's counts.
    fn compared(&self, from: usize, to: usize) {
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackCompared, (to - from) as u64);
        let (bytes, ranges) = if self.window { (2, 5) } else { (3, 6) };
        BACK_CLASS[bytes].fetch_add((to - from) as u64, Ordering::Relaxed);
        BACK_CLASS[ranges].fetch_add(1, Ordering::Relaxed);
        if !self.window && self.len >= 1 << 20 {
            BACK_CLASS[4].fetch_add((to - from) as u64, Ordering::Relaxed);
        }
    }

    /// [`relay`]: the declared range `[address, address + len)` of a copy
    /// in the PC's memory is about to be looked through
    /// (`crate::shadow::find_all`) by the thread that settles: counted as
    /// [`Shadow::copy_back_with`] counts it.
    pub(crate) fn relay_compared(&self, address: usize, len: usize) {
        let (from, to) = self.inside(address, len);
        self.compared(from, to);
    }

    /// [`relay`], for a copy in the PC's memory: offsets `[at, at + n)`
    /// are a 64 KiB piece of a declared range that differed from the
    /// snapshot when it was looked through. What the card wrote there
    /// since the snapshot was last brought up goes into title memory, from
    /// the first to the last such byte, and into the snapshot, so that the
    /// next flight's merge finds only what the card writes from now on.
    /// The copy is read once and never written: a later flight's shaders
    /// may be writing it at this moment. Under the snapshot's lock, which
    /// [`Shadow::merge_under_writes`] holds while it reads title memory
    /// and puts the title's bytes into the copy and the snapshot: the two
    /// never see each other half done. `now` and `title` are scratch
    /// memory. Returns the bytes written to title memory.
    pub(crate) fn relay_merge(&self, at: usize, n: usize, now: &mut Vec<u8>, title: &mut Vec<u8>) -> usize {
        let start = self.start as usize;
        if self.card.is_some() || n == 0 || at + n > self.len as usize {
            return 0;
        }
        let mut snapshot = self.before.lock().unwrap_or_else(|e| e.into_inner());
        let Some(before) = snapshot.as_mut() else {
            return 0;
        };
        now.clear();
        now.reserve(n);
        // SAFETY: inside the copy's mapping (checked above), read into
        // room just reserved; the card may write the mapping meanwhile, and
        // each byte read is one it held at some moment.
        unsafe {
            std::ptr::copy_nonoverlapping(self.data.add(at), now.as_mut_ptr(), n);
            now.set_len(n);
        }
        // SAFETY: the snapshot's allocation holds the copy's length
        // (`writing`), and these offsets are in a range declared and not
        // done with, whose bytes it holds; nothing else touches them
        // without the lock held here.
        let held = unsafe { std::slice::from_raw_parts_mut(before.as_mut_ptr().add(at), n) };
        let Some(first) = first_difference(now, held) else {
            return 0;
        };
        let last = last_difference(now, held).unwrap_or(first);
        let (at, n) = (at + first, last + 1 - first);
        let (now, held) = (&now[first..=last], &mut held[first..=last]);
        title.clear();
        title.resize(n, 0);
        // Title memory not there: looked at again when the next flight
        // that declared the range lands (the snapshot stays as it is).
        if !crate::host::read_into((start + at) as *const u8, title) {
            return 0;
        }
        let was = title.clone();
        if !merge_piece(now, held, title) {
            return 0;
        }
        put_changed(start + at, &was, title)
    }

    /// The 64 KiB pieces (cut at multiples of 64 KiB of title memory) of
    /// `[from, to)` of the copy that differ from `before` (the bytes from
    /// `from` on), as (offset, bytes) in order; compared on several threads
    /// when the range is big.
    fn differing(&self, from: usize, to: usize, before: &[u8]) -> Vec<(usize, usize)> {
        let (start, data) = (self.start as usize, self.data as usize);
        let scan = |a: usize, b: usize| -> Vec<(usize, usize)> {
            let mut found = Vec::new();
            let mut at = a;
            while at < b {
                let n = (PIECE - (start + at) % PIECE).min(b - at);
                // SAFETY: inside the mapping, which nothing writes while a
                // submission's results are compared.
                let host = unsafe { std::slice::from_raw_parts((data + at) as *const u8, n) };
                if host != &before[at - from..at - from + n] {
                    found.push((at, n));
                }
                at += n;
            }
            found
        };
        const PER_THREAD: usize = 16 << 20;
        let threads = ((to - from) / PER_THREAD).clamp(1, 8);
        if threads == 1 {
            return scan(from, to);
        }
        // Cut on piece boundaries, so that every thread sees whole pieces.
        let cut = |i: usize| {
            if i == threads {
                return to;
            }
            let at = from + (to - from) / threads * i;
            (at - (start + at) % PIECE).max(from)
        };
        let scan = &scan;
        std::thread::scope(|s| {
            let parts: Vec<_> = (0..threads)
                .map(|i| {
                    let (a, b) = (cut(i), cut(i + 1));
                    s.spawn(move || scan(a, b))
                })
                .collect();
            parts
                .into_iter()
                .flat_map(|part| match part.join() {
                    Ok(found) => found,
                    Err(panic) => std::panic::resume_unwind(panic),
                })
                .collect()
        })
    }

    /// After [`Shadow::copy_back`] of a submission's ranges: every submitted
    /// step that declared one of `ranges` (`(address, end)`, as declared) is
    /// done with it (one submission runs at a time), and the snapshot with
    /// the last range.
    ///
    /// With [`relay`] several submissions may hold a range: `ranges` are
    /// those of one of them (each once), and a range is done with when the
    /// last submission that declared it is ([`Flights`]).
    pub(crate) fn copy_back_done(&self, ranges: &[(usize, usize)]) {
        if self.place.is_some() {
            return;
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if relay() {
            let free = self.flights.lock().unwrap_or_else(|e| e.into_inner()).done(ranges);
            pending.retain(|r| free.binary_search(r).is_err());
        } else {
            pending.retain(|r| !ranges.contains(r));
        }
        if !pending.is_empty() || self.card.is_some() {
            return;
        }
        if keeps() {
            // Kept for the next submission, if it is worth it (a megabyte
            // or more) and there is room.
            let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            if !kept.1 && self.len >= 1 << 20 {
                if KEPT_BYTES.fetch_add(self.len, Ordering::Relaxed) + self.len <= kept_most() {
                    kept.1 = true;
                } else {
                    KEPT_BYTES.fetch_sub(self.len, Ordering::Relaxed);
                }
            }
            if kept.1 {
                return;
            }
            // Given back: nothing of it is current next time. (The lock
            // on the pieces ends here: `copy_back` takes it while it holds
            // the snapshot's.)
            kept.0.clear();
        }
        if let Some(bytes) = self.before.lock().unwrap_or_else(|e| e.into_inner()).take() {
            give_back(bytes);
        }
    }

    /// The 64 KiB pieces (cut at multiples of 64 KiB of title memory, as
    /// [`Shadow::differing`] cuts them) that hold offsets `[from, to)` of
    /// the copy; `from < to`.
    fn pieces(&self, from: usize, to: usize) -> std::ops::Range<usize> {
        pieces_of(self.start as usize, from, to)
    }

    /// The offsets in the copy that piece `piece` holds.
    fn piece(&self, piece: usize) -> (usize, usize) {
        piece_at(self.start as usize, self.len as usize, piece)
    }

    /// The copy's bytes at offsets `[from, to)` change: a kept snapshot is
    /// not current there any more.
    fn changed(&self, from: usize, to: usize) {
        if !keeps() || from >= to {
            return;
        }
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if kept.0.is_empty() {
            return;
        }
        for piece in self.pieces(from, to) {
            kept.0[piece] = false;
        }
    }

    /// Whether shaders of a submission not yet copied back may be writing
    /// the copy.
    pub(crate) fn writes_pending(&self) -> bool {
        !self.pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Whether one of those submissions may be writing in title memory
    /// `[from, to)`.
    pub(crate) fn writes_pending_in(&self, from: usize, to: usize) -> bool {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, e)| a < to && e > from)
    }

    /// Whether [`Shadow::update`] of `[address, address + len)` would leave
    /// title bytes behind: a range shaders may be writing holds a page the
    /// title wrote since the copy last took it. The answer comes from the
    /// write-watch journal alone, as the submission's one asking left it
    /// (`crate::watch::asked`); where the journal cannot say (memory not
    /// write-watched, a range not asked about) it is yes. A page the copy
    /// never took whole counts as written if the title ever wrote it.
    ///
    /// For submissions sent to the card without a wait
    /// (`crate::host::late`): the ranges are those of flights in the air,
    /// which are then settled before this refresh.
    pub(crate) fn stale_under_writes(&self, address: usize, len: usize) -> bool {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return false;
        }
        let busy: Vec<(usize, usize)> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|&&(a, e)| a < to && e > from)
            .map(|&(a, e)| (a.max(from), e.min(to)))
            .collect();
        if busy.is_empty() {
            return false;
        }
        if self.watched.load(Ordering::Relaxed) == NOT_WATCHED {
            return true;
        }
        let base = start / PAGE;
        let copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        busy.into_iter().any(|(a, e)| match crate::watch::asked(a, e) {
            Some((_, written)) => !stale_pages_in(base, &copied, a, e, &written).is_empty(),
            None => true,
        })
    }

    /// Where [`Shadow::stale_under_writes`] says yes: puts the bytes the
    /// title changed into the copy, in the ranges shaders may be writing,
    /// and only those bytes, so that what the shaders write beside them
    /// stays (`crate::host::late_exact`). For each page of such a range
    /// that the title wrote since the copy last took it, title memory as
    /// it is now is compared with what the copy held when the range was
    /// given to the shaders: the copy's CPU side for a copy in the card's
    /// memory (the changed runs go up before the next submission, each a
    /// copy of its own bytes, `runs_left` of them at most), the snapshot
    /// for the others (the changed bytes go into the copy and into the
    /// snapshot, so the compare after the card ran takes them for the
    /// title's and not the shaders').
    ///
    /// Where nothing says which pages the title wrote (memory that is not
    /// watched), up to `whole_left` bytes are compared whole, every page
    /// ([`under_unwatched_bytes`]), and what they take is taken off it.
    ///
    /// Whether the caller must still settle the flights: the journal
    /// cannot say what was written (and `whole_left` is too little), a
    /// snapshot is missing, or `runs_left` ran out. Pages done before that
    /// stay done.
    pub(crate) fn merge_under_writes(
        &self,
        address: usize,
        len: usize,
        runs_left: &mut usize,
        whole_left: &mut usize,
    ) -> bool {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return false;
        }
        let busy: Vec<(usize, usize)> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|&&(a, e)| a < to && e > from)
            .map(|&(a, e)| (a.max(from), e.min(to)))
            .collect();
        if busy.is_empty() {
            return false;
        }
        let unwatched = self.watched.load(Ordering::Relaxed) == NOT_WATCHED;
        if unwatched && *whole_left == 0 {
            note_stale(0);
            return true;
        }
        // The declared ranges overlap (views of the title's whole heap from
        // dozens of offsets): as one range each page is asked about and
        // compared once. Every byte of it is in a declared range, and of a
        // copy in the PC's memory in the snapshot.
        let busy = if unwatched || crate::watch::light() { joined(busy) } else { busy };
        let base = start / PAGE;
        for (a, e) in busy {
            // As the refresh itself asks (`update_free`): the journal if
            // the submission's asking covered the range, else the kernel,
            // else the guards. The journal alone said nothing for copies
            // of view memory, which is guarded and not write-watched, and
            // those were all the cases seen: the flights were settled
            // several times a frame for "0 pages looked at".
            let known = if unwatched { None } else { crate::watch::writes(a, e, true) };
            // The asking whose answer the pages taken are noted with; none
            // for memory nothing watches, every page of which is compared.
            let (now, stale): (Option<u64>, Vec<usize>) = match known {
                Some((now, written)) => {
                    let copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
                    (Some(now), stale_pages_in(base, &copied, a, e, &written))
                }
                None if e - a <= *whole_left => {
                    *whole_left -= e - a;
                    STALE_LEFT[4].fetch_add(1, Ordering::Relaxed);
                    STALE_LEFT[5].fetch_add((e - a) as u64, Ordering::Relaxed);
                    (None, (a / PAGE..e.div_ceil(PAGE)).collect())
                }
                None => {
                    note_stale(if unwatched { 0 } else { 1 });
                    return true;
                }
            };
            if stale.is_empty() {
                continue;
            }
            // The lock of the copy's reference (the snapshot, or the
            // CPU's side of a copy in the card's memory), from before
            // title memory is read until the title's bytes are in: with
            // the copy-back on its own thread ([`relay`]) that thread
            // puts what the card wrote into title memory and into the
            // reference under the same lock, and a page read before
            // such a merge and compared after it would take the card's
            // bytes for the title's.
            let merging = self.merging.write().unwrap_or_else(|e| e.into_inner());
            let mut before = self.before.lock().unwrap_or_else(|e| e.into_inner());
            let held = if self.card.is_some() {
                self.data as usize
            } else {
                before.as_mut().map_or(0, |snapshot| snapshot.as_mut_ptr() as usize)
            };
            if held == 0 {
                note_stale(3);
                return true;
            }
            // A page's part in the range, compared and put in: the runs it
            // changed; none for a page that is not there (left as it is, and
            // looked at again next time) or that had too many.
            type Done = Option<Vec<(usize, usize)>>;
            let left = std::sync::atomic::AtomicI64::new(*runs_left as i64);
            let over = std::sync::atomic::AtomicBool::new(false);
            let done: Vec<Mutex<Done>> = stale.iter().map(|_| Mutex::new(None)).collect();
            let page_of = |i: usize| -> (usize, usize) { ((stale[i] * PAGE).max(a), ((stale[i] + 1) * PAGE).min(e)) };
            let one = |i: usize| {
                let (lo, hi) = page_of(i);
                if lo < hi && !over.load(Ordering::Relaxed) {
                    // SAFETY: the reference holds the copy's bytes at the
                    // copy's offsets, and these are in a declared range; the
                    // locks held above keep out what else writes them, and
                    // no two pages are the same.
                    let runs = unsafe { self.merge_page_under_writes(lo, hi - lo, held as *mut u8, &left) };
                    match runs {
                        Ok(runs) => *done[i].lock().unwrap_or_else(|e| e.into_inner()) = runs,
                        Err(()) => over.store(true, Ordering::Relaxed),
                    }
                }
            };
            // (Not on the threads of `wide`: the thread that waits there
            // takes whatever work comes, and a landing's takes the lock.)
            if stale.len() > 2 && under_wide() {
                crate::land::each_under(stale.len(), &one);
            } else {
                (0..stale.len()).for_each(one);
            }
            *runs_left = left.into_inner().max(0) as usize;
            let mut taken = Vec::new();
            for (i, runs) in done.into_iter().enumerate() {
                let Some(runs) = runs.into_inner().unwrap_or_else(|e| e.into_inner()) else {
                    continue;
                };
                let (lo, hi) = ((stale[i] * PAGE).max(a), ((stale[i] + 1) * PAGE).min(e));
                MERGED[1].fetch_add(runs.len() as u64, Ordering::Relaxed);
                MERGED[2].fetch_add(runs.iter().map(|r| r.1 as u64).sum(), Ordering::Relaxed);
                self.card_changed_runs(runs.into_iter().map(|(r, m)| (lo - start + r, lo - start + r + m)));
                // Taken, if the range holds all of the page that is in the
                // copy; else the rest of it is the refresh's, which notes
                // only whole pages, and the page is looked at again.
                if lo < hi && (stale[i] * PAGE).max(start) >= a && ((stale[i] + 1) * PAGE).min(end) <= e {
                    taken.push(stale[i]);
                }
            }
            drop(before);
            drop(merging);
            if let Some(now) = now {
                let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
                for page in taken {
                    if let Some(at) = copied.get_mut(page - base) {
                        *at = now;
                    }
                }
            }
            if over.into_inner() {
                note_stale(2);
                return true;
            }
        }
        false
    }

    /// Of [`Shadow::merge_under_writes`]: title memory `[lo, lo + n)`, in one
    /// page, compared with the reference, which begins at `held`, and put in.
    /// The runs that changed, none if it cannot be read, and an error if
    /// there were more to copy one by one than `left`.
    ///
    /// # Safety
    /// The reference holds the copy's length, and nothing else writes these
    /// bytes of it during the call.
    unsafe fn merge_page_under_writes(
        &self,
        lo: usize,
        n: usize,
        held: *mut u8,
        left: &std::sync::atomic::AtomicI64,
    ) -> Result<Option<Vec<(usize, usize)>>, ()> {
        thread_local! {
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        TITLE.with_borrow_mut(|title| {
            title.resize(PAGE, 0);
            let title = &mut title[..n];
            if !crate::host::read_into(lo as *const u8, title) {
                return Ok(None);
            }
            MERGED[0].fetch_add(1, Ordering::Relaxed);
            let at = lo - self.start as usize;
            // SAFETY: the caller's.
            let held = unsafe { std::slice::from_raw_parts_mut(held.add(at), n) };
            if self.card.is_some() {
                // Whole words go up as pairs, all of them in one
                // dispatch: only what is a copy of its own counts.
                let runs = if crate::host::words_under() { word_runs(lo, title, held) } else { changed_runs(title, held) };
                let own = |&&(r, m): &&(usize, usize)| !crate::host::words_under() || !crate::host::goes_as_words(at + r, m);
                let copies = runs.iter().filter(own).count() as i64;
                if copies > 0 && left.fetch_sub(copies, Ordering::Relaxed) < copies {
                    return Err(());
                }
                let was = (!runs.is_empty() && crate::host::upcheck::on()).then(|| held.to_vec());
                for &(r, m) in &runs {
                    held[r..r + m].copy_from_slice(&title[r..r + m]);
                }
                if let Some(was) = was {
                    crate::host::upcheck::note(self.id, at, &was, held);
                }
                return Ok(Some(runs));
            }
            let runs = changed_runs(title, held);
            for &(r, m) in &runs {
                // SAFETY: inside the copy's mapping. The card may be
                // writing the copy beside these bytes; they are
                // written here and nothing around them.
                unsafe { std::ptr::copy_nonoverlapping(title.as_ptr().add(r), self.data.add(at + r), m) };
                held[r..r + m].copy_from_slice(&title[r..r + m]);
            }
            Ok(Some(runs))
        })
    }

    /// At submission: copies what changed of `[address, address + len)`
    /// since it was last copied (all of it if the memory is not
    /// write-watched). Returns the bytes copied.
    pub(crate) fn update(&self, address: usize, len: usize) -> usize {
        // In place: the card reads title memory itself.
        if self.place.is_some() {
            return 0;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return 0;
        }
        // (A sparse window's CPU side is committed where it is written.)
        self.sparse_ensure(from - start, to - start);
        let mut busy: Vec<(usize, usize)> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .filter(|&(a, e)| a < to && e > from)
            .collect();
        if !busy.is_empty() {
            // Around ranges shaders are writing: the gaps, each as below
            // (most submissions of a busy scene have such ranges; copying
            // the gaps whole cost about a second a frame).
            busy.sort_unstable();
            let (mut at, mut bytes) = (from, 0);
            for (a, e) in busy {
                if a > at {
                    bytes += self.update_free(at, a);
                }
                at = at.max(e);
            }
            if at < to {
                bytes += self.update_free(at, to);
            }
            return bytes;
        }
        self.update_free(from, to)
    }

    /// Whether [`Shadow::update`] of `[address, address + len)` would copy
    /// nothing, and knows it without asking anything
    /// (`crate::watch::nothing_new`). `false` if it would have to ask.
    pub(crate) fn nothing_new(&self, address: usize, len: usize) -> bool {
        if self.place.is_some() {
            return true;
        }
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (address.max(start), (address + len).min(end));
        if from >= to {
            return true;
        }
        if !matches!(self.watched.load(Ordering::Relaxed), 1 | GUARDED) {
            return false;
        }
        // Around ranges shaders are writing the refresh asks gap by gap.
        if self.pending.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, e)| a < to && e > from) {
            return false;
        }
        let copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        let same = crate::watch::nothing_new(from, to, start / PAGE, &copied, self.ranged(from, to));
        #[cfg(feature = "diagnostics")]
        if same {
            use crate::copystat::{C, add};
            add(C::Checked, (to - from) as u64);
            add(C::Unchanged, (to - from) as u64);
        }
        same
    }

    /// The latest asking after which a range that holds `[from, to)` was
    /// taken whole (0: none is known). The caller holds `copied`'s lock.
    fn ranged(&self, from: usize, to: usize) -> u64 {
        let ranged = self.ranged.lock().unwrap_or_else(|e| e.into_inner());
        ranged.iter().filter(|r| r.0 <= from && to <= r.1).map(|r| r.2).max().unwrap_or(0)
    }

    /// [`Shadow::update`] of `[from, to)` (inside the buffer) where no
    /// shader writes.
    fn update_free(&self, from: usize, to: usize) -> usize {
        if self.watched.load(Ordering::Relaxed) != NOT_WATCHED {
            if let Some((now, written)) = crate::watch::writes(from, to, true) {
                // The write-watched copy below writes the copy's bytes
                // without telling the last bytes kept for unwatched memory.
                self.forget_held(from, to);
                // (A range whose blocks rest after a write has no guard now.)
                let guarded = crate::watch::guarded(from, to) || self.watched.load(Ordering::Relaxed) == GUARDED;
                self.watched.store(if guarded { GUARDED } else { 1 }, Ordering::Relaxed);
                let copied = self.copy_stale(from, to, now, &written);
                self.refresh_check(from, to);
                #[cfg(feature = "diagnostics")]
                {
                    use crate::copystat::{C, add};
                    add(C::Checked, (to - from) as u64);
                    add(C::Unchanged, (to - from).saturating_sub(copied) as u64);
                }
                return copied;
            }
            self.watched.store(NOT_WATCHED, Ordering::Relaxed);
        }
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        let copied = if self.digest_fits(to - from) {
            self.copy_digested(from, to)
        } else {
            if self.has_held.load(Ordering::Relaxed) {
                self.forget_held(0, usize::MAX);
            }
            self.copy(from, to)
        };
        WHOLE_LOOKED.fetch_add((to - from) as u64, Ordering::Relaxed);
        WHOLE_COPIED.fetch_add(copied as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            crate::copystat::add(crate::copystat::C::WholeBytes, copied as u64);
            crate::copystat::whole(from, to - from, copied, started.elapsed().as_micros() as u64);
        }
        copied
    }

    /// Whether a range of `len` bytes of memory that is not watched is
    /// copied by what changed in it ([`Shadow::copy_digested`]).
    fn digest_fits(&self, len: usize) -> bool {
        // Not where something else writes the copy's bytes: shaders
        // (declared, or not: `changes_only`), whose results the kept bytes
        // do not know; and not where the diagnostic reads the copy.
        len >= WHOLE_PIECE
            && whole_digest()
            && !self.written.load(Ordering::Relaxed)
            && !self.changes_only.load(Ordering::Relaxed)
            && !crate::host::upcheck::on()
            && {
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::mode() == 0
                }
                #[cfg(not(feature = "diagnostics"))]
                {
                    true
                }
            }
    }

    /// [`Shadow::copy`] of `[from, to)`, but only of the 64 KiB pieces whose
    /// bytes differ from those last copied there, which are kept here
    /// ([`copy_changed_pieces`]); returns the bytes copied. Exact: a piece
    /// is skipped only when it equals, byte for byte, what the copy was
    /// last given.
    fn copy_digested(&self, from: usize, to: usize) -> usize {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (from.max(start), to.min(end));
        if from >= to {
            return 0;
        }
        let mut held = self.whole_held.lock().unwrap_or_else(|e| e.into_inner());
        let room0 = whole_room();
        let mut room = room0;
        let mut fetch = |at: usize, into: &mut [u8]| {
            // Zeros for what cannot be read, as the copy of a range does.
            crate::host::copy_mapped(into.as_mut_ptr(), at as *const u8, into.len(), false);
        };
        let mut put = |at: usize, bytes: &[u8]| {
            // SAFETY: inside the mapping (`at` and its length are within the buffer).
            crate::host::copy_mapped(unsafe { self.data.add(at - start) }, bytes.as_ptr(), bytes.len(), false);
            // After the bytes are in: a snapshot taken meanwhile is not current.
            self.changed(at - start, at - start + bytes.len());
            self.card_changed(at - start, at - start + bytes.len());
        };
        let copied = copy_changed_pieces(from, to, &mut held.0, &mut room, &mut fetch, &mut put);
        if room < room0 {
            WHOLE_HELD.fetch_add((room0 - room) as u64, Ordering::Relaxed);
        } else {
            WHOLE_HELD.fetch_sub((room - room0) as u64, Ordering::Relaxed);
        }
        self.has_held.store(!held.0.is_empty(), Ordering::Relaxed);
        copied
    }

    /// Bytes of the copy at title addresses `[from, to)` are written by
    /// something else: the bytes kept of them for [`Shadow::copy_digested`]
    /// are of before.
    fn forget_held(&self, from: usize, to: usize) {
        if !self.has_held.load(Ordering::Relaxed) {
            return;
        }
        let mut held = self.whole_held.lock().unwrap_or_else(|e| e.into_inner());
        let mut freed = 0;
        drop_overlapping(&mut held.0, from, to, None, &mut freed);
        WHOLE_HELD.fetch_sub(freed as u64, Ordering::Relaxed);
        self.has_held.store(!held.0.is_empty(), Ordering::Relaxed);
    }

    /// Diagnostic (`VICTORY_REFRESH_CHECK=1`; off by default): after a
    /// refresh of `[from, to)` that trusted the write watch or the guards,
    /// the first 256 bytes of every 64 KiB block of it are read from title
    /// memory and compared with the copy. A block that differs on three
    /// refreshes in a row was changed with nothing to tell of it (a write
    /// through another view of its pages, as DirectStorage's page
    /// destinations make) and the card reads old bytes there: said with
    /// the copy and the address. One that differs once is a write of the
    /// title's that arrived between the refresh and the look.
    fn refresh_check(&self, from: usize, to: usize) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_REFRESH_CHECK").is_some_and(|v| v == "1")) {
            return;
        }
        const SAMPLE: usize = 256;
        // Blocks found differing: how many refreshes in a row.
        static DIFFERING: Mutex<Option<std::collections::HashMap<usize, u32>>> = Mutex::new(None);
        static SAID: AtomicU64 = AtomicU64::new(0);
        let start = self.start as usize;
        let mut title = [0u8; SAMPLE];
        let mut at = from;
        while at < to {
            let n = SAMPLE.min(to - at);
            if crate::host::read_into(at as *const u8, &mut title[..n]) {
                // SAFETY: `[from, to)` lies inside the buffer (`update`),
                // so these bytes are inside the copy's mapping.
                let copy = unsafe { std::slice::from_raw_parts(self.data.add(at - start).cast_const(), n) };
                let mut map = DIFFERING.lock().unwrap_or_else(|e| e.into_inner());
                let map = map.get_or_insert_with(Default::default);
                if copy == &title[..n] {
                    map.remove(&at);
                } else {
                    let times = map.entry(at).or_insert(0);
                    *times += 1;
                    if *times == 3 {
                        let said = SAID.fetch_add(1, Ordering::Relaxed) + 1;
                        if said <= 64 || said.is_power_of_two() {
                            tracing::warn!(
                                said,
                                copy = self.id,
                                copy_start = format_args!("{start:#x}"),
                                copy_bytes = self.len,
                                address = format_args!("{at:#x}"),
                                refreshed = format_args!("{from:#x}..{to:#x}"),
                                on_the_card = self.card.is_some(),
                                window = self.window,
                                "a host copy of title memory is stale after its refresh, three times in a row:                                  the memory changed with nothing to tell of it (VICTORY_REFRESH_CHECK=1)"
                            );
                        }
                    }
                }
            }
            // The first bytes of the next 64 KiB block.
            at = (at / PAGE + 1) * PAGE;
        }
    }

    /// Copies the pages of `[from, to)` written after their last copy
    /// (`written`: last writes by page, in page order; `now`: this
    /// asking), whole pages within the buffer.
    fn copy_stale(&self, from: usize, to: usize, now: u64, written: &[(usize, u64)]) -> usize {
        let base = self.start as usize / PAGE;
        let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        let mut writes = written.iter().peekable();
        // Pages the range holds in part are never noted in `copied`, and
        // were copied again at every refresh of the range, written or not:
        // of the heap's buffer views alone two ends for each of 4,400
        // copies, every frame. A range that was taken whole, and not written
        // since, is as it was.
        let ranged = if crate::watch::light() { self.ranged(from, to) } else { 0 };
        let (mut runs, mut run) = (Vec::new(), None::<(usize, bool)>);
        // Pages taken before and written since: in the order of their runs.
        let mut again_at: Vec<(usize, u64)> = Vec::new();
        let last = (to - 1) / PAGE;
        for page in from / PAGE..=last {
            let write = match writes.peek() {
                Some(&&(p, w)) if p == page => {
                    writes.next();
                    w
                }
                _ => 0,
            };
            let at = &mut copied[page - base];
            let taken = (*at).max(ranged);
            if taken == 0 || write > taken {
                // A page only partly in the range is copied in part: it
                // stays stale for the rest.
                let (start, end) = (self.start as usize, (self.start + self.len) as usize);
                if (page * PAGE).max(start) >= from && ((page + 1) * PAGE).min(end) <= to {
                    *at = now;
                }
                // Cut where pages taken before meet pages never taken.
                let again = taken != 0;
                if again {
                    again_at.push((page, taken));
                }
                if let Some((first, known)) = run
                    && known != again
                {
                    runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
                    run = None;
                }
                run.get_or_insert((page, again));
            } else if let Some((first, known)) = run.take() {
                runs.push(((first * PAGE).max(from), (page * PAGE).min(to), known));
            }
        }
        // Cut to the range: next to it shaders may be writing the copy.
        if let Some((first, known)) = run {
            runs.push(((first * PAGE).max(from), ((last + 1) * PAGE).min(to), known));
        }
        let runs = by_parts(runs, &again_at, &crate::watch::parts_written(&again_at));
        let bytes = self.take_all(runs);
        if crate::watch::light() {
            // All of the range is in the copy as of this asking.
            let mut ranged = self.ranged.lock().unwrap_or_else(|e| e.into_inner());
            ranged[0] = (from, to, now);
            if to - from >= ranged[1].1 - ranged[1].0 {
                ranged[1] = (from, to, now);
            }
        }
        bytes
    }

    /// [`Shadow::take`] of `runs` (from, to, known), on several threads if
    /// they are long: the big heap's copy has some 4 MB of them in each of
    /// 14 refreshes a frame, on one thread while the others had nothing.
    fn take_all(&self, runs: Vec<(usize, usize, bool)>) -> usize {
        const LONG: usize = 1 << 20;
        const PART: usize = 256 << 10;
        let bytes = runs.iter().map(|r| r.1 - r.0).sum();
        if bytes < LONG || !crate::watch::light() {
            for (from, to, known) in runs {
                self.take(from, to, known);
            }
            return bytes;
        }
        let mut parts = Vec::with_capacity(bytes / PART + runs.len());
        for (from, to, known) in runs {
            let mut at = from;
            while at < to {
                // Whole pages to a part.
                let next = ((at / PAGE) * PAGE + PART).min(to);
                parts.push((at, next, known));
                at = next;
            }
        }
        let this = std::ptr::from_ref(self) as usize;
        wide_each(parts.len(), move |i| {
            // SAFETY: `wide_each` returns when every part is done, before
            // the borrow of `self` ends. The parts lie apart.
            let this = unsafe { &*(this as *const Shadow) };
            let (from, to, known) = parts[i];
            this.take(from, to, known);
        });
        bytes
    }

    /// What shaders wrote in `[from, to)` (offsets) was put into title memory.
    fn note_landing(&self, from: usize, to: usize) {
        let first = self.start as usize / KERNEL_PAGE;
        let pages = (self.start as usize + from) / KERNEL_PAGE - first..(self.start as usize + to).div_ceil(KERNEL_PAGE) - first;
        let mut bits = self.landings.lock().unwrap_or_else(|e| e.into_inner());
        if bits.is_empty() {
            let all = (self.start + self.len).div_ceil(KERNEL_PAGE as u64) as usize - first;
            bits.resize(all.div_ceil(64), 0);
        }
        for page in pages {
            bits[page / 64] |= 1 << (page % 64);
        }
        self.landing.store(true, Ordering::Release);
    }

    /// [`Shadow::take`] of `[from, to)`, which the copy held before and which
    /// is written since: where it may be only the landing that wrote it, the
    /// 4 KiB that title memory and the CPU's side have alike are left as they
    /// are, and nothing of them is sent ([`land_echo`]).
    fn take_landed(&self, from: usize, to: usize) -> usize {
        thread_local! {
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let start = self.start as usize;
        let first = start / KERNEL_PAGE;
        // Runs of pages noted, and not noted (any more).
        let mut runs: Vec<(usize, usize, bool)> = Vec::new();
        {
            let mut bits = self.landings.lock().unwrap_or_else(|e| e.into_inner());
            let mut at = from;
            while at < to {
                let next = ((at / KERNEL_PAGE + 1) * KERNEL_PAGE).min(to);
                let page = at / KERNEL_PAGE - first;
                let noted = bits.get(page / 64).is_some_and(|word| word >> (page % 64) & 1 != 0);
                // (A page looked at in part is looked at again.)
                if noted && next - at == KERNEL_PAGE {
                    bits[page / 64] &= !(1 << (page % 64));
                }
                match runs.last_mut() {
                    Some(last) if last.2 == noted && next - last.0 <= PAGE => last.1 = next,
                    _ => runs.push((at, next, noted)),
                }
                at = next;
            }
        }
        TITLE.with_borrow_mut(|title| {
            for (from, to, noted) in runs {
                if !noted {
                    self.copy(from, to);
                    continue;
                }
                title.resize(to - from, 0);
                // (Pages that are not there read as zeros.)
                crate::host::copy_mapped(title.as_mut_ptr(), from as *const u8, to - from, false);
                let mut at = from;
                while at < to {
                    let next = ((at / KERNEL_PAGE + 1) * KERNEL_PAGE).min(to);
                    let title = &title[at - from..next - from];
                    // SAFETY: inside the mapping of the copy's CPU side, which
                    // nothing else reads or writes there: no shader's range
                    // holds it, and the parts of a refresh lie apart.
                    let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at - start), next - at) };
                    if title == held {
                        ECHO[0].fetch_add((next - at) as u64, Ordering::Relaxed);
                    } else {
                        ECHO[1].fetch_add((next - at) as u64, Ordering::Relaxed);
                        held.copy_from_slice(title);
                        self.changed(at - start, next - start);
                        self.card_changed(at - start, next - start);
                    }
                    at = next;
                }
            }
        });
        to - from
    }

    /// Copies title memory `[from, to)` (inside the buffer) into the copy;
    /// `known`: the copy held it before ([`send_changed`]).
    fn take(&self, from: usize, to: usize, known: bool) -> usize {
        thread_local! {
            /// A page of title memory, as read.
            static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let Some(card) = self.card.as_ref().filter(|_| self.changes_only.load(Ordering::Relaxed) || send_changed()) else {
            if known && self.card.is_some() && self.landing.load(Ordering::Acquire) && land_echo() && !crate::host::upcheck::on() {
                return self.take_landed(from, to);
            }
            return self.copy(from, to);
        };
        let whole = !known && card.before.lock().unwrap_or_else(|e| e.into_inner()).is_none();
        let start = self.start as usize;
        TITLE.with_borrow_mut(|title| {
            title.resize(PAGE, 0);
            let mut at = from;
            while at < to {
                let n = (PAGE - at % PAGE).min(to - at);
                let title = &mut title[..n];
                // (Pages that are not there read as zeros.)
                crate::host::copy_mapped(title.as_mut_ptr(), at as *const u8, n, false);
                // SAFETY: inside the mapping of the copy's CPU side, which
                // nothing else reads or writes there (the card copies from
                // it): no shader's range holds it, and the parts of a
                // refresh lie apart.
                let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at - start), n) };
                let was = crate::host::upcheck::on().then(|| held.to_vec());
                let runs = if whole { vec![(0, n)] } else { dword_runs(at, held, title, 0) };
                for &(a, len) in &runs {
                    held[a..a + len].copy_from_slice(&title[a..a + len]);
                    self.changed(at - start + a, at - start + a + len);
                }
                self.card_changed_runs(runs.iter().map(|&(a, len)| (at - start + a, at - start + a + len)));
                if let Some(was) = was {
                    crate::host::upcheck::note(self.id, at - start, &was, held);
                }
                SEND[0].fetch_add(n as u64, Ordering::Relaxed);
                if runs.is_empty() {
                    SEND[1].fetch_add(n as u64, Ordering::Relaxed);
                }
                SEND[2].fetch_add(runs.iter().map(|r| r.1 as u64).sum(), Ordering::Relaxed);
                SEND[3].fetch_add(runs.len() as u64, Ordering::Relaxed);
                at += n;
            }
        });
        to - from
    }

    /// Copies title memory `[from, to)`, cut to the buffer, into the copy.
    fn copy(&self, from: usize, to: usize) -> usize {
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let (from, to) = (from.max(start), to.min(end));
        self.forget_held(from, to);
        // SAFETY: inside the mapping (`from` and `to` are within the buffer).
        let at = unsafe { self.data.add(from - start) };
        if self.card.is_some() && from < to && crate::host::upcheck::on() {
            for_pieces_of(from - start, to - start, |a, b| {
                let was = self.card_held(a, b - a);
                // SAFETY: inside the mapping, as above.
                crate::host::copy_mapped(unsafe { self.data.add(a) }, (start + a) as *const u8, b - a, false);
                crate::host::upcheck::note(self.id, a, &was, &self.card_held(a, b - a));
            });
        } else {
            crate::host::copy_mapped(at, from as *const u8, to - from, false);
        }
        // After the bytes are in: a snapshot taken meanwhile is not current.
        self.changed(from - start, to - start);
        self.card_changed(from - start, to - start);
        to - from
    }

    /// Whether shaders read and write this copy in the card's own memory
    /// ([`cards`]).
    pub(crate) fn carded(&self) -> bool {
        self.card.is_some()
    }

    /// Shaders store in it what is not declared: from here on only the dwords
    /// the title changes go up ([`by_address`]).
    pub(crate) fn keep_stores(&self) {
        self.changes_only.store(true, Ordering::Relaxed);
    }

    /// Offsets `[from, to)` go up again whole, as the CPU's side has them.
    pub(crate) fn resend(&self, from: usize, to: usize) {
        self.card_changed(from, to);
    }

    /// The CPU side's bytes at offsets `[from, to)` changed: they go to the
    /// card's side before the next submission.
    fn card_changed(&self, from: usize, to: usize) {
        self.card_changed_runs(std::iter::once((from, to)));
    }

    /// [`Shadow::card_changed`] of each of `runs`.
    fn card_changed_runs(&self, runs: impl Iterator<Item = (usize, usize)>) {
        let Some(card) = &self.card else {
            return;
        };
        let mut runs = runs.filter(|r| r.0 < r.1).peekable();
        if runs.peek().is_none() {
            return;
        }
        let mut dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
        for (from, to) in runs {
            match dirty.last_mut() {
                Some(last) if from <= last.1 && to >= last.0 => *last = (last.0.min(from), last.1.max(to)),
                _ => dirty.push((from, to)),
            }
        }
        // (Under the lock: what takes the list sees it or finds it set. Told
        // once until it is taken: only `card_dirty` clears it.)
        touch_mark(&card.touched, &card.me, touched_list().then_some(&TOUCHED));
    }

    /// Whether shaders were ever declared to write it.
    pub(crate) fn written(&self) -> bool {
        self.written.load(Ordering::Relaxed)
    }

    /// `bytes` were put into title memory at `address`, and the submission
    /// being prepared copies the same to the copy at that copy's place in its
    /// list: the reference (the CPU's side of a copy in the card's memory, the
    /// snapshot) takes them and nothing is sent. What the card makes of them
    /// is then what differs from them when the submission has run. The range
    /// is declared written by it, and its sends are taken.
    pub(crate) fn placed_copy(&self, address: usize, bytes: &[u8]) {
        let (from, to) = self.inside(address, bytes.len());
        if from >= to || self.place.is_some() {
            return;
        }
        let bytes = &bytes[self.start as usize + from - address..][..to - from];
        self.sparse_ensure(from, to);
        let _merging = self.merging.write().unwrap_or_else(|e| e.into_inner());
        if self.card.is_some() {
            // SAFETY: inside the mapping of the CPU's side, in a range no
            // refresh writes; the lock keeps the landing out.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.data.add(from), bytes.len()) };
        } else if let Some(snapshot) = self.before.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            // SAFETY: the snapshot's allocation holds the copy's length.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), snapshot.as_mut_ptr().add(from), bytes.len()) };
        }
        self.changed(from, to);
    }

    /// Of a copy in the card's memory: where its CPU side is.
    pub(crate) fn card_data(&self) -> *const u8 {
        self.data
    }

    /// Diagnostics: of a copy in the card's memory, what its CPU side holds
    /// at offsets `[at, at + len)` (cut to the copy).
    pub(crate) fn card_held(&self, at: usize, len: usize) -> Vec<u8> {
        let to = (at + len).min(self.len as usize);
        if self.card.is_none() || at >= to || !self.sparse_held(at, to) {
            return Vec::new();
        }
        // SAFETY: inside the mapping; the caller holds the submission lock,
        // under which it is written but for what is being landed.
        unsafe { std::slice::from_raw_parts(self.data.add(at).cast_const(), to - at) }.to_vec()
    }

    /// Diagnostics: the offsets whose bytes have not gone to the card's side
    /// yet.
    pub(crate) fn card_dirty_now(&self) -> Vec<(usize, usize)> {
        self.card.as_ref().map_or_else(Vec::new, |c| c.dirty.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    /// Of a copy in the card's memory: the CPU's side (PC memory), the
    /// card side's bytes from before if made yet, and their size.
    /// The CPU's side is `None` where it is no host buffer but memory of ours
    /// ([`plain_sides`]): its bytes are at [`Shadow::card_data`].
    pub(crate) fn card_sides(&self) -> Option<(Option<&ID3D12Resource>, Option<ID3D12Resource>, u64)> {
        let card = self.card.as_ref()?;
        let before = card.before.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Some((card.staging.as_ref(), before, card.size))
    }

    /// Shader writes are declared for a copy in the card's memory: makes
    /// its "before" twin with `make` (bytes to buffer) if it has none.
    /// Whether one was made now: the caller fills it, whole, from the
    /// card's side before the submission's lists run. Without one (no
    /// memory) every piece of a declared range is fetched.
    pub(crate) fn card_make_before(&self, make: impl FnOnce(u64) -> Option<ID3D12Resource>) -> bool {
        let Some(card) = &self.card else {
            return false;
        };
        let mut before = card.before.lock().unwrap_or_else(|e| e.into_inner());
        if before.is_some() {
            return false;
        }
        *before = make(card.size);
        if before.is_some() {
            CARD_BYTES[1].fetch_add(card_hash_bytes(card.size), Ordering::Relaxed);
        }
        before.is_some()
    }

    /// The declared range `[address, end)` as the compare on the card
    /// takes it; `None` if none of it lies in the copy.
    pub(crate) fn card_span(&self, address: usize, end: usize) -> Option<CardSpan> {
        let (from, to) = self.inside(address, end.saturating_sub(address));
        (from < to).then(|| card_span_of(self.start as usize, from, to))
    }

    /// The pieces that hold offsets `[from, to)` of the copy (cut to it),
    /// as the card's hashing takes them.
    pub(crate) fn card_run(&self, from: usize, to: usize) -> CardSpan {
        let to = to.min(self.len as usize);
        card_span_of(self.start as usize, from.min(to.saturating_sub(1)), to)
    }

    /// The offsets of piece `i` of `span` that lie in the span.
    pub(crate) fn card_piece(&self, span: &CardSpan, i: u32) -> (usize, usize) {
        card_piece_of(self.start as usize, self.len as usize, span, i)
    }

    /// The piece that holds offset `at`.
    pub(crate) fn card_piece_of(&self, at: usize) -> u32 {
        self.pieces(at, at + 1).start as u32
    }

    /// The offsets the compare on the card hashes of a piece: what lies of
    /// it in the card's buffer (which may be longer than the copy), widened
    /// to 16 bytes.
    pub(crate) fn card_hashed(&self, piece: u32) -> (usize, usize) {
        let size = self.card_hash_size() as usize;
        card_hashed_of(self.start as usize, size, piece as usize)
    }

    /// The bytes of the copy the card's hashes cover: the title buffer's own,
    /// rounded up to the hash's 16-byte step. The card's buffer is the title
    /// buffer rounded up to 64 KiB, of which a title buffer of 288 bytes can
    /// give nothing back but those (after fxceless c36971b2).
    /// `VICTORY_CARD_HASH_LEN=0`: the whole buffer.
    pub(crate) fn card_hash_size(&self) -> u64 {
        static OWN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let size = self.card.as_ref().map_or(self.len, |c| c.size);
        if *OWN.get_or_init(|| std::env::var_os("VICTORY_CARD_HASH_LEN").is_none_or(|v| v != "0")) {
            self.len.next_multiple_of(16).min(size)
        } else {
            size
        }
    }

    /// The walls trace (`crate::host::walls_trace`): a piece of `fetched`
    /// bytes of this copy came back from the card and `written` of them
    /// went into title memory. Summed per buffer and logged once a frame:
    /// which shader-written buffers the title's CPU could see fresh in
    /// that frame, and how much of each changed.
    pub(crate) fn walls_merged(&self, fetched: usize, written: usize) {
        if !crate::host::walls_trace() {
            return;
        }
        static SEEN: Mutex<(u64, BTreeMap<u64, (u64, u32, u64, u64)>)> = Mutex::new((0, BTreeMap::new()));
        let frame = crate::frame::current();
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.0 != frame {
            let buffers: Vec<String> = seen
                .1
                .iter()
                .map(|(at, v)| format!("{at:#x}+{:#x}: {} pieces, {} fetched, {} written", v.0, v.1, v.2, v.3))
                .take(32)
                .collect();
            if !buffers.is_empty() {
                tracing::info!(
                    frame = seen.0,
                    count = seen.1.len(),
                    buffers = ?buffers,
                    "walls trace: shader-written card buffers merged into title memory in this frame"
                );
            }
            seen.1.clear();
            seen.0 = frame;
        }
        let entry = seen.1.entry(self.start).or_insert((self.len, 0, 0, 0));
        entry.1 += 1;
        entry.2 += fetched as u64;
        entry.3 += written as u64;
    }

    /// After a submission, for a copy in the card's memory: `gpu` is what
    /// the card's side holds at offset `at` on, in a piece the compare
    /// found differing. The bytes shaders wrote (those that differ from the
    /// CPU's side, which is what the card's side held when they started)
    /// go into title memory, from the first to the last of them, as
    /// [`Shadow::copy_back`] puts them; the CPU's side takes the result and
    /// sends it up before the next submission. `title` is scratch memory.
    /// Returns the bytes written to title memory.
    pub(crate) fn card_merge(&self, at: usize, gpu: &[u8], title: &mut Vec<u8>) -> usize {
        let start = self.start as usize;
        if self.card.is_none() || at + gpu.len() > self.len as usize {
            return 0;
        }
        // SAFETY: inside the mapping (checked above); only the submitting
        // thread writes it.
        let old = unsafe { std::slice::from_raw_parts_mut(self.data.add(at), gpu.len()) };
        let Some(first) = first_difference(gpu, old) else {
            return 0;
        };
        let last = last_difference(gpu, old).unwrap_or(first);
        let (at, n) = (at + first, last + 1 - first);
        let (gpu, old) = (&gpu[first..=last], &mut old[first..=last]);
        title.clear();
        title.resize(n, 0);
        let mut written = 0;
        if crate::host::read_into((start + at) as *const u8, title) {
            // The stretch as read: what the card did not change is the
            // title's, and may have been written again since.
            // As in `copy_back`: the card's byte where it is not what it
            // was before the submission, else the title's.
            let mut differs = 0u8;
            let was = title.clone();
            for ((t, g), o) in title.iter_mut().zip(gpu).zip(old.iter_mut()) {
                let wrote = if *g != *o { 0xffu8 } else { 0 };
                let merged = (*t & !wrote) | (*g & wrote);
                differs |= merged ^ *t;
                *t = merged;
                *o = merged;
            }
            if differs != 0 {
                written = put_changed(start + at, &was, title);
            }
        } else {
            // Title memory is not mapped there: the copy keeps what the
            // card wrote, as before.
            old.copy_from_slice(gpu);
        }
        // The card's side and its "before" take the result.
        self.card_changed(at, at + n);
        written
    }

    /// [`relay`], for a copy in the card's memory: `gpu` is what the
    /// card's side held at offset `at` on when a fetch sent after send
    /// `fetched_after` (`crate::host`'s order of the queue) ran, in a piece
    /// the compare found differing. The bytes that differ from the CPU's
    /// side are what shaders wrote; they go into title memory, from the
    /// first to the last of them, and into the CPU's side. Nothing is sent
    /// up afterwards (the card holds these bytes or newer ones: sending
    /// them up could undo a later flight's write), and the title's other
    /// bytes are left to the refresh.
    ///
    /// Left out: bytes of the CPU's side that hold title bytes the card
    /// had not received when the fetch ran, those still to go up and those
    /// that went up with a later send. There the card's side is the older
    /// one, and taking it for a shader's write would put it over what the
    /// title wrote. Under the CPU side's lock (the snapshot's, which such
    /// a copy has no other use for), as [`Shadow::merge_under_writes`].
    /// `title` is scratch memory. Returns the bytes written to title
    /// memory.
    pub(crate) fn card_merge_relay(&self, at: usize, gpu: &[u8], fetched_after: u64, title: &mut Vec<u8>) -> usize {
        let start = self.start as usize;
        let Some(card) = &self.card else {
            return 0;
        };
        if at + gpu.len() > self.len as usize {
            return 0;
        }
        let _side = self.before.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: inside the mapping (checked above). The offsets are in a
        // range declared and not done with, which no refresh writes; what
        // does write it (the title's bytes put in under shader writes)
        // holds the lock held here.
        let held = unsafe { std::slice::from_raw_parts_mut(self.data.add(at), gpu.len()) };
        let Some(first) = first_difference(gpu, held) else {
            return 0;
        };
        let last = last_difference(gpu, held).unwrap_or(first);
        let (at, n) = (at + first, last + 1 - first);
        let (gpu, held) = (&gpu[first..=last], &mut held[first..=last]);
        let skip: Vec<(usize, usize)> = {
            let dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
            let sent = card.sent.lock().unwrap_or_else(|e| e.into_inner());
            let mut skip: Vec<(usize, usize)> = dirty.iter().copied().filter(|&(a, b)| a < at + n && b > at).collect();
            sent.near(fetched_after, at, at + n, &mut skip);
            skip
        };
        title.clear();
        title.resize(n, 0);
        let mapped = crate::host::read_into((start + at) as *const u8, title);
        let was = title.clone();
        let mut changed = false;
        for (a, b) in outside(at, at + n, skip) {
            let (a, b) = (a - at, b - at);
            // Title memory that is not mapped: the CPU's side keeps what
            // the card wrote, as before; `title` is scratch then.
            changed |= merge_piece(&gpu[a..b], &mut held[a..b], &mut title[a..b]);
        }
        if !mapped || !changed {
            return 0;
        }
        put_changed(start + at, &was, title)
    }
}

/// For tests: copies with no host buffer behind them.
#[cfg(test)]
impl Shadow {
    /// A copy at `data` of title memory `[start, start + len)`, with a card
    /// side if `card`. It is never let go: there is no buffer to release.
    pub(crate) fn unbacked(start: u64, data: *mut u8, len: u64, card: bool) -> Arc<Shadow> {
        // SAFETY: an interface pointer nothing calls.
        let none = || unsafe { std::mem::transmute::<usize, ID3D12Resource>(8) };
        let mut shadow = Shadow::new(none(), data, 0, start, len);
        if card {
            shadow.card = Some(Card::new(Some(none()), len.next_multiple_of(PIECE as u64)));
        }
        let shadow = Arc::new(shadow);
        std::mem::forget(shadow.clone());
        shadow
    }

    /// A sparse window of the cell at `start` whose CPU side is the 4 MiB of
    /// reserved addresses at `data`, with no buffer. Never let go either.
    pub(crate) fn unbacked_sparse(start: u64, data: *mut u8) -> Arc<Shadow> {
        // SAFETY: an interface pointer nothing calls.
        let none = unsafe { std::mem::transmute::<usize, ID3D12Resource>(8) };
        let mut shadow = Shadow::new(none, data, 0, start, WINDOW);
        shadow.window = true;
        shadow.card = Some(Card::new(None, WINDOW));
        shadow.sparse = Some(sparse::Cell::new(false));
        let shadow = Arc::new(shadow);
        std::mem::forget(shadow.clone());
        shadow
    }

    /// What shaders wrote goes into title memory ([`put_changed`]).
    pub(crate) fn put(at: usize, title: &[u8], merged: &[u8]) {
        put_changed(at, title, merged);
    }

    /// What is to go up to the card, noted as sent with `number`, as
    /// [`card_dirty`] does; notes of sends up to `merged` go.
    pub(crate) fn send_up(&self, number: u64, merged: u64) -> Vec<(usize, usize)> {
        let card = self.card.as_ref().unwrap();
        let mut dirty = card.dirty.lock().unwrap();
        let ranges = std::mem::take(&mut *dirty);
        let mut sent = card.sent.lock().unwrap();
        sent.forget(merged);
        sent.note(number, ranges.clone());
        ranges
    }

    /// What is to go up to the card, taken.
    pub(crate) fn take_dirty(&self) -> Vec<(usize, usize)> {
        std::mem::take(&mut *self.card.as_ref().unwrap().dirty.lock().unwrap())
    }
}

impl Shadow {
    /// [`Shadow::card_merge_relay`] of several pieces, each within one
    /// 64 KiB block of title memory: from and to (offsets in the copy), and
    /// where the fetched bytes are. On any thread: several may land pieces
    /// of one copy, no two the same bytes. Returns the bytes put into title
    /// memory.
    ///
    /// What is left out is as there, asked once for all of them: the notes
    /// of bytes that went up (or are to go up) behind the fetch only move
    /// from `dirty` to `sent`, with a later number, and grow only by
    /// [`Shadow::merge_under_writes`], which the lock held here keeps out.
    ///
    /// # Safety
    /// The third of each piece is the address of its bytes, which stay as
    /// they are during the call.
    pub(crate) unsafe fn land_card(&self, pieces: &[(usize, usize, usize)], fetched_after: u64, notes: &mut crate::land::Notes) -> u64 {
        let Some(card) = &self.card else {
            return 0;
        };
        let waiting = std::time::Instant::now();
        let _merging = self.merging.read().unwrap_or_else(|e| e.into_inner());
        crate::land::spent(crate::land::stat::LOCK, waiting);
        let (from, to) = pieces.iter().fold((usize::MAX, 0), |(a, b), p| (a.min(p.0), b.max(p.1)));
        let skip: Vec<(usize, usize)> = {
            let dirty = card.dirty.lock().unwrap_or_else(|e| e.into_inner());
            let sent = card.sent.lock().unwrap_or_else(|e| e.into_inner());
            let mut skip: Vec<(usize, usize)> = dirty.iter().copied().filter(|&(a, b)| a < to && b > from).collect();
            sent.near(fetched_after, from, to, &mut skip);
            skip
        };
        let mut put = 0;
        for &(lo, hi, now) in pieces {
            if lo >= hi || hi > self.len as usize {
                continue;
            }
            let near: Vec<(usize, usize)> = skip.iter().copied().filter(|&(a, b)| a < hi && b > lo).collect();
            let parts: Vec<(usize, usize)> = outside(lo, hi, near).into_iter().map(|(a, b)| (a - lo, b - lo)).collect();
            // SAFETY: inside the mapping (checked above), in a range
            // declared and not done with, which no refresh writes; the
            // title's bytes are kept out by the lock; the caller's.
            // Where title memory is not mapped the CPU's side keeps what
            // the card wrote, as before.
            let merged =
                unsafe { crate::land::piece(self.start as usize + lo, now as *const u8, self.data.add(lo), &parts, true, notes, self) };
            self.walls_merged(hi - lo, merged as usize);
            if merged > 0 {
                self.note_landing(lo, hi);
            }
            put += merged;
        }
        put
    }

    /// [`Shadow::relay_merge`] of a piece `[at, at + n)` (within one 64 KiB
    /// block of title memory) of a copy in the PC's memory; on any thread,
    /// as [`Shadow::land_card`]. The copy is read once and never written.
    /// Returns the bytes put into title memory.
    pub(crate) fn land_back(&self, at: usize, n: usize, notes: &mut crate::land::Notes) -> u64 {
        if self.card.is_some() || n == 0 || at + n > self.len as usize {
            return 0;
        }
        let waiting = std::time::Instant::now();
        let _merging = self.merging.read().unwrap_or_else(|e| e.into_inner());
        crate::land::spent(crate::land::stat::LOCK, waiting);
        // The snapshot's memory stays where it is until the range is done
        // with (`copy_back_done`), which comes after this.
        let Some(held) = self.before.lock().unwrap_or_else(|e| e.into_inner()).as_mut().map(Vec::as_mut_ptr) else {
            return 0;
        };
        // SAFETY: inside the copy's mapping (checked above), which only the
        // card writes there, and inside the snapshot's allocation, which
        // holds the copy's length (`writing`): these offsets are in a range
        // declared and not done with, whose bytes it holds, and the lock
        // keeps out what else writes them. Title memory that is not there
        // is looked at again when the next flight that declared the range
        // lands.
        unsafe { crate::land::piece(self.start as usize + at, self.data.add(at), held.add(at), &[(0, n)], false, notes, self) }
    }

    /// What shaders wrote in 64 KiB block `block` (of title memory) of this
    /// copy was put into title memory beside the guard, which was noted as a
    /// write with number `now`, `before` the number of the block's last write
    /// before. If the copy held title memory's bytes of the block ahead of
    /// that it holds them still, and is noted to ([`crate::land`] says why);
    /// whether it was.
    ///
    /// That it did: it took the whole block after that write, and no other
    /// came that is not noted yet. Looked at after the note, whatever comes
    /// later has a number above it: a write of the title's takes the block's
    /// bit, until an asking has noted it.
    pub(crate) fn landed(&self, block: usize, before: u64, now: u64) -> bool {
        let Some(page) = block.checked_sub(self.start as usize / PAGE) else {
            return false;
        };
        let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        let Some(at) = copied.get_mut(page) else {
            return false;
        };
        let held = *at != 0 && *at >= before && crate::watch::block_published(block);
        if held {
            *at = (*at).max(now);
        }
        held
    }
}

#[cfg(test)]
mod land_tests {
    use super::{Card, PIECE, Shadow};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    /// A copy in the card's memory of title memory at `title` (its card side
    /// is never looked at here), all bytes 0 on the CPU's side.
    fn copy_of(title: usize, len: usize) -> Option<Shadow> {
        let (buffer, data) = crate::host::host()?.shared_buffer(len as u64)?;
        // SAFETY: the mapping, `len` bytes.
        unsafe { std::ptr::write_bytes(data, 0, len) };
        let mut shadow = Shadow::new(buffer.clone(), data, 0, title as u64, len as u64);
        shadow.card = Some(Card::new(Some(buffer), len as u64));
        Some(shadow)
    }

    /// Memory that stays (`crate::watch` knows its addresses): private, or a
    /// view noted as the runtime notes the title's.
    fn memory(len: usize, view: bool) -> usize {
        use windows_sys::Win32::System::Memory as mem;
        // SAFETY: plain allocations of our own.
        unsafe {
            if !view {
                return mem::VirtualAlloc(std::ptr::null(), len, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE) as usize;
            }
            let section = mem::CreateFileMappingW(-1isize as _, std::ptr::null(), mem::PAGE_READWRITE, 0, len as u32, std::ptr::null());
            let at = mem::MapViewOfFile(section, mem::FILE_MAP_WRITE, 0, 0, len).Value as usize;
            crate::inplace::title_memory_section(section as usize, len as u64, true);
            crate::title_memory_remapped(at, len);
            crate::inplace::title_memory_view(at, len, section as usize, 0);
            at
        }
    }

    fn random(seed: &mut u64) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed >> 8) as usize
    }

    /// [`Shadow::land_card`] leaves title memory and the CPU's side as
    /// [`Shadow::card_merge_relay`] does, with title bytes that went up
    /// behind the fetch, or have not gone up, left out.
    #[test]
    fn pieces_land_as_the_merge_one_by_one_lands_them() {
        let _views = crate::test_views_lock();
        assert!(crate::safecopy::on());
        const LEN: usize = 3 * PIECE;
        let mut seed = 0x1234_5678_9abcu64;
        for view in [false, true] {
            let (a, b) = (memory(LEN, view), memory(LEN, view));
            let (Some(one), Some(many)) = (copy_of(a, LEN), copy_of(b, LEN)) else {
                return; // no host GPU
            };
            // SAFETY: the two memories and the two mappings.
            let bytes = |at: usize| unsafe { std::slice::from_raw_parts_mut(at as *mut u8, LEN) };
            for round in 0..40u32 {
                let base: Vec<u8> = (0..LEN).map(|_| random(&mut seed) as u8).collect();
                let (mut held, mut title, mut now) = (base.clone(), base.clone(), base);
                let (mut dirty, mut sent) = (Vec::new(), Vec::new());
                for k in 0..120 {
                    let at = random(&mut seed) % LEN / 4 * 4;
                    let n = (random(&mut seed) % 900 / 4 * 4).min(LEN - at);
                    match k % 4 {
                        0 | 1 => now[at..at + n].fill(random(&mut seed) as u8),
                        2 => title[at..at + n].fill(random(&mut seed) as u8),
                        // Title bytes put into the CPU's side meanwhile.
                        _ => {
                            let byte = random(&mut seed) as u8;
                            held[at..at + n].fill(byte);
                            title[at..at + n].fill(byte);
                            if k % 8 == 3 {
                                dirty.push((at, at + n));
                            } else {
                                sent.push((at, at + n, u64::from(round % 3) + (k as u64 / 16)));
                            }
                        }
                    }
                }
                let after = 4u64;
                for (shadow, at) in [(&one, a), (&many, b)] {
                    crate::watch::writing(at, LEN);
                    bytes(at).copy_from_slice(&title);
                    bytes(shadow.data as usize).copy_from_slice(&held);
                    let card = shadow.card.as_ref().expect("made with one");
                    *card.dirty.lock().unwrap() = dirty.clone();
                    *card.sent.lock().unwrap() = super::SentRuns::of(&sent);
                }
                let pieces: Vec<(usize, usize)> = (0..3).map(|p| (p * PIECE + 16, (p + 1) * PIECE - 4)).collect();
                let mut scratch = Vec::new();
                for &(lo, hi) in &pieces {
                    one.card_merge_relay(lo, &now[lo..hi], after, &mut scratch);
                }
                let addressed: Vec<(usize, usize, usize)> =
                    pieces.iter().map(|&(lo, hi)| (lo, hi, now.as_ptr() as usize + lo)).collect();
                let mut notes = crate::land::Notes::default();
                // SAFETY: the fetched bytes are `now`'s.
                unsafe { many.land_card(&addressed, after, &mut notes) };
                notes.flush();
                assert!(bytes(a) == bytes(b), "title memory, round {round}");
                assert!(bytes(one.data as usize) == bytes(many.data as usize), "the CPU's side, round {round}");
            }
        }
    }

    /// Landings of one copy on several threads, the title writing dwords of
    /// the same blocks, and the title's bytes put into the CPU's side under
    /// the shaders' writes ([`Shadow::merge_under_writes`]), all at once. The
    /// card has never received the title's bytes: what is fetched holds older
    /// ones there, which must not be taken for shaders' writes.
    #[test]
    fn landings_and_title_bytes_going_in_keep_each_others_bytes() {
        let _views = crate::test_views_lock();
        assert!(crate::safecopy::on());
        const BLOCKS: usize = 16;
        const LEN: usize = BLOCKS * PIECE;
        let title = memory(LEN, true);
        let Some(shadow) = copy_of(title, LEN) else {
            return; // no host GPU
        };
        shadow.pending.lock().unwrap().push((title, title + LEN));
        // SAFETY: committed, aligned; touched as atomics or by the landing's
        // stores of whole dwords.
        let dword = |i: usize| unsafe { &*((title + i * 4) as *const AtomicU32) };
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let writer = s.spawn(|| {
                let mut value = 1u32;
                while !stop.load(Ordering::Relaxed) {
                    for i in (1..LEN / 4).step_by(4 * 331) {
                        assert_eq!(dword(i).swap(value, Ordering::Relaxed), value - 1, "dword {i}: undone");
                    }
                    value += 1;
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
                value - 1
            });
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let mut runs = usize::MAX;
                    assert!(!shadow.merge_under_writes(title, LEN, &mut runs, &mut 0));
                    // Sent up, as the preparing of a submission would: noted
                    // with a number behind the fetches'.
                    let card = shadow.card.as_ref().expect("made with one");
                    let mut dirty = card.dirty.lock().unwrap();
                    let mut sent = card.sent.lock().unwrap();
                    sent.note(9, std::mem::take(&mut *dirty));
                }
            });
            let mut now = vec![0u8; LEN];
            for round in 1..200u32 {
                for block in (0..BLOCKS).filter(|b| !(*b as u32 * 5 + round).is_multiple_of(3)) {
                    for i in (block * PIECE / 4 + 3..(block + 1) * PIECE / 4).step_by(4) {
                        now[i * 4..i * 4 + 4].copy_from_slice(&(round << 20 | i as u32).to_le_bytes());
                    }
                }
                let at = now.as_ptr() as usize;
                crate::land::each(BLOCKS, &|b| {
                    let mut notes = crate::land::Notes::default();
                    let (lo, hi) = (b * PIECE, (b + 1) * PIECE);
                    // SAFETY: the fetched bytes are `now`'s; each block once.
                    unsafe { shadow.land_card(&[(lo, hi, at + lo)], 8, &mut notes) };
                    notes.flush();
                });
                for i in (3..LEN / 4).step_by(4 * 53) {
                    let expect = u32::from_le_bytes(now[i * 4..i * 4 + 4].try_into().expect("four"));
                    assert_eq!(dword(i).load(Ordering::Relaxed), expect, "round {round} dword {i}");
                }
            }
            stop.store(true, Ordering::Relaxed);
            let last = writer.join().expect("nothing undone");
            assert!((1..LEN / 4).step_by(4 * 331).all(|i| dword(i).load(Ordering::Relaxed) == last));
        });
    }

    /// Memory nothing watches (private, not write-watched), under a
    /// flight's declared writes, which the title wrote in and beside:
    /// without a budget ([`under_unwatched_bytes`]) the caller waits, as
    /// before, and past it too; within it the title's changed bytes in the
    /// declared range go into the copy's reference (the CPU's side of a
    /// copy in the card's memory, which sends them up; the snapshot and the
    /// copy itself of one in the PC's memory), and nothing else does.
    #[test]
    fn title_bytes_of_unwatched_memory_go_in_under_writes_within_a_budget() {
        let _views = crate::test_views_lock();
        assert!(crate::safecopy::on());
        const LEN: usize = 4 * PIECE;
        // (offset, bytes) the title writes: two in the declared range, one
        // below it, which is the refresh's.
        const WRITES: [(usize, usize); 3] = [(PIECE + 100, 4), (2 * PIECE + 4000, 8), (40, 4)];
        let declared = (PIECE, 3 * PIECE);
        // SAFETY: memory of `LEN` bytes of the test's own.
        let bytes = |at: usize| unsafe { std::slice::from_raw_parts_mut(at as *mut u8, LEN) };
        for (card, watched) in [(true, super::NOT_WATCHED), (true, 0), (false, super::NOT_WATCHED)] {
            let title = memory(LEN, false);
            let shadow = if card {
                match copy_of(title, LEN) {
                    Some(shadow) => shadow,
                    None => return, // no host GPU
                }
            } else {
                let Some((buffer, data)) = crate::host::host().and_then(|h| h.shared_buffer(LEN as u64)) else {
                    return;
                };
                Shadow::new(buffer, data, 0, title as u64, LEN as u64)
            };
            // Not asked about yet (0: the kernel and the guards then say
            // nothing), or known not to be watched.
            shadow.watched.store(watched, Ordering::Relaxed);
            let base: Vec<u8> = (0..LEN).map(|i| (i * 7 + 3) as u8).collect();
            bytes(title).copy_from_slice(&base);
            bytes(shadow.data as usize).copy_from_slice(&base);
            if !card {
                *shadow.before.lock().unwrap() = Some(base.clone());
            }
            shadow.pending.lock().unwrap().push((title + declared.0, title + declared.1));
            for (at, n) in WRITES {
                bytes(title)[at..at + n].iter_mut().for_each(|b| *b = !*b);
            }
            let mut runs = usize::MAX;
            assert!(shadow.merge_under_writes(title, LEN, &mut runs, &mut 0), "no budget: the flights are waited for");
            let mut whole = PIECE;
            assert!(shadow.merge_under_writes(title, LEN, &mut runs, &mut whole), "past the budget");
            assert_eq!(whole, PIECE, "nothing of the budget taken by a range past it");
            assert_eq!(bytes(shadow.data as usize), &base[..], "nothing put in while waiting");
            let mut whole = LEN;
            assert!(!shadow.merge_under_writes(title, LEN, &mut runs, &mut whole), "within the budget");
            assert_eq!(whole, LEN - (declared.1 - declared.0));
            let mut expect = base.clone();
            for (at, n) in WRITES.into_iter().filter(|&(at, _)| at >= declared.0 && at < declared.1) {
                expect[at..at + n].copy_from_slice(&bytes(title)[at..at + n]);
            }
            assert!(bytes(shadow.data as usize) == &expect[..], "the declared range's changed bytes, and only those");
            if let Some(card) = &shadow.card {
                let dirty = card.dirty.lock().unwrap().clone();
                let inside = |&(from, to): &(usize, usize)| {
                    WRITES[..2].iter().any(|&(at, n)| from >= at / 4 * 4 && to <= (at + n).div_ceil(4) * 4)
                };
                assert!(!dirty.is_empty() && dirty.iter().all(inside), "sent up: the changed words alone ({dirty:?})");
            } else {
                assert!(shadow.before.lock().unwrap().as_deref() == Some(&expect[..]), "the snapshot takes them too");
            }
            // Nothing changed since: compared again, nothing more goes in.
            let mut whole = LEN;
            assert!(!shadow.merge_under_writes(title, LEN, &mut runs, &mut whole));
            assert!(bytes(shadow.data as usize) == &expect[..]);
        }
    }
}

struct Entry {
    end: u64,
    shadow: Option<Arc<Shadow>>,
}

/// Title buffers by (start address, resource), with their copy once made.
///
/// Read by every view a draw names, on all recording threads at once, and
/// written when a buffer comes, goes or gets its copy: readers share it.
static BUFFERS: std::sync::RwLock<BTreeMap<(u64, usize), Entry>> = std::sync::RwLock::new(BTreeMap::new());

fn buffers() -> std::sync::RwLockWriteGuard<'static, BTreeMap<(u64, usize), Entry>> {
    let map = BUFFERS.write().unwrap_or_else(|e| e.into_inner());
    // What threads remember of it ([`FOUND`]) is of before.
    BUFFERS_CHANGED.fetch_add(1, Ordering::SeqCst);
    map
}

/// How often [`BUFFERS`] was taken to be changed.
static BUFFERS_CHANGED: AtomicU64 = AtomicU64::new(1);

/// Answers a thread remembers.
const FOUND_MOST: usize = 1024;

/// An ask (address, bytes), the count of changes it was answered at, and the
/// answer.
type Found = (u64, u64, u64, std::sync::Weak<Shadow>);

thread_local! {
    /// The last answers of [`lookup`] out of [`BUFFERS`], by a hash of the
    /// ask: the same buffers are asked about draw after draw, from five
    /// threads, each time through the map's lock and a dozen of its nodes
    /// (several percent of the recording threads' time).
    static FOUND: std::cell::RefCell<Vec<Found>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Whether [`FOUND`] is kept (`VICTORY_QUICK_FIND=0`: not).
fn quick_find() -> bool {
    crate::toggled!("VICTORY_QUICK_FIND")
}

fn found_at(address: u64, len: u64) -> usize {
    let h = (address ^ len.rotate_left(32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (h >> 54) as usize % FOUND_MOST
}

/// What this thread remembers of an ask, if nothing changed since.
fn found(address: u64, len: u64) -> Option<Arc<Shadow>> {
    let changed = BUFFERS_CHANGED.load(Ordering::SeqCst);
    let shadow = FOUND.with(|f| {
        let f = f.borrow();
        let (a, n, at, shadow) = f.get(found_at(address, len))?;
        ((*a, *n, *at) == (address, len, changed)).then(|| shadow.upgrade()).flatten()
    })?;
    // Whoever takes the map to let a copy go that nobody holds finds it held
    // now, or had counted before: then it is not handed out.
    std::sync::atomic::fence(Ordering::SeqCst);
    (BUFFERS_CHANGED.load(Ordering::SeqCst) == changed).then_some(shadow)
}

/// Remembers an answer given while `changed` was the count.
fn remember(address: u64, len: u64, changed: u64, shadow: &Arc<Shadow>) {
    FOUND.with(|f| {
        let mut f = f.borrow_mut();
        if f.is_empty() {
            f.resize_with(FOUND_MOST, || (0, 0, 0, std::sync::Weak::new()));
        }
        f[found_at(address, len)] = (address, len, changed, Arc::downgrade(shadow));
    });
}

fn buffers_read() -> std::sync::RwLockReadGuard<'static, BTreeMap<(u64, usize), Entry>> {
    BUFFERS.read().unwrap_or_else(|e| e.into_inner())
}

/// A title buffer exists at `start` (`len` bytes).
pub(crate) fn register(resource: usize, start: u64, len: u64) {
    buffers().insert(
        (start, resource),
        Entry {
            end: start + len,
            shadow: None,
        },
    );
}

/// The title released it; lists that still hold its copy keep it alive.
pub(crate) fn unregister(resource: usize, start: u64) {
    buffers().remove(&(start, resource));
}

/// The title buffer holding `address`, as (start, length), without making
/// its copy (diagnostics: which buffer a dropped program's root view names).
#[cfg(feature = "diagnostics")]
pub(crate) fn extent(address: u64) -> Option<(u64, u64)> {
    buffers()
        .range(..=(address, usize::MAX))
        .rev()
        .take(64)
        .find(|(_, e)| e.end > address)
        .map(|(k, e)| (k.0, e.end - k.0))
}

/// Title memory `[at, at + len)` is about to show something else or be
/// given up: what is in place there (`crate::inplace`) is taken out of the
/// tables, so that the next ask makes a copy or opens the memory anew, and
/// goes when no list and no slot holds it any more. Returns how many.
pub(crate) fn in_place_let_go(at: u64, len: u64) -> u64 {
    let end = at.saturating_add(len);
    let mut gone: Vec<Arc<Shadow>> = Vec::new();
    {
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<(u64, u64)> = map
            .range((at.saturating_sub(WINDOW), 0)..(end, 0))
            .filter(|(key, shadow)| shadow.place.is_some() && key.0 + key.1 > at)
            .map(|(key, _)| *key)
            .collect();
        if !keys.is_empty() {
            // What threads remember of the table ([`LOOSE_FOUND`]) is of before.
            loose_moved();
        }
        gone.extend(keys.into_iter().filter_map(|key| map.remove(&key)));
    }
    {
        // As `lookup` finds a buffer: among the 256 that start below.
        let mut map = buffers();
        for (_, entry) in map.range_mut(..(end, 0)).rev().take(256) {
            if entry.end > at && entry.shadow.as_ref().is_some_and(|s| s.place.is_some()) {
                gone.extend(entry.shadow.take());
            }
        }
    }
    let n = gone.len() as u64;
    for shadow in gone {
        crate::host::retire(shadow);
    }
    n
}

/// For the in-place census (`crate::inplace`): the title buffers (start,
/// bytes, false) and the windows outside buffers that have a copy (start,
/// bytes, true).
pub(crate) fn spans() -> Vec<(u64, u64, bool)> {
    let mut spans: Vec<(u64, u64, bool)> = buffers_read().iter().map(|(key, entry)| (key.0, entry.end - key.0, false)).collect();
    let loose = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    spans.extend(loose.keys().map(|&(start, len)| (start, len, true)));
    spans
}

/// The copy of the innermost title buffer holding `[address, address +
/// len)`, made on first use. A `len` of 0 or 1 is an ask without a length
/// (a root view: the caller reads on to the copy's end).
pub(crate) fn find(address: u64, len: u64) -> Option<Arc<Shadow>> {
    lookup(address, len, false)
}

/// As [`find`], for an ask that is done with the copy when its list has
/// run (a draw's vertex and index buffers, indirect arguments): outside
/// buffer objects it takes a window that is there already and holds the
/// range ([`holder`]), and makes one of its own only if none does.
///
/// [`find`] names a window by the ask alone, which a descriptor slot needs
/// (the slot shows the window its view found when it was made, and the
/// pass that brings it up to date must find the same one). A draw needs no
/// such thing: it binds the copy it found and brings that copy up to date.
/// Named by the ask alone, every draw's range was a window of its own
/// wherever the windows are cut finer than 4 MiB: draws that bind
/// different ranges of the same memory then each copied their range, and
/// windows nothing asked for again for ten seconds were let go and made
/// (and copied) anew. On a 256 KiB grid three times the bytes were copied
/// per frame, with three times the write-watch askings, and ten times the
/// windows were let go.
pub(crate) fn find_any(address: u64, len: u64) -> Option<Arc<Shadow>> {
    // With whole windows (the default) there is one window to a cell and
    // nothing to choose: exactly `find`.
    if !fine() {
        return find(address, len);
    }
    lookup(address, len, true)
}

/// The copy [`find`] gives for a range inside a title buffer, if it was made.
pub(crate) fn peek(address: u64, len: u64) -> Option<Arc<Shadow>> {
    let end = address.checked_add(len.max(1))?;
    buffers_read().range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end).and_then(|(_, e)| e.shadow.clone())
}

fn lookup(address: u64, len: u64, any: bool) -> Option<Arc<Shadow>> {
    let quick = quick_find();
    if quick && let Some(shadow) = found(address, len) {
        return Some(shadow);
    }
    let end = address.checked_add(len.max(1))?;
    // Memory outside buffers: the window this thread was given for the same
    // ask, if neither table changed since ([`loose_found`]).
    let ways = loose_ways();
    if ways.found && let Some(shadow) = loose_found(address, end, len <= 1, any) {
        return Some(shadow);
    }
    {
        let map = buffers_read();
        match map.range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end) {
            // The copy is made already (nearly always).
            Some((_, Entry { shadow: Some(shadow), .. })) => {
                if quick {
                    // (Nobody changes the map while this lock is held.)
                    remember(address, len, BUFFERS_CHANGED.load(Ordering::SeqCst), shadow);
                }
                return Some(shadow.clone());
            }
            Some(_) => {}
            None => {
                // (No buffer holds the range as long as this count stands.)
                let buffers_at = BUFFERS_CHANGED.load(Ordering::SeqCst);
                drop(map);
                return loose(address, end, len <= 1, any, buffers_at, ways);
            }
        }
    }
    let mut map = buffers();
    let key = map
        .range(..=(address, usize::MAX))
        .rev()
        .take(64)
        .find(|(_, e)| e.end >= end)
        .map(|(k, _)| *k);
    let Some(key) = key else {
        let buffers_at = BUFFERS_CHANGED.load(Ordering::SeqCst);
        drop(map);
        return loose(address, end, len <= 1, any, buffers_at, ways);
    };
    let entry = map.get_mut(&key)?;
    if entry.shadow.is_none() {
        let len = entry.end - key.0;
        // Rounded up so that views ending in the buffer's last 256 bytes fit.
        // Shaders write some buffers (unordered access), so not upload memory.
        let size = len.next_multiple_of(1 << 16);
        // In place, if asked for and the memory can be opened
        // (`crate::inplace::place_for`): the buffer is the title's own
        // memory. Not the big ones `cards` puts in the card's memory: those
        // are read too often to stay in the PC's.
        let big = cards() && (size >= card_limits().0 || card_all());
        if !big && let Some(placed) = crate::inplace::place_for(key.0, len, false) {
            entry.shadow = Some(Arc::new(Shadow::placed(placed, key.0, len, false)));
            return entry.shadow.clone();
        }
        // With plain CPU sides: the card's side is asked for first, and if
        // it is given the CPU's side is pageable memory of ours, no host
        // buffer (`plain_sides`).
        let plain = plain_sides();
        if plain && let Some((on_card, data)) = plain_two(size, || card_for(size), false) {
            crate::host::name(&on_card, || format!("title buffer {:#x}+{len:#x} on the card", key.0));
            #[cfg(feature = "diagnostics")]
            crate::book::tag(&on_card, "copies of title buffers on the card, their sides in the PC's memory");
            tracing::info!(
                start = format_args!("{:#x}", key.0),
                len,
                "a buffer's host copy is in the card's memory, its CPU side in pageable memory"
            );
            // SAFETY: a live buffer.
            let gpu = unsafe { on_card.GetGPUVirtualAddress() };
            let mut shadow = Shadow::new(on_card, data, gpu, key.0, len);
            shadow.plain = size as usize;
            shadow.card = Some(Card::new(None, size));
            let shadow = Arc::new(shadow);
            carded(&shadow);
            entry.shadow = Some(shadow);
            return entry.shadow.clone();
        }
        // (`Host::shared_buffer` trimmed and asked again if memory ran out.)
        let made = {
            let _as = crate::host::SharedAs::new(crate::host::NewMemory::SharedTitleCopy);
            host()?.shared_buffer(size)
        };
        let Some((buffer, data)) = made else {
            count_no_copy();
            return None;
        };
        crate::host::name(&buffer, || format!("title buffer {:#x}+{len:#x}", key.0));
        #[cfg(feature = "diagnostics")]
        crate::book::tag(&buffer, "copies of title buffers");
        // A big one, with `cards`: shaders get a buffer in the card's own
        // memory, and the one just made is the CPU's side. (With plain sides
        // the card's side was asked for above, and turned down.)
        let (buffer, card) = match if plain { None } else { card_for(size) } {
            Some(on_card) => {
                crate::host::name(&on_card, || format!("title buffer {:#x}+{len:#x} on the card", key.0));
                #[cfg(feature = "diagnostics")]
                {
                    crate::book::tag(&buffer, "copies of title buffers on the card, the CPU's sides");
                    crate::book::tag(&on_card, "copies of title buffers on the card, their sides in the PC's memory");
                }
                tracing::info!(
                    start = format_args!("{:#x}", key.0),
                    len,
                    "a buffer's host copy is in the card's memory"
                );
                (on_card, Some(Card::new(Some(buffer), size)))
            }
            None => (buffer, None),
        };
        // SAFETY: a live buffer.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        if len >= 16 << 20 {
            tracing::info!(
                start = format_args!("{:#x}", key.0),
                len,
                "large buffer copied to the host"
            );
        } else {
            tracing::debug!(
                start = format_args!("{:#x}", key.0),
                len,
                "buffer copied to the host"
            );
        }
        let mut shadow = Shadow::new(buffer, data, gpu, key.0, len);
        shadow.card = card;
        let shadow = Arc::new(shadow);
        if shadow.card.is_some() {
            carded(&shadow);
        }
        entry.shadow = Some(shadow);
    }
    entry.shadow.clone()
}

/// Titles also use memory outside any buffer object as GPU memory (
/// the title's interface vertices, from its own allocator). Such memory
/// gets copies of the aligned windows it touches.
/// A window nothing names any more is let go ([`let_go_idle`]).
/// shortcut: a window is 4 MiB however little of it is read (the memory
/// line says how much was ever asked for, and how much was ever copied);
/// [`window`] cuts the windows of asks that give a length on a finer grid.
const WINDOW: u64 = 4 << 20;

/// The grid the windows of asks with a length are cut on, in bytes: 1 MiB
/// on a PC of 24 GiB or less, else 4 MiB ([`default_window_kb`]), unless
/// `VICTORY_WINDOW_KB` names a power of two from 64 to 4096 (`=4096`: the
/// 4 MiB grid everywhere, as before).
/// A window is the PC's memory, all of it, however little of it is read:
/// hundreds of windows held gigabytes, and all that was ever asked for in
/// them lay within half of that. On a grid of 1 MiB or 256 KiB a
/// window ends nearer to what is read. An ask without a length keeps the
/// 4 MiB grid whatever is set: a root view reads from its address to its
/// window's end, and mesh streams bound that way reach megabytes.
/// The same memory asked for with different ranges may then lie in more
/// than one window; asks done with their copy when their list has run
/// take a window that holds them already ([`find_any`]).
fn window() -> u64 {
    static GRID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *GRID.get_or_init(|| {
        let set = std::env::var("VICTORY_WINDOW_KB").ok();
        let grid = grid_of(set.as_deref(), crate::host::total_physical_ram());
        tracing::info!(kib = grid >> 10, set = set.is_some(), "the grid windows of title memory are cut on (VICTORY_WINDOW_KB)");
        grid
    })
}

/// The window grid in KiB when `VICTORY_WINDOW_KB` is not set, by the PC's
/// physical memory: 1024 with 24 GiB or less. There the windows were the PC's
/// memory that was paged out and in again: hundreds of windows held more than
/// the title memory under them, of which two thirds were ever copied, with
/// under a gigabyte of the PC's memory free and thousands of page faults a
/// frame. 4096 elsewhere, as before (and where the memory is not known).
fn default_window_kb(total_ram: Option<u64>) -> u64 {
    if total_ram.is_some_and(|bytes| bytes <= 24 << 30) { 1024 } else { 4096 }
}

/// The window grid in bytes for `VICTORY_WINDOW_KB` as set (`None`: not
/// set) on a PC of `total_ram` bytes: a setting wins, even one [`grid`]
/// refuses (that is 4 MiB, as it always was).
fn grid_of(set: Option<&str>, total_ram: Option<u64>) -> u64 {
    match set {
        Some(text) => grid(text.trim().parse::<u64>().ok()),
        None => grid(Some(default_window_kb(total_ram))),
    }
}

/// The window grid in bytes for a setting in KiB: a power of two from
/// 64 KiB to 4 MiB, 4 MiB for anything else.
fn grid(kb: Option<u64>) -> u64 {
    match kb {
        Some(kb) if kb.is_power_of_two() && (64..=4096).contains(&kb) => kb << 10,
        _ => WINDOW,
    }
}

/// The window (start, bytes) of title memory for an ask of `[address,
/// end)` on a grid of `grid` bytes.
fn window_of(address: u64, end: u64, grid: u64) -> (u64, u64) {
    let start = address & !(grid - 1);
    (start, end.next_multiple_of(grid) - start)
}

/// Whether the window of an ask without a length begins at the ask instead
/// of at the 4 MiB line below it. Such an ask (a root view) reads from its
/// address to the end of its 4 MiB cell; what lies below the lowest
/// address ever asked for in the cell is memory the host zeroed and nothing
/// reads (most windows were asked for that way, and of all windows' bytes
/// under two thirds were ever copied). With this on, the
/// window is the cell's tail from the ask's step on ([`TAIL_STEP`]); an ask
/// lower in the cell later makes a longer tail, which every ask from then
/// on takes, and the shorter one goes when nothing holds it any more.
/// shortcut: off unless `VICTORY_WINDOW_TAILS=1`. A longer tail is another
/// host buffer than the shorter one: what was bound to the shorter stays
/// right only because every list brings up to date the copy it bound
/// (`draw.rs` keeps a root view's copy with its slot). It pays only
/// together with `VICTORY_WINDOW_KB` below 4096: on the 4 MiB grid an ask
/// with a length in the same cell makes the whole cell's window, and the
/// tail is that.
fn tails() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WINDOW_TAILS").is_some_and(|v| v == "1"))
}

/// `VICTORY_WINDOW_RUNS` as set: `Some(true)` for `1`, `Some(false)` for
/// `0`, `None` if not set.
fn window_runs_set() -> Option<bool> {
    static SET: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    *SET.get_or_init(|| match std::env::var("VICTORY_WINDOW_RUNS").ok().as_deref().map(str::trim) {
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ => None,
    })
}

/// Whether the window of an ask without a length ends at the end of the run
/// of memory the title has committed there, instead of at the end of its
/// 4 MiB cell (`VICTORY_WINDOW_RUNS=1`; off by default for windows that are
/// host buffers of their own, as before).
///
/// Hundreds of such asks held more than a gigabyte at 4 MiB each, and
/// gigabytes of all windows lay over
/// pages the title has not mapped: a root view reads from its address on, and
/// what it can read ends where committed memory does.
/// shortcut: off by default for the same reason as [`tails`]: when the title
/// commits more memory behind the run, the next ask makes a longer window,
/// which is another host buffer than the shorter one a descriptor slot or a
/// list may still show (it stays right only while every list brings up to
/// date the copy it bound). And each such ask asks the system what is
/// committed in its cell. Sparse windows ([`sparse`]) have neither cost (a
/// cell is one buffer whatever its run, and what is committed is asked every
/// 250 ms), so there runs are on unless `VICTORY_WINDOW_RUNS=0`.
fn window_runs() -> bool {
    window_runs_set() == Some(true)
}

/// The window (start, bytes) an ask without a length at `address` makes with
/// [`window_runs`]: its 4 MiB cell from its start to the end of the run of
/// committed memory that holds `address` (on a 64 KiB line); the whole cell
/// where `address` is not committed memory.
fn run_window(address: u64, end: u64) -> (u64, u64) {
    let (cell, len) = window_of(address, end, WINDOW);
    (cell, sparse::run_bytes(cell, address).unwrap_or(len))
}

/// Tails begin on multiples of this. A longer tail is a new host buffer,
/// filled from title memory from its first byte to its last: begun on the
/// 64 KiB page of each ask, a cell whose asks came from the top down made
/// up to 63 of them, one after the other. On
/// this step it is 15 at most, and a tail holds up to 192 KiB it did not
/// need.
const TAIL_STEP: u64 = 256 << 10;

/// The window (start, bytes) a tail ask at `address` makes: from the ask's
/// step ([`TAIL_STEP`]) to the end of its 4 MiB cell.
fn tail_of(address: u64, end: u64) -> (u64, u64) {
    let (cell, len) = window_of(address, end, WINDOW);
    let start = address & !(TAIL_STEP - 1);
    (start, cell + len - start)
}

/// Of `windows` (start, bytes), the one an ask of `[address, end)` that
/// may take any window takes ([`find_any`]): the longest that holds the
/// whole range.
fn holder(windows: impl Iterator<Item = (u64, u64)>, address: u64, end: u64) -> Option<(u64, u64)> {
    windows
        .filter(|&(start, bytes)| start <= address && start + bytes >= end)
        .max_by_key(|&(start, bytes)| (bytes, std::cmp::Reverse(start)))
}

/// Whether windows may be smaller than their 4 MiB cell (a finer grid, or
/// tails): only then is there more than one window to choose from.
fn fine() -> bool {
    tails() || window() < WINDOW
}

/// For the memory line: the bytes of title memory the windows alive lie
/// over (each byte once), beside the windows' own bytes in
/// [`memory`]: the difference is memory that is in more than one window,
/// which is copied once for each.
#[cfg(feature = "diagnostics")]
pub(crate) fn window_cover() -> u64 {
    let loose = LOOSE.read().unwrap_or_else(|e| e.into_inner());
    cover(loose.keys().copied())
}

/// The bytes `windows` (start, bytes; in order of start) lie over, each
/// byte once.
#[cfg_attr(not(any(test, feature = "diagnostics")), allow(dead_code))]
fn cover(windows: impl Iterator<Item = (u64, u64)>) -> u64 {
    let (mut covered, mut reached) = (0, 0);
    for (start, bytes) in windows {
        let end = start + bytes;
        if end > reached {
            covered += end - start.max(reached);
            reached = end;
        }
    }
    covered
}

/// Of `windows` (start, bytes; in order), the longest tail a tail ask at
/// `address` can take: the first that begins in the ask's cell at or below
/// the ask's page and ends where the cell ends.
fn longest_tail(windows: impl Iterator<Item = (u64, u64)>, address: u64, end: u64) -> Option<(u64, u64)> {
    let (cell, len) = window_of(address, end, WINDOW);
    let step = address & !(TAIL_STEP - 1);
    windows
        .filter(|&(start, bytes)| start >= cell && start <= step && start + bytes == cell + len)
        .min()
}

/// Whether `[address, address + len)` lies in one title buffer.
pub(crate) fn in_buffer(address: u64, len: u64) -> Option<(u64, u64)> {
    let end = address.checked_add(len)?;
    let map = buffers_read();
    let found = map.range(..=(address, usize::MAX)).rev().take(64).find(|(_, e)| e.end >= end);
    found.map(|(k, e)| (k.0, e.end - k.0))
}

/// Whether a title buffer of at most `most` bytes lies in `[address, address
/// + len)`, all of it or in part.
pub(crate) fn small_buffer_in(address: u64, len: u64, most: u64) -> bool {
    let map = buffers_read();
    map.range((address.saturating_sub(most), 0)..(address + len, 0))
        .any(|(key, entry)| entry.end > address && entry.end - key.0 <= most)
}

/// A copy of the memory `[start, start + len)` (an arena of
/// [`crate::memory`]'s, its directory, title memory around a small buffer)
/// for the programs that find memory by address, on the card: the structures
/// rays are traced through, read with every step of every ray.
///
/// What shaders write there by address is not brought back, so the copy is
/// the only place that has it. The CPU's side holds the bytes as they were
/// last taken, and only dwords that changed since go up.
pub(crate) fn by_address(start: u64, len: u64) -> Option<Arc<Shadow>> {
    by_address_in(start, len, false)
}

/// [`by_address`] whose card side is in the card's own memory or not made:
/// `None` where [`by_address`] would put that side in the PC's memory the
/// card shares. For the arenas of ray-tracing structures
/// (`crate::memory`): every step of every ray reads them, and over the bus
/// that is many times slower than a ray that finds no page (it reads zeros:
/// a miss) and can hold the card long enough for Windows to reset it.
pub(crate) fn by_address_on_card(start: u64, len: u64) -> Option<Arc<Shadow>> {
    by_address_in(start, len, true)
}

/// Bytes of [`by_address`]' card sides on the card's own memory.
static BY_ADDRESS_USED: AtomicU64 = AtomicU64::new(0);

/// At most so much of [`by_address`]' card sides on the card's own memory
/// (4 GiB unless `VICTORY_MEMORY_CARD_MB` says otherwise).
fn by_address_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        let mb = std::env::var("VICTORY_MEMORY_CARD_MB").ok().and_then(|v| v.trim().parse::<u64>().ok());
        mb.unwrap_or(4096) << 20
    })
}

/// Whether the card has room now for a card side of `len` bytes of
/// [`by_address_on_card`]: before memory is taken for its title side.
pub(crate) fn by_address_room(len: u64) -> bool {
    let Some(host) = host() else { return false };
    cards()
        && host.card_ready()
        && host.video_memory().is_none_or(|[budget, used, ..]| used + len < budget / 100 * 97)
        && BY_ADDRESS_USED.load(Ordering::Relaxed) + len <= by_address_most()
}

fn by_address_in(start: u64, len: u64, card_only: bool) -> Option<Arc<Shadow>> {
    let host = host()?;
    if !cards() || !host.card_ready() {
        return None;
    }
    // At most so much on the card's own memory (4 GiB unless
    // `VICTORY_MEMORY_CARD_MB` says otherwise), and while it has room; past
    // that the side shaders see is in the PC's memory (but `card_only`).
    const USED: &AtomicU64 = &BY_ADDRESS_USED;
    let most = by_address_most();
    let room = host.video_memory().is_none_or(|[budget, used, ..]| used + len < budget / 100 * 97);
    // (Nothing of the CPU's side is made for a card side that will not be.)
    if card_only && (!room || USED.load(Ordering::Relaxed) + len > most) {
        return None;
    }
    // The CPU's side: pageable memory of ours with `plain_sides` (the side
    // shaders see is another buffer either way), else a host buffer.
    let (staging, data, plain) = match plain_sides().then(|| plain_memory(len)).flatten() {
        Some(data) => (None, data, len as usize),
        None => {
            let (staging, data) = host.shared_buffer(len)?;
            #[cfg(feature = "diagnostics")]
            crate::book::tag(&staging, "copies found by address, the CPU's sides");
            crate::host::name(&staging, || format!("title memory {start:#x}+{len:#x} by address, the CPU's side"));
            (Some(staging), data, 0)
        }
    };
    let on_card = card_bytes_for(USED, len, most, room, by_address_gives_back(), || host.uav_buffer(len));
    let buffer = match on_card {
        Some(buffer) => {
            host.hint_residency(&[(&buffer, crate::host::Host::card_copy_residency())]);
            buffer
        }
        None => {
            let shared = if card_only { None } else { host.shared_buffer(len) };
            let Some((buffer, _)) = shared else {
                if plain != 0 {
                    plain_free(data, plain);
                }
                return None;
            };
            #[cfg(feature = "diagnostics")]
            crate::book::tag(&buffer, "copies found by address, their sides in the PC's memory");
            buffer
        }
    };
    crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x} by address"));
    // (Counted down with the windows' on the card when it goes.)
    WINDOW_CARD_BYTES.fetch_add(len, Ordering::Relaxed);
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    let mut shadow = Shadow::new(buffer, data, gpu, start, len);
    shadow.window = true;
    shadow.plain = plain;
    shadow.changes_only.store(true, Ordering::Relaxed);
    shadow.card = Some(Card::new(staging, len));
    let shadow = Arc::new(shadow);
    carded(&shadow);
    Some(shadow)
}

/// [`by_address`]'s card side: `make`'s buffer, if the card has `room` and
/// `len` more bytes keep `used` (bytes of such sides on the card) within
/// `most`. With `give_back` the bytes are counted only for a buffer made:
/// past `most`, or when `make` makes none (the card refused it), they go
/// back at once. Kept counted, as before (`VICTORY_BY_ADDRESS_GIVE_BACK=0`),
/// each refusal raised the count for good, and once it had passed `most`
/// every later side was made in the PC's memory the card shares (after an
/// upstream change), the memory that ran out on a small card.
fn card_bytes_for<T>(
    used: &AtomicU64,
    len: u64,
    most: u64,
    room: bool,
    give_back: bool,
    make: impl FnOnce() -> Option<T>,
) -> Option<T> {
    if !room {
        return None;
    }
    if used.fetch_add(len, Ordering::Relaxed) + len > most {
        if give_back {
            used.fetch_sub(len, Ordering::Relaxed);
        }
        return None;
    }
    let made = make();
    if made.is_none() && give_back {
        used.fetch_sub(len, Ordering::Relaxed);
    }
    made
}

/// Whether [`card_bytes_for`] gives back the bytes of a card side not made
/// (`VICTORY_BY_ADDRESS_GIVE_BACK`, on unless `0`, read once).
fn by_address_gives_back() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BY_ADDRESS_GIVE_BACK").is_none_or(|v| v != "0"))
}

/// Copies of title memory outside buffers, by (start, length).
static LOOSE: std::sync::RwLock<BTreeMap<(u64, u64), Arc<Shadow>>> = std::sync::RwLock::new(BTreeMap::new());

/// How often [`LOOSE`] changed: a window came in, was taken out, or was
/// looked at for taking out. It moves only with the table's write lock
/// held ([`loose_moved`]), so whoever holds the table's lock, shared or
/// not, reads the count that goes with what the table holds.
static LOOSE_CHANGED: AtomicU64 = AtomicU64::new(1);

/// [`LOOSE`] changes: what threads remember of it ([`LOOSE_FOUND`]) is of
/// before. Called with the table's write lock held: before a window is
/// judged idle or taken out (as [`BUFFERS_CHANGED`] moves before a copy
/// nobody holds is let go), and before the lock is let go after one was
/// put in.
///
/// The fence is this side's half of [`loose_found`]'s: that thread takes
/// hold of a window and then reads the count, this one moves the count and
/// then reads who holds the window (`Arc::strong_count`, a plain load). With
/// a fence between the two steps on each side, one of the two reads sees
/// the other side's write.
fn loose_moved() {
    LOOSE_CHANGED.fetch_add(1, Ordering::SeqCst);
    std::sync::atomic::fence(Ordering::SeqCst);
}

/// The two switches of [`loose`].
#[derive(Clone, Copy)]
struct LooseWays {
    /// Windows a thread was given are remembered by that thread and found
    /// without the table's lock (`VICTORY_LOOSE_FOUND=0`: asked of the
    /// table every time, as before).
    found: bool,
    /// A window's host buffers are made with the table's write lock held
    /// (`VICTORY_WINDOW_MAKE_LOCKED=1`, as before; unset: with the lock let
    /// go, [`Making`]).
    locked: bool,
}

fn loose_ways() -> LooseWays {
    static LOCKED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    LooseWays {
        found: crate::toggled!("VICTORY_LOOSE_FOUND"),
        locked: *LOCKED.get_or_init(|| std::env::var_os("VICTORY_WINDOW_MAKE_LOCKED").is_some_and(|v| v == "1")),
    }
}

/// An ask of [`loose`] (address, end, and whether it came without a length
/// and may take any window), the counts of changes of [`BUFFERS`] and of
/// [`LOOSE`] it was answered at, and the answer.
type LooseFound = (u64, u64, u8, u64, u64, std::sync::Weak<Shadow>);

thread_local! {
    /// The last answers of [`loose`], by a hash of the ask, as [`FOUND`]
    /// holds those out of [`BUFFERS`]: every draw asks for the same three
    /// to five ranges outside buffers again, from eight threads, each time
    /// through the shared locks of both tables. The read lock of [`LOOSE`]
    /// alone was a seventh of what the recording threads did in a frame,
    /// while windows were being made under its write lock.
    static LOOSE_FOUND: std::cell::RefCell<Vec<LooseFound>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// For tests: answers given out of [`LOOSE_FOUND`].
#[cfg(test)]
static LOOSE_FOUND_HITS: AtomicU64 = AtomicU64::new(0);

fn loose_found_at(address: u64, end: u64, kind: u8) -> usize {
    let h = (address ^ end.rotate_left(29) ^ u64::from(kind)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (h >> 54) as usize % FOUND_MOST
}

/// The kind of an ask, for [`LooseFound`].
fn loose_kind(unsized_ask: bool, any: bool) -> u8 {
    u8::from(unsized_ask) | u8::from(any) << 1
}

/// The window this thread remembers for an ask of `[address, end)` outside
/// buffers, if neither table changed since it was given; noted as asked
/// for, as [`loose_try`] notes it.
///
/// No buffer holds the range while [`BUFFERS_CHANGED`] stands (the ask found
/// none under that table's lock), and the table of windows gives the same
/// window while [`LOOSE_CHANGED`] stands. The window is held first and the
/// count read again after: the sweep that lets idle windows go moves the
/// count before it looks who holds one ([`let_go_where`]), so either this
/// thread sees the count moved and asks the table, or the sweep sees the
/// window held and leaves it.
fn loose_found(address: u64, end: u64, unsized_ask: bool, any: bool) -> Option<Arc<Shadow>> {
    let kind = loose_kind(unsized_ask, any);
    let (buffers, windows) = (BUFFERS_CHANGED.load(Ordering::SeqCst), LOOSE_CHANGED.load(Ordering::SeqCst));
    let shadow = LOOSE_FOUND.with(|f| {
        let f = f.borrow();
        let (a, e, k, b, w, shadow) = f.get(loose_found_at(address, end, kind))?;
        ((*a, *e, *k, *b, *w) == (address, end, kind, buffers, windows)).then(|| shadow.upgrade()).flatten()
    })?;
    std::sync::atomic::fence(Ordering::SeqCst);
    if LOOSE_CHANGED.load(Ordering::SeqCst) != windows {
        return None;
    }
    // A sparse window whose pool has no room for the ask's tiles: the table
    // gives a window as before (`loose_try`).
    if !unsized_ask && !shadow.sparse_fits(address, Some(end)) {
        return None;
    }
    #[cfg(test)]
    LOOSE_FOUND_HITS.fetch_add(1, Ordering::Relaxed);
    note_ask(&shadow, address, end, unsized_ask);
    // (A sparse window's tiles are asked for with every ask; nothing for
    // any other window.)
    shadow.sparse_ask(address, (!unsized_ask).then_some(end));
    Some(shadow)
}

/// Remembers the answer to an ask, given while `buffers` and `windows` were
/// the two tables' counts of changes.
fn loose_remember(address: u64, end: u64, kind: u8, buffers: u64, windows: u64, shadow: &Arc<Shadow>) {
    LOOSE_FOUND.with(|f| {
        let mut f = f.borrow_mut();
        if f.is_empty() {
            f.resize_with(FOUND_MOST, || (0, 0, 0, 0, 0, std::sync::Weak::new()));
        }
        f[loose_found_at(address, end, kind)] = (address, end, kind, buffers, windows, Arc::downgrade(shadow));
    });
}

/// A window whose host buffers are being made, with the table's lock let go
/// (unless [`LooseWays::locked`]): whoever asks for the same window waits
/// here, not on the table, and asks again when it is told.
///
/// Before, a window's buffers were made with the table's write lock held:
/// `Host::shared_buffer` and the card's buffer, each with a `MakeResident`
/// that waits for the system, while every ask for every other window stood
/// (thousands of windows are let go and made again in a long session).
#[derive(Default)]
struct Making {
    done: Mutex<bool>,
    told: std::sync::Condvar,
}

impl Making {
    fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = self.told.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// The windows being made, by (start, length). Locked inside [`LOOSE`]'s
/// lock: a window is put here with the table's write lock held, in the same
/// hold that found it in neither, and taken out in the hold that puts it
/// into the table. So an ask that holds the write lock finds every window
/// that is there or will be in one of the two.
static MAKING: Mutex<BTreeMap<(u64, u64), Arc<Making>>> = Mutex::new(BTreeMap::new());

fn making() -> std::sync::MutexGuard<'static, BTreeMap<(u64, u64), Arc<Making>>> {
    MAKING.lock().unwrap_or_else(|e| e.into_inner())
}

/// A window's place in [`MAKING`], held by the thread that makes it: when
/// it goes (the window is in the table, could not be made, or the making
/// panicked) the place is given up and those who wait are told.
struct BeingMade {
    key: (u64, u64),
    cell: Arc<Making>,
}

impl Drop for BeingMade {
    fn drop(&mut self) {
        making().remove(&self.key);
        *self.cell.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.cell.told.notify_all();
    }
}

/// The window of title memory outside buffers for an ask of `[address,
/// end)`, made if need be; remembered by this thread with
/// [`LooseWays::found`]. `buffers_at`: [`BUFFERS_CHANGED`] when the caller
/// found no buffer for the range, under that table's lock.
fn loose(address: u64, end: u64, unsized_ask: bool, any: bool, buffers_at: u64, ways: LooseWays) -> Option<Arc<Shadow>> {
    let mut at = 0;
    let shadow = loose_try(address, end, unsized_ask, any, false, ways.locked, &mut at)?;
    if ways.found && at != 0 {
        loose_remember(address, end, loose_kind(unsized_ask, any), buffers_at, at, &shadow);
    }
    Some(shadow)
}

/// What an ask of `[address, end)` leaves on the window it was given: when it
/// was used, and the lowest and highest address asked.
fn note_ask(shadow: &Shadow, address: u64, end: u64, unsized_ask: bool) {
    // (Read first: the lines are shared by all recording threads.)
    let now = crate::host::moment();
    if shadow.used.load(Ordering::Relaxed) != now {
        shadow.used.store(now, Ordering::Relaxed);
    }
    if shadow.asked[0].load(Ordering::Relaxed) > address {
        shadow.asked[0].fetch_min(address, Ordering::Relaxed);
    }
    if shadow.asked[1].load(Ordering::Relaxed) < end {
        shadow.asked[1].fetch_max(end, Ordering::Relaxed);
    }
    if unsized_ask {
        shadow.unsized_asks.fetch_add(1, Ordering::Relaxed);
    }
}

/// Of the windows of `map` from `named` on that begin at the 4 MiB cell
/// `cell`, the longest: what an ask without a length takes with
/// [`window_runs`].
fn longest_run<V>(map: &BTreeMap<(u64, u64), V>, named: (u64, u64), cell: u64) -> Option<(u64, u64)> {
    map.range(named..=(cell, u64::MAX)).next_back().map(|(key, _)| *key)
}

/// [`loose`]'s work; `retried`: the emergency trim was done once already
/// for this ask. `locked`: [`LooseWays::locked`]. `at` is given
/// [`LOOSE_CHANGED`] as it was under the table's lock when the answer was
/// found there, if the answer is the table's alone and may be remembered;
/// it is left as it was for an answer that also hangs on something else:
/// what memory the title has committed (a window that ends with a run), or
/// whether the card had room (a window given because no sparse one could
/// be made, or the nearest one because the grid's had no host buffer).
fn loose_try(
    address: u64,
    end: u64,
    unsized_ask: bool,
    any: bool,
    retried: bool,
    locked: bool,
    at: &mut u64,
) -> Option<Arc<Shadow>> {
    let (cell, _) = window_of(address, end, WINDOW);
    // Under the lock, with the handing out: see `let_go_idle`.
    let note = |shadow: &Shadow| note_ask(shadow, address, end, unsized_ask);
    let count = || LOOSE_CHANGED.load(Ordering::SeqCst);
    // Sparse windows: the cell's one copy, whatever asks (an ask that
    // reaches into the next cell, or a cell that cannot be made for want of
    // room, gets a window as before).
    if sparse::live() && end <= cell + WINDOW {
        let (there, mut seen) = {
            let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
            (map.get(&(cell, WINDOW)).cloned(), count())
        };
        let shadow = match there {
            Some(shadow) => Some(shadow),
            None if sparse::may_make() => {
                let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
                let shadow = match map.get(&(cell, WINDOW)) {
                    Some(shadow) => Some(shadow.clone()),
                    None => {
                        // Another ask is making the cell a window as before
                        // (it found no room for a sparse one): this ask
                        // takes that one, as it did when the other held the
                        // table for as long.
                        let waited = making().get(&(cell, WINDOW)).cloned();
                        if let Some(waited) = waited {
                            drop(map);
                            waited.wait();
                            return loose_try(address, end, unsized_ask, any, retried, locked, at);
                        }
                        let made = sparse::make(&mut map, cell);
                        if made.is_some() {
                            loose_moved();
                        }
                        made
                    }
                };
                seen = count();
                shadow
            }
            None => None,
        };
        // (Held from the table's lock on, so its tiles are not taken
        // meanwhile: `sparse::evict` passes over a cell that is held.)
        if let Some(shadow) = shadow {
            // With no room in the pool for a sized ask's tiles: a window as
            // before, of just the range (`sparse_fallback`).
            if !unsized_ask
                && !shadow.sparse_fits(address, Some(end))
                && let Some(window) = sparse_fallback(address, end, any)
            {
                note(&window);
                return Some(window);
            }
            if shadow.sparse.is_some() {
                *at = seen;
            }
            note(&shadow);
            shadow.sparse_ask(address, (!unsized_ask).then_some(end));
            return Some(shadow);
        }
    }
    // With `window_runs`: an ask without a length ends where the title's
    // committed memory does, and takes the longest such window of its cell.
    let run = unsized_ask && window_runs() && !tails();
    let named = match run {
        true => run_window(address, end),
        false => window_of(address, end, if unsized_ask { WINDOW } else { window() }),
    };
    // Whether the answer is the table's alone (see `at`).
    let steady = !run && !sparse::live();
    // The window is there already (nearly always): readers share the lock.
    // An ask that may take any window looks for one that holds it there
    // too, as below: with the finer grid the default on smaller PCs, every
    // draw's vertex and index ranges outside buffers ask so, and each took
    // the lock alone.
    if !(unsized_ask && tails()) {
        let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
        let there = if any && fine() && !unsized_ask {
            let keys = map.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
            holder(keys, address, end).and_then(|key| map.get(&key))
        } else if run {
            longest_run(&*map, named, cell).and_then(|key| map.get(&key))
        } else {
            map.get(&named)
        };
        if let Some(shadow) = there {
            if steady {
                *at = count();
            }
            note(shadow);
            return Some(shadow.clone());
        }
    }
    let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    // The windows being made count as there: an ask that would take one of
    // them once it is in the table waits for it, as it waited for the
    // table while the window was made under its lock, and makes none of
    // its own beside it.
    let mut being_made = making();
    let (start, len) = if unsized_ask && tails() {
        let there = map.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
        let coming = being_made.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
        longest_tail(there.chain(coming), address, end).unwrap_or_else(|| tail_of(address, end))
    } else if any && fine() && !unsized_ask {
        // The windows that begin in the ask's cell at or below the ask (one
        // that begins in a cell below and reaches this far is passed over:
        // the ask then makes its own).
        let there = map.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
        let coming = being_made.range((cell, 0)..=(address, u64::MAX)).map(|(key, _)| *key);
        holder(there.chain(coming), address, end).unwrap_or(named)
    } else if run {
        longest_run(&*map, named, cell).max(longest_run(&*being_made, named, cell)).unwrap_or(named)
    } else {
        named
    };
    if let Some(shadow) = map.get(&(start, len)) {
        if steady {
            *at = count();
        }
        note(shadow);
        return Some(shadow.clone());
    }
    if let Some(waited) = being_made.get(&(start, len)).cloned() {
        drop(being_made);
        drop(map);
        waited.wait();
        // It is in the table now, or could not be made and this ask tries.
        return loose_try(address, end, unsized_ask, any, retried, locked, at);
    }
    // In place, if asked for and the window's memory can be opened: the
    // window is the title's own memory, with nothing to copy. (Under the
    // lock in either way: `in_place_let_go` takes what is in place out of
    // the table under it, and must find what was opened before it came.)
    if let Some(placed) = crate::inplace::place_for(start, len, true) {
        let shadow = Arc::new(Shadow::placed(placed, start, len, true));
        note(&shadow);
        map.insert((start, len), shadow.clone());
        loose_moved();
        if steady {
            *at = count();
        }
        return Some(shadow);
    }
    let made = if locked {
        // As before: made with the table held, and every other ask stands.
        drop(being_made);
        let made = window_made(start, len);
        if let Some(shadow) = &made {
            note(shadow);
            map.insert((start, len), shadow.clone());
            loose_moved();
            if steady {
                *at = count();
            }
        }
        drop(map);
        made
    } else {
        // Made with the table free: the window's place is kept in `MAKING`
        // meanwhile, and the table is taken again only to put it in.
        let mine = BeingMade {
            key: (start, len),
            cell: Arc::default(),
        };
        being_made.insert(mine.key, mine.cell.clone());
        drop(being_made);
        drop(map);
        let made = window_made(start, len);
        let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        // (Another window under the same key can only have come from
        // `nearest_window`, which makes a window of just a range under the
        // lock when memory ran out: that one stays, as slots may show it.)
        let (shadow, spare) = match map.get(&(start, len)).cloned() {
            Some(there) => (Some(there), made),
            None => {
                if let Some(shadow) = &made {
                    map.insert((start, len), shadow.clone());
                    loose_moved();
                }
                (made, None)
            }
        };
        if let Some(shadow) = &shadow {
            note(shadow);
            if steady {
                *at = count();
            }
        }
        // Out of `MAKING` in the hold that put it into the table.
        drop(mine);
        drop(map);
        if let Some(spare) = spare {
            crate::host::retire(spare);
        }
        shadow
    };
    if let Some(shadow) = made {
        return Some(shadow);
    }
    // No host buffer for the window (`no shared buffer`). Memory ran out, and
    // the host trimmed what the allocation could (`Host::shared_buffer`), but
    // under this lock windows could not be let go: do that now, ask again
    // once; then a window that holds the range, or a copy of just the range,
    // for a sized ask. Before, the ask got nothing and the draws that bound
    // the range drew from missing data.
    if crate::host::shared_fallback() {
        if !retried && let_go_short().0 > 0 {
            return loose_try(address, end, unsized_ask, any, true, locked, at);
        }
        if !unsized_ask && let Some(shadow) = nearest_window(address, end) {
            note(&shadow);
            return Some(shadow);
        }
    }
    count_no_copy();
    None
}

#[cfg(test)]
type MakeHook = Arc<dyn Fn(u64, u64) -> Option<Arc<Shadow>> + Send + Sync>;

/// For tests: what makes the windows that begin in `[from, to)` instead of
/// [`window_made`]'s own work.
#[cfg(test)]
static MAKE_HOOKS: RwLock<Vec<(u64, u64, MakeHook)>> = RwLock::new(Vec::new());

/// The window that is made for `[start, start + len)`: one buffer in the
/// card's memory that the CPU fills through the bus, if asked for, else
/// [`window_buffers`]. Not yet in the table: the caller puts it there.
fn window_made(start: u64, len: u64) -> Option<Arc<Shadow>> {
    #[cfg(test)]
    {
        let hooks = MAKE_HOOKS.read().unwrap_or_else(|e| e.into_inner());
        let hook = hooks.iter().find(|(from, to, _)| (*from..*to).contains(&start)).map(|(_, _, hook)| hook.clone());
        drop(hooks);
        if let Some(hook) = hook {
            return hook(start, len);
        }
    }
    // One buffer in the card's memory, filled by the CPU through the bus.
    if let Some((buffer, data)) = window_mapped_for(len) {
        crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x} mapped on the card"));
        // SAFETY: a live buffer.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        let mut shadow = Shadow::new(buffer, data, gpu, start, len);
        shadow.window = true;
        shadow.mapped = true;
        return Some(Arc::new(shadow));
    }
    window_buffers(start, len)
}

/// The window that is made for `[start, start + len)` when the grid's own is
/// not there: its host buffer, its card side if it has one, in `map`.
fn make_window(map: &mut BTreeMap<(u64, u64), Arc<Shadow>>, start: u64, len: u64) -> Option<Arc<Shadow>> {
    let shadow = window_buffers(start, len)?;
    map.insert((start, len), shadow.clone());
    // (With the table held, as the caller holds it.)
    loose_moved();
    Some(shadow)
}

/// [`make_window`]'s window, not yet in the table: its host buffer, and its
/// card side if it has one. Called with the table's lock let go unless
/// [`LooseWays::locked`]: `Host::shared_buffer` may wait for memory, trim
/// what is idle and try again.
fn window_buffers(start: u64, len: u64) -> Option<Arc<Shadow>> {
    // With plain CPU sides, as a title buffer's copy (`lookup`): the card's
    // side first, and with it a CPU side of pageable memory.
    let plain = plain_sides();
    if plain && let Some((on_card, data)) = plain_two(len, || window_card_for(len), true) {
        crate::host::name(&on_card, || format!("title memory {start:#x}+{len:#x} on the card"));
        #[cfg(feature = "diagnostics")]
        crate::book::tag(&on_card, "windows on the card, their sides in the PC's memory");
        // SAFETY: a live buffer.
        let gpu = unsafe { on_card.GetGPUVirtualAddress() };
        let mut shadow = Shadow::new(on_card, data, gpu, start, len);
        shadow.window = true;
        shadow.plain = len as usize;
        shadow.card = Some(Card::new(None, len));
        let shadow = Arc::new(shadow);
        carded(&shadow);
        return Some(shadow);
    }
    let (buffer, data) = {
        let _as = crate::host::SharedAs::new(crate::host::NewMemory::SharedWindow);
        host()?.shared_buffer(len)?
    };
    crate::host::name(&buffer, || format!("title memory {start:#x}+{len:#x}"));
    #[cfg(feature = "diagnostics")]
    crate::book::tag(&buffer, "windows of title memory");
    // With room for windows on the card (`window_card_most`): shaders get a
    // buffer there, and the one just made is the CPU's side.
    let (buffer, card) = match if plain { None } else { window_card_for(len) } {
        Some(on_card) => {
            crate::host::name(&on_card, || format!("title memory {start:#x}+{len:#x} on the card"));
            #[cfg(feature = "diagnostics")]
            {
                crate::book::tag(&buffer, "windows on the card, the CPU's sides");
                crate::book::tag(&on_card, "windows on the card, their sides in the PC's memory");
            }
            (on_card, Some(Card::new(Some(buffer), len)))
        }
        None => (buffer, None),
    };
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    tracing::debug!(
        start = format_args!("{start:#x}"),
        len,
        "loose memory copied to the host"
    );
    let mut shadow = Shadow::new(buffer, data, gpu, start, len);
    shadow.window = true;
    shadow.card = card;
    let shadow = Arc::new(shadow);
    if shadow.card.is_some() {
        carded(&shadow);
    }
    Some(shadow)
}

/// The least a copy made for want of the grid's window is cut to (the piece
/// the watch and the copies are cut in).
const EXACT_PIECE: u64 = 64 << 10;

/// The window (start, bytes) of just the range `[address, end)`: from the
/// 64 KiB line below it to the 64 KiB line above it.
fn exact_cut(address: u64, end: u64) -> (u64, u64) {
    let start = address & !(EXACT_PIECE - 1);
    (start, (end - start).next_multiple_of(EXACT_PIECE))
}

/// Whether an ask that may take any window ([`find_any`]: a draw's vertex and
/// index ranges, indirect arguments) takes a window of the PC's memory there
/// already that holds its range when its sparse cell has no room
/// ([`sparse_fallback`]), and makes one of just its range only if none does
/// (`VICTORY_FALLBACK_SHARE`, on unless `0`: one of just its range, the one
/// of the same range or a new one, as before).
///
/// Each such window was named by its own range, cut to 64 KiB: every
/// distinct range a draw bound in a cell without room was a window of its
/// own, copied whole, over the same title memory as its neighbours. In an
/// open area of one run, with the card past its budget so that no cell
/// found room, the windows went from 1,247 to 8,430 and held 2.4 to 3 GB of
/// the PC's memory, a third of a megabyte each.
fn fallback_share() -> bool {
    crate::toggled!("VICTORY_FALLBACK_SHARE")
}

/// Of the windows `map` holds in the cell `cell` up to `address`, one that is
/// not sparse and holds `[address, end)` ([`holder`]: the largest, the lowest
/// of those).
fn fallback_holder(map: &BTreeMap<(u64, u64), Arc<Shadow>>, cell: u64, address: u64, end: u64) -> Option<Arc<Shadow>> {
    let entries = map.range((cell, 0)..=(address, u64::MAX)).map(|(key, s)| (*key, s.sparse.is_some()));
    shared_key(entries, address, end).and_then(|key| map.get(&key)).cloned()
}

/// Of `entries` (a window's key and whether it is sparse), the key of the
/// window [`fallback_holder`] takes: not sparse, holding `[address, end)`.
fn shared_key(entries: impl Iterator<Item = ((u64, u64), bool)>, address: u64, end: u64) -> Option<(u64, u64)> {
    holder(entries.filter(|&(_, sparse)| !sparse).map(|(key, _)| key), address, end)
}

/// For a sized ask in a sparse cell whose pool has no room for the ask's
/// tiles (`sparse::fallback`): the window as before of just the range, from
/// the 64 KiB line below it to the 64 KiB line above it ([`exact_cut`]), the
/// one there or a new one; for an ask that may take `any` window, one there
/// that holds the range first ([`fallback_share`]). `None` (the ask takes the
/// cell after all) where that is the whole cell, whose key is the cell's, or
/// a sparse window holds the key, or there is no host buffer for it.
fn sparse_fallback(address: u64, end: u64, any: bool) -> Option<Arc<Shadow>> {
    let (start, len) = exact_cut(address, end);
    if len >= WINDOW {
        return None;
    }
    let share = any && fallback_share();
    let (cell, _) = window_of(address, end, WINDOW);
    let there = |map: &BTreeMap<(u64, u64), Arc<Shadow>>| {
        let shared = if share { fallback_holder(map, cell, address, end) } else { None };
        shared.or_else(|| map.get(&(start, len)).filter(|s| s.sparse.is_none()).cloned())
    };
    if let Some(shadow) = there(&LOOSE.read().unwrap_or_else(|e| e.into_inner())) {
        return Some(shadow);
    }
    let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    // (Made meanwhile by another ask; or a sparse window holds the key.)
    if let Some(shadow) = there(&map) {
        return Some(shadow);
    }
    if map.contains_key(&(start, len)) {
        return None;
    }
    let made = make_window(&mut map, start, len)?;
    drop(map);
    sparse::fell_back();
    Some(made)
}

/// For a sized ask whose window could not be made: one of the windows there
/// that holds the range ([`holder`]), else a window of just the range, from
/// the 64 KiB line below it to the 64 KiB line above it. `None` if even that
/// has no host buffer.
fn nearest_window(address: u64, end: u64) -> Option<Arc<Shadow>> {
    let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
    let there = map.range((address.saturating_sub(WINDOW), 0)..=(address, u64::MAX)).map(|(key, _)| *key);
    if let Some(key) = holder(there, address, end)
        && let Some(shadow) = map.get(&key)
    {
        return Some(shadow.clone());
    }
    let (start, len) = exact_cut(address, end);
    if let Some(shadow) = map.get(&(start, len)) {
        return Some(shadow.clone());
    }
    let made = make_window(&mut map, start, len)?;
    drop(map);
    tracing::debug!(start = format_args!("{start:#x}"), len, "a window of just the range was made: the grid's has no host buffer");
    Some(made)
}

/// Asks that got no host copy since [`NO_COPY_LOGGED`]'s moment, and when
/// they were last told ([`crate::host::now_ms`]).
static NO_COPY: AtomicU64 = AtomicU64::new(0);
static NO_COPY_LOGGED: AtomicU64 = AtomicU64::new(0);

/// A range of title memory (a window or a title buffer's copy) was asked for
/// and there is no host buffer for it, even after the emergency trim: the
/// draws that use it read missing data. Said once a second, with the count.
fn count_no_copy() {
    NO_COPY.fetch_add(1, Ordering::Relaxed);
    no_copy_tell(crate::host::now_ms());
}

/// Tells the asks counted by [`count_no_copy`] since the last time, once a
/// second.
pub(crate) fn no_copy_tell(now: u64) {
    let last = NO_COPY_LOGGED.load(Ordering::Relaxed);
    if now < last.saturating_add(1000)
        || NO_COPY_LOGGED.compare_exchange(last, now.max(1), Ordering::Relaxed, Ordering::Relaxed).is_err()
    {
        return;
    }
    let n = NO_COPY.swap(0, Ordering::Relaxed);
    if n > 0 {
        crate::runreport::sync(&[(victory_pipeline::report::Figure::SyncNoHostCopy, n)]);
        tracing::warn!("ranges with no host copy this frame: {n}");
    }
}


/// Copies of single buffer views' own bytes ([`exact`]), by (start,
/// bytes), each with the asking that last took it; the askings so far; and
/// the bytes the copies hold ([`view_bytes_tally`]).
#[allow(clippy::type_complexity)]
static EXACT: Mutex<(u64, BTreeMap<(u64, u64), (Arc<Shadow>, u64)>, u64)> = Mutex::new((0, BTreeMap::new(), 0));

/// Since the last frame line: askings for such copies, copies made, and
/// copies not made for [`view_bytes_most`].
static EXACT_STATS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The most bytes copies of views' own bytes ([`exact`]) hold at once:
/// `VICTORY_VIEW_BYTES_MB`, 256 unless set (0: no limit, as before). They are
/// buffers of the memory the card shares with the PC, which can run out, the
/// copies a list or a slot holds are never let go, and structured views off 16
/// bytes get them too on a card without raw twins
/// (upstream b68e65e, `descriptor/host.rs` `structured_own_bytes`). A view
/// past the limit is refused and reads zeros, as such views did before.
fn view_bytes_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| view_bytes_of(std::env::var("VICTORY_VIEW_BYTES_MB").ok().as_deref()))
}

/// [`view_bytes_most`] for `VICTORY_VIEW_BYTES_MB` as set.
fn view_bytes_of(set: Option<&str>) -> u64 {
    match set.and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(0) => u64::MAX,
        Some(mb) => mb.saturating_mul(1 << 20),
        None => 256 << 20,
    }
}

/// Whether a copy of `len` bytes fits beside copies holding `held` under
/// the limit `most` ([`view_bytes_most`]).
fn view_bytes_fit(held: u64, len: u64, most: u64) -> bool {
    held.saturating_add(len) <= most
}

/// New copies asked for ([`exact`]) since its sweep last looked for copies to
/// let go of. Changed under [`EXACT`]'s lock.
static EXACT_SINCE_SWEEP: AtomicU64 = AtomicU64::new(0);

/// How many new copies of views' own bytes ([`exact`]) are asked for between
/// two looks for those to let go of, while many are kept
/// (`VICTORY_VIEW_BYTES_SWEEP`, 64 unless set; `1`: at every one, as before).
/// The look walks every copy kept and asks the count of references of each
/// one's buffer: thousands of copies were kept and hundreds made a frame, so
/// it was millions of such calls a frame, under the lock every thread that
/// makes a view waits for. A copy that may go goes at most that many new
/// copies later, so over a frame the same go.
fn view_bytes_sweep() -> u64 {
    static EVERY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *EVERY.get_or_init(|| sweep_every_of(std::env::var("VICTORY_VIEW_BYTES_SWEEP").ok().as_deref()))
}

/// [`view_bytes_sweep`] for `VICTORY_VIEW_BYTES_SWEEP` as set.
fn sweep_every_of(set: Option<&str>) -> u64 {
    set.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(64).max(1)
}

/// Whether [`exact`] looks for copies to let go of: `kept` are kept, `many`
/// are many, and this is the `since`th new copy since the last look, of
/// `every` between looks.
fn sweep_due(kept: usize, many: usize, since: u64, every: u64) -> bool {
    kept >= many && since >= every
}

/// The bytes the copies in `map` ([`EXACT`]) hold.
fn exact_bytes(map: &BTreeMap<(u64, u64), (Arc<Shadow>, u64)>) -> u64 {
    map.values().map(|(shadow, _)| shadow.len).sum()
}

/// Whether the bytes the copies of views' own bytes hold are kept as a sum
/// beside them, changed as copies come and go (`VICTORY_VIEW_BYTES_TALLY`, on
/// unless `0`; `0`: summed over all the copies at each new one, as before).
///
/// Ring positions move every frame, so hundreds of new copies a frame were
/// asked for among thousands kept, and each new one summed all those kept,
/// under the lock every thread that makes a buffer view takes: in profiles of
/// runs on a PC short of memory some 9 ms a frame of the translating threads'
/// time inside the lock and 30 ms or more of their waiting for it. The sum is
/// the same either way.
fn view_bytes_tally() -> bool {
    crate::toggled!("VICTORY_VIEW_BYTES_TALLY")
}

/// The bytes the copies of `map` hold: `held`, the sum kept beside them, with
/// [`view_bytes_tally`]; else summed now.
fn exact_held(map: &BTreeMap<(u64, u64), (Arc<Shadow>, u64)>, held: u64) -> u64 {
    if view_bytes_tally() { held } else { exact_bytes(map) }
}

#[cfg(test)]
mod view_bytes_tests {
    use super::{view_bytes_fit, view_bytes_of};

    /// Copies of views' own bytes hold 256 MB at most unless set, none
    /// with 0, and a copy that would pass the limit is not made.
    #[test]
    fn the_sweep_looks_once_in_so_many_new_copies() {
        use super::{sweep_due, sweep_every_of};
        assert_eq!(sweep_every_of(None), 64);
        assert_eq!(sweep_every_of(Some(" 1 ")), 1, "every new copy, as before");
        assert_eq!(sweep_every_of(Some("0")), 1);
        assert_eq!(sweep_every_of(Some("many")), 64);
        assert!(!sweep_due(255, 256, 1000, 64), "few kept: no look");
        assert!(!sweep_due(5000, 256, 63, 64));
        assert!(sweep_due(5000, 256, 64, 64));
        assert!(sweep_due(256, 256, 1, 1), "as before: at every new copy");
    }

    #[test]
    fn copies_of_views_own_bytes_are_bounded() {
        assert_eq!(view_bytes_of(None), 256 << 20);
        assert_eq!(view_bytes_of(Some("64")), 64 << 20);
        assert_eq!(view_bytes_of(Some(" 0 ")), u64::MAX, "no limit, as before");
        assert_eq!(view_bytes_of(Some("lots")), 256 << 20);
        let most = view_bytes_of(None);
        assert!(view_bytes_fit(0, 64 << 20, most));
        assert!(view_bytes_fit(192 << 20, 64 << 20, most), "up to the limit");
        assert!(!view_bytes_fit(200 << 20, 64 << 20, most));
        assert!(view_bytes_fit(u64::MAX - 64, 64, u64::MAX), "no limit: whatever is held");
    }
}

/// A copy of the title memory `[address, address + len)` that starts at
/// `address` itself: for a buffer view whose bytes do not start on an
/// element of the copy its buffer has (`descriptor/host.rs` `view_home`).
/// A host view counts its first element from its buffer's start; a console
/// view starts at any address, and the title places views at ring
/// positions inside its big GPU heap. Such a view was refused and its slot
/// read zeros ("buffer view not on an element of its host copy", in every
/// run; upstream VIctory 86a5ed6 found its meshlet culling constants and
/// colour-bake parameter blocks among them and gives each a copy of its
/// own bytes, as here).
///
/// The copy is brought up to date and written back like any other (a list
/// refreshes the copy its view's slot shows, `buffer_copy`). Kept by
/// (start, bytes) for as long as a list or a slot holds it; of the others,
/// those not asked for lately go once there are many (ring positions
/// change every frame).
pub(crate) fn exact(address: u64, len: u64) -> Option<Arc<Shadow>> {
    /// Copies kept before the idle ones are looked for, and the askings an
    /// idle one stays for.
    const MANY: usize = 256;
    const LATELY: u64 = 512;
    /// The largest, and no view the title made on purpose: off its dwords.
    const MOST: u64 = 64 << 20;
    if len == 0 || len > MOST || !address.is_multiple_of(4) {
        return None;
    }
    EXACT_STATS[0].fetch_add(1, Ordering::Relaxed);
    let mut guard = EXACT.lock().unwrap_or_else(|e| e.into_inner());
    let (tick, map, held) = &mut *guard;
    #[cfg(test)]
    assert_eq!(*held, exact_bytes(map), "the sum kept beside the copies is their bytes");
    *tick += 1;
    let now = *tick;
    if let Some((shadow, used)) = map.get_mut(&(address, len)) {
        *used = now;
        shadow.used.store(crate::host::moment(), Ordering::Relaxed);
        return Some(shadow.clone());
    }
    let most = view_bytes_most();
    let reuse = view_bytes_reuse();
    let clock = crate::host::now_ms();
    // The copies not held and not asked for lately are looked for once in
    // [`view_bytes_sweep`] new copies while there are many, and whenever the
    // limit would be passed.
    let since = EXACT_SINCE_SWEEP.fetch_add(1, Ordering::Relaxed) + 1;
    let fits = view_bytes_fit(exact_held(map, *held), len, most);
    if sweep_due(map.len(), MANY, since, view_bytes_sweep()) || !fits {
        EXACT_SINCE_SWEEP.store(0, Ordering::Relaxed);
        // Held by the map alone (no list), its buffer by the copy alone (no
        // slot shows it), and not asked for lately. (A copy cut from a block
        // is held by the slots that show it itself, `descriptor::host::Held`:
        // its block is held by every copy in it. It goes back to its block
        // when the map lets go of it, [`viewblocks`].)
        let mut gone = Vec::new();
        map.retain(|_, (shadow, used)| {
            let shown = !shadow.pooled() && crate::host::references(&shadow.buffer) > 1;
            let keep = Arc::strong_count(shadow) > 1 || shown || *used + LATELY > now;
            if !keep && reuse && !shadow.pooled() {
                gone.push(shadow.clone());
            }
            if !keep {
                *held = held.saturating_sub(shadow.len);
            }
            keep
        });
        if reuse {
            // As `crate::host::retire` would number it: its buffer goes to
            // another copy only once every submission begun or queued now
            // has finished, and the lag after that.
            let mark = spare_mark();
            let mut spare = EXACT_SPARE.lock().unwrap_or_else(|e| e.into_inner());
            for shadow in gone {
                // Ours alone now (the map's reference went above).
                let Ok(shadow) = Arc::try_unwrap(shadow) else { continue };
                let (size, buffer, data, gpu) = (shadow.width(), shadow.buffer.clone(), shadow.data, shadow.gpu);
                drop(shadow);
                spare.put(SpareBuffer { size, buffer, data, gpu, mark, ready: None }, crate::host::retire_resource);
            }
        }
        if !view_bytes_fit(exact_held(map, *held), len, most) {
            EXACT_STATS[2].fetch_add(1, Ordering::Relaxed);
            return None;
        }
    }
    if view_bytes_pool()
        && let Some(shadow) = cut_copy(address, len, clock)
    {
        let shadow = Arc::new(shadow);
        exact_insert(map, held, (address, len), shadow.clone(), now);
        EXACT_STATS[1].fetch_add(1, Ordering::Relaxed);
        OWN_MADE.fetch_add(1, Ordering::Relaxed);
        IN_BLOCKS.fetch_add(1, Ordering::Relaxed);
        return Some(shadow);
    }
    let size = exact_size(len, reuse);
    let again = if reuse {
        EXACT_SPARE.lock().unwrap_or_else(|e| e.into_inner()).take(size, clock, spare_landed, crate::host::retire_resource)
    } else {
        None
    };
    let (buffer, data, gpu) = match again {
        Some(spare) => {
            EXACT_REUSED.fetch_add(1, Ordering::Relaxed);
            (spare.buffer, spare.data, spare.gpu)
        }
        None => {
            let _as = crate::host::SharedAs::new(crate::host::NewMemory::ViewBytes);
            let (buffer, data) = host()?.shared_buffer(size)?;
            OWN_BUFFERS.fetch_add(1, Ordering::Relaxed);
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            (buffer, data, gpu)
        }
    };
    crate::host::name(&buffer, || format!("title view {address:#x}+{len:#x}"));
    #[cfg(feature = "diagnostics")]
    crate::book::tag(&buffer, "copies of views' own bytes");
    let shadow = Arc::new(Shadow::new(buffer, data, gpu, address, len));
    exact_insert(map, held, (address, len), shadow.clone(), now);
    EXACT_STATS[1].fetch_add(1, Ordering::Relaxed);
    OWN_MADE.fetch_add(1, Ordering::Relaxed);
    Some(shadow)
}

/// Puts `shadow` in `map` ([`EXACT`]) at `key`, with its bytes in `held`.
#[allow(clippy::type_complexity)]
fn exact_insert(map: &mut BTreeMap<(u64, u64), (Arc<Shadow>, u64)>, held: &mut u64, key: (u64, u64), shadow: Arc<Shadow>, now: u64) {
    *held = held.saturating_add(shadow.len);
    if let Some((old, _)) = map.insert(key, (shadow, now)) {
        *held = held.saturating_sub(old.len);
    }
}

/// Copies of single views' bytes made since the start.
pub(crate) static OWN_MADE: AtomicU64 = AtomicU64::new(0);

/// Of [`OWN_MADE`], those made on the buffer of one let go of before
/// ([`view_bytes_reuse`]), since the start.
pub(crate) static EXACT_REUSED: AtomicU64 = AtomicU64::new(0);

/// Of [`OWN_MADE`], those cut from a block ([`view_bytes_pool`]), and the
/// buffers of their own made for the others (not those of [`EXACT_REUSED`]),
/// since the start.
static IN_BLOCKS: AtomicU64 = AtomicU64::new(0);
static OWN_BUFFERS: AtomicU64 = AtomicU64::new(0);

/// The blocks there are now ([`VIEW_BLOCKS`]), and the bytes of the copies
/// cut from them that are alive.
static BLOCKS_NOW: AtomicU64 = AtomicU64::new(0);
static BLOCKS_HELD: AtomicU64 = AtomicU64::new(0);

/// Whether copies of views' own bytes ([`exact`]) of up to 64 KiB are cut
/// from blocks of 1 MiB ([`viewblocks`]) instead of each being a buffer of
/// its own (`VICTORY_VIEW_BYTES_POOL`, on unless `0`: a buffer each, made, or
/// taken from those let go of with [`view_bytes_reuse`], as before).
///
/// Ring positions move every frame, so such copies come and go, hundreds a
/// frame; a buffer each was made resident and waited for until the card had
/// it mapped, which on a PC short of memory came to a second and more of
/// every few seconds of a run, and each took 64 KiB for a few hundred bytes.
/// Few of them came from buffers let go of: a buffer waits for the
/// submissions that may still read it, and more were let go of in that time
/// than are kept ([`SpareBuffers::MOST`]), the oldest, nearest their turn,
/// first. A copy cut from a block is made as one on a buffer of its own is
/// (the title's bytes whole before anything reads it) and its views take it
/// the same way: its range begins on a multiple of every element and of 16,
/// as its buffer did.
fn view_bytes_pool() -> bool {
    let on = crate::toggled!("VICTORY_VIEW_BYTES_POOL");
    #[cfg(test)]
    if let Some(on) = TEST_POOL.get() {
        return on;
    }
    on
}

#[cfg(test)]
thread_local! {
    /// Tests: [`view_bytes_pool`] on this thread, in the place of the
    /// switch.
    static TEST_POOL: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// A block's memory: the buffer, its mapping and card address.
#[derive(Clone)]
struct BlockMemory {
    buffer: ID3D12Resource,
    data: *mut u8,
    gpu: u64,
}

// SAFETY: the mapping is of the buffer; each range of it is written by the
// copy it is cut for alone.
unsafe impl Send for BlockMemory {}

/// The blocks copies of views' own bytes are cut from.
static VIEW_BLOCKS: Mutex<viewblocks::Blocks<BlockMemory>> = Mutex::new(viewblocks::Blocks::new());

fn view_blocks() -> std::sync::MutexGuard<'static, viewblocks::Blocks<BlockMemory>> {
    VIEW_BLOCKS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A copy of `[address, address + len)` cut from a block, a block made if
/// none has room; `None` if the copy is too long for one, or no block could
/// be made (then it is a buffer of its own, as before). The bytes of its
/// range past `len` are zeros. Called with [`EXACT`] held; no lock of the
/// blocks is held while a block is made.
fn cut_copy(address: u64, len: u64, now: u64) -> Option<Shadow> {
    viewblocks::Blocks::<BlockMemory>::size_of(len)?;
    let taken = view_blocks().take(len, now, spare_landed);
    let (cut, memory) = match taken {
        Some(taken) => taken,
        None => {
            let host = host()?;
            let made = {
                let _as = crate::host::SharedAs::new(crate::host::NewMemory::ViewBlock);
                host.shared_buffer(viewblocks::BLOCK)
            };
            let (buffer, data) = made?;
            crate::host::name(&buffer, || "copies of views' own bytes (a block)".into());
            #[cfg(feature = "diagnostics")]
            crate::book::tag(&buffer, "copies of views' own bytes, in blocks");
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            let mut blocks = view_blocks();
            blocks.add(BlockMemory { buffer, data, gpu }, now);
            BLOCKS_NOW.store(blocks.count() as u64, Ordering::Relaxed);
            blocks.take(len, now, spare_landed)?
        }
    };
    blocks_let_go(now);
    // SAFETY: the range lies in the block's mapping (below its guard) and is
    // this copy's alone; what it holds past the copy's bytes is zeros, as a
    // new buffer's.
    let data = unsafe {
        let data = memory.data.add(cut.start as usize);
        std::ptr::write_bytes(data.add(len as usize), 0, (cut.len - len) as usize);
        data
    };
    BLOCKS_HELD.fetch_add(len, Ordering::Relaxed);
    let mut shadow = Shadow::new(memory.buffer, data, memory.gpu + cut.start, address, len);
    shadow.base = cut.start;
    shadow.cut = Some(cut);
    Some(shadow)
}

/// A copy of `len` bytes cut from a block went: its range waits for what may
/// still read it ([`viewblocks::Blocks::give`]).
fn blocks_give(cut: viewblocks::Cut, len: u64) {
    BLOCKS_HELD.fetch_sub(len, Ordering::Relaxed);
    let mark = spare_mark();
    view_blocks().give(cut, mark);
}

/// Lets go of the blocks empty for long enough ([`viewblocks::Blocks::let_go`])
/// with no lock of the blocks held: each is retired (dropped once nothing
/// running names it).
pub(crate) fn blocks_let_go(now: u64) {
    let gone = {
        let mut blocks = view_blocks();
        blocks.settle(now, spare_landed);
        let gone = blocks.let_go(now);
        BLOCKS_NOW.store(blocks.count() as u64, Ordering::Relaxed);
        gone
    };
    for memory in gone {
        crate::host::retire_resource(memory.buffer);
    }
}

/// Copies of views' own bytes since the start: cut from blocks, and buffers
/// of their own made for the others; and the blocks there are now and their
/// bytes ([`view_bytes_pool`]).
pub(crate) fn view_blocks_counts() -> [u64; 4] {
    let blocks = BLOCKS_NOW.load(Ordering::Relaxed);
    [
        IN_BLOCKS.load(Ordering::Relaxed),
        OWN_BUFFERS.load(Ordering::Relaxed),
        blocks,
        blocks * viewblocks::BLOCK,
    ]
}

/// The bytes of the blocks not held by live copies cut from them: for the
/// memory map, beside the copies' own bytes.
fn blocks_slack() -> u64 {
    (BLOCKS_NOW.load(Ordering::Relaxed) * viewblocks::BLOCK).saturating_sub(BLOCKS_HELD.load(Ordering::Relaxed))
}

/// Whether the buffer of a copy of a view's own bytes ([`exact`]) that is let
/// go of is kept for the next such copy (`VICTORY_VIEW_BYTES_REUSE`, on unless
/// `0`: every copy is a buffer of its own, made and given back, as before).
///
/// Ring positions move every frame, so such copies come and go: tens to
/// hundreds were made a frame, each a buffer of the PC's memory the card shares,
/// which is made resident and then waited for until the card has it mapped
/// (`crate::host::resident`, `crate::host::mapped`). Those two waits grew in
/// step with these copies, to over a millisecond for each one on a PC short
/// of memory: a hundred milliseconds and more of a frame. A buffer kept here
/// is resident and mapped already. The copy on it is a new one, which takes
/// the title's bytes whole before anything reads it, as on a new buffer.
fn view_bytes_reuse() -> bool {
    crate::toggled!("VICTORY_VIEW_BYTES_REUSE")
}

/// The bytes of the buffer a copy of a view's `len` bytes is made on: with
/// [`view_bytes_reuse`] whole 64 KiB, which is what a committed buffer takes
/// of memory whatever its size (each copy of a few hundred bytes took 64 KiB
/// before as well), so that a buffer let go of fits the next copy of that
/// many; else `len` in whole 256 bytes, as before.
fn exact_size(len: u64, reuse: bool) -> u64 {
    if reuse { len.max(1).next_multiple_of(64 << 10) } else { len.next_multiple_of(256) }
}

/// The bytes of the buffer a new copy of a view's `len` bytes has: a
/// block's if it is cut from one ([`view_bytes_pool`]), else [`exact_size`]
/// as the switch is now; for tests elsewhere.
#[cfg(test)]
pub(crate) fn exact_width(len: u64) -> u64 {
    if view_bytes_pool() && viewblocks::Blocks::<BlockMemory>::size_of(len).is_some() {
        return viewblocks::BLOCK;
    }
    exact_size(len, view_bytes_reuse())
}

#[cfg(test)]
thread_local! {
    /// Tests: the submissions begun and finished as [`spare_mark`] and
    /// [`spare_landed`] take them on this thread, in the place of the
    /// host's.
    static TEST_SUBMISSIONS: std::cell::Cell<Option<(u64, u64)>> = const { std::cell::Cell::new(None) };
}

/// The number a spare buffer let go of now waits for ([`SpareBuffer`]'s
/// `mark`): `crate::host::retire_mark`.
fn spare_mark() -> u64 {
    #[cfg(test)]
    if let Some((started, _)) = TEST_SUBMISSIONS.get() {
        return started;
    }
    crate::host::retire_mark()
}

/// Whether what was let go at `mark` can be named by no submission that
/// still runs: `crate::host::landed`, the rule by which `crate::host::retire`
/// drops what was let go.
fn spare_landed(mark: u64) -> bool {
    #[cfg(test)]
    if let Some((_, finished)) = TEST_SUBMISSIONS.get() {
        return crate::host::landed_by(mark, finished);
    }
    crate::host::landed(mark)
}

/// A buffer of a copy of a view's own bytes that was let go of
/// ([`view_bytes_reuse`]): its bytes, the buffer, its mapping and card
/// address; the submission number it waits for (`crate::host::retire_mark`
/// when it was let go); and when it was first found past that
/// (`crate::host::now_ms`; `None`: not yet).
struct SpareBuffer<B = ID3D12Resource> {
    size: u64,
    buffer: B,
    data: *mut u8,
    gpu: u64,
    mark: u64,
    ready: Option<u64>,
}

// SAFETY: the mapping is of the buffer, which nothing else holds while it is
// here; the next copy made on it is its one user.
unsafe impl<B: Send> Send for SpareBuffer<B> {}

/// Spare buffers ([`SpareBuffer`]), the oldest first, at most
/// [`SpareBuffers::MOST`] bytes; one past its submissions goes after
/// [`SpareBuffers::KEPT_MS`]. They are the PC's memory the card shares, which
/// runs out first; what goes is handed to the caller's `let_go`
/// (`crate::host::retire_resource`: dropped once nothing running names it).
///
/// A copy's buffer comes here only when nothing of ours holds the copy or
/// its buffer (`exact`): no list, recorded or in the air (a list keeps the
/// copies it refreshes until it is reset, `HostList::defer_refresh`), no
/// slot, and no slot's old resource (`HostHeap::keep` retires it). That is
/// the rule by which the copy was destroyed at once before. On top of it a
/// buffer is handed out only once every submission begun or queued when it
/// came here has finished, and the lag `crate::host::retire` keeps after
/// that: what would have destroyed it is what makes it another copy's.
struct SpareBuffers<B = ID3D12Resource>(Vec<SpareBuffer<B>>);

impl<B> SpareBuffers<B> {
    const MOST: u64 = 16 << 20;
    const KEPT_MS: u64 = 2000;

    /// Keeps `spare`, letting the oldest go past [`Self::MOST`] bytes.
    fn put(&mut self, spare: SpareBuffer<B>, mut let_go: impl FnMut(B)) {
        self.0.push(spare);
        let mut bytes: u64 = self.0.iter().map(|s| s.size).sum();
        while bytes > Self::MOST && !self.0.is_empty() {
            let gone = self.0.remove(0);
            bytes -= gone.size;
            let_go(gone.buffer);
        }
    }

    /// A spare buffer of exactly `size` bytes past its submissions
    /// (`landed`), if one is kept; those past them for longer than
    /// [`Self::KEPT_MS`] at `now` are let go first.
    fn take(
        &mut self,
        size: u64,
        now: u64,
        landed: impl Fn(u64) -> bool,
        mut let_go: impl FnMut(B),
    ) -> Option<SpareBuffer<B>> {
        let mut i = 0;
        while i < self.0.len() {
            let s = &mut self.0[i];
            if s.ready.is_none() && landed(s.mark) {
                s.ready = Some(now);
            }
            if s.ready.is_some_and(|at| at + Self::KEPT_MS <= now) {
                let_go(self.0.remove(i).buffer);
            } else {
                i += 1;
            }
        }
        let i = self.0.iter().rposition(|s| s.size == size && s.ready.is_some())?;
        Some(self.0.remove(i))
    }
}

static EXACT_SPARE: Mutex<SpareBuffers> = Mutex::new(SpareBuffers(Vec::new()));

/// Tests that make copies of views' own bytes ([`exact`]) take this: they
/// share the process's copies, spare buffers and blocks, and one's asks let
/// go of another's copies.
#[cfg(test)]
pub(crate) fn view_copies_lock() -> std::sync::MutexGuard<'static, ()> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Tests: while it lives, copies of views' own bytes made on this thread
/// are cut from blocks or not as asked ([`view_bytes_pool`]), and every
/// submission has landed for what this thread lets go of and takes again.
#[cfg(test)]
pub(crate) struct TestViewCopies;

#[cfg(test)]
impl TestViewCopies {
    pub(crate) fn set(pool: bool) -> TestViewCopies {
        TEST_POOL.set(Some(pool));
        TEST_SUBMISSIONS.set(Some((0, u64::MAX)));
        TestViewCopies
    }
}

/// Tests: the copies of views' own bytes kept for title memory in
/// `[from, to)` are let go of (memory of a test that went may be another's
/// now, at the same addresses).
#[cfg(test)]
pub(crate) fn forget_copies_in(from: u64, to: u64) {
    let mut guard = EXACT.lock().unwrap_or_else(|e| e.into_inner());
    guard.1.retain(|&(start, _), _| start < from || start >= to);
    guard.2 = exact_bytes(&guard.1);
}

/// Tests: whether the range at `start` of the block whose buffer is `block`
/// (its raw address) is free, once what this thread let go of has landed.
#[cfg(test)]
pub(crate) fn range_free(block: usize, start: u64) -> bool {
    use windows::core::Interface;
    let mut blocks = view_blocks();
    blocks.settle(crate::host::now_ms(), spare_landed);
    blocks.is_free(|m| m.buffer.as_raw() as usize == block, start)
}

/// Tests: how many copies of views' own bytes are kept for title memory in
/// `[from, to)`.
#[cfg(test)]
fn copies_in(from: u64, to: u64) -> usize {
    let guard = EXACT.lock().unwrap_or_else(|e| e.into_inner());
    guard.1.range((from, 0)..(to, 0)).count()
}

#[cfg(test)]
impl Drop for TestViewCopies {
    fn drop(&mut self) {
        TEST_POOL.set(None);
        TEST_SUBMISSIONS.set(None);
    }
}

#[cfg(test)]
mod spare_view_buffers {
    use super::{SpareBuffer, SpareBuffers, TEST_POOL, TEST_SUBMISSIONS, exact_size};
    use std::sync::atomic::Ordering::Relaxed;

    fn spare(size: u64, mark: u64, id: u32) -> SpareBuffer<u32> {
        SpareBuffer { size, buffer: id, data: std::ptr::null_mut(), gpu: 0, mark, ready: None }
    }

    /// Copies of views' own bytes take buffers of whole 64 KiB, as a
    /// committed buffer takes of memory anyway; off, as before.
    #[test]
    fn view_copies_are_made_in_size_classes() {
        assert_eq!(exact_size(16, true), 64 << 10);
        assert_eq!(exact_size(64 << 10, true), 64 << 10);
        assert_eq!(exact_size((64 << 10) + 1, true), 128 << 10);
        assert_eq!(exact_size(3 << 20, true), 3 << 20);
        assert_eq!(exact_size((3 << 20) + 5, true), (3 << 20) + (64 << 10));
        assert_eq!(exact_size(16, false), 256);
        assert_eq!(exact_size(300, false), 512);
    }

    /// A spare is handed out only once the submissions it waits for have
    /// landed, by its size, the newest first; once past them it goes after
    /// its time; the oldest go past the most bytes kept; whatever goes is let
    /// go through the caller.
    #[test]
    fn spare_view_buffers_wait_for_their_submissions_and_are_bounded() {
        const K64: u64 = 64 << 10;
        let mut gone = Vec::new();
        let mut s = SpareBuffers::<u32>(Vec::new());
        s.put(spare(K64, 10, 1), |b| gone.push(b));
        s.put(spare(2 * K64, 10, 2), |b| gone.push(b));
        s.put(spare(K64, 20, 3), |b| gone.push(b));
        // Nothing has finished: nothing is handed out, however long.
        assert!(s.take(K64, 100, |_| false, |b| gone.push(b)).is_none());
        assert!(s.take(K64, 1_000_000, |_| false, |b| gone.push(b)).is_none());
        assert!(gone.is_empty());
        // Up to 10 landed: 1, not 3; then 20, and 3.
        let to = |n: u64| move |mark: u64| mark <= n;
        assert_eq!(s.take(K64, 1000, to(10), |b| gone.push(b)).map(|b| b.buffer), Some(1));
        assert!(s.take(K64, 1000, to(19), |b| gone.push(b)).is_none());
        assert_eq!(s.take(K64, 1500, to(20), |b| gone.push(b)).map(|b| b.buffer), Some(3));
        assert!(gone.is_empty());
        // 2 was found landed at 1000: gone at its time, through the caller.
        assert!(s.take(4 * K64, 1000 + SpareBuffers::<u32>::KEPT_MS, to(20), |b| gone.push(b)).is_none());
        assert_eq!(gone, [2]);
        assert!(s.0.is_empty());
        // Past the most bytes: the oldest go, through the caller.
        let many = SpareBuffers::<u32>::MOST / K64;
        for i in 0..many + 3 {
            s.put(spare(K64, 30, i as u32), |b| gone.push(b));
        }
        assert_eq!(s.0.len() as u64, many);
        assert_eq!(s.0[0].buffer, 3);
        assert_eq!(gone, [2, 0, 1, 2]);
    }

    /// Copies of views' own bytes that come and go (ring positions moving
    /// on) are made on the buffers of those let go of once their
    /// submissions have landed: no new memory for most of them, and each
    /// one's card address is its buffer's.
    #[test]
    fn copies_of_views_come_on_buffers_let_go_of() {
        let _one = super::view_copies_lock();
        let Some(host) = crate::host::host() else { return };
        if !super::view_bytes_reuse() {
            return;
        }
        // Buffers of their own (`VICTORY_VIEW_BYTES_POOL=0`).
        TEST_POOL.set(Some(false));
        // Everything has landed.
        TEST_SUBMISSIONS.set(Some((0, u64::MAX)));
        let before = super::EXACT_REUSED.load(Relaxed);
        // Addresses no title memory is at: nothing reads them here.
        let base = 0x7e00_0000_0000u64;
        for i in 0..1000u64 {
            let copy = super::exact(base + i * 0x100, 0x80).expect("a copy");
            assert_eq!(copy.width(), 64 << 10);
            // SAFETY: a live buffer.
            assert_eq!(copy.gpu(base + i * 0x100), unsafe { copy.buffer.GetGPUVirtualAddress() });
        }
        TEST_SUBMISSIONS.set(None);
        TEST_POOL.set(None);
        assert!(super::EXACT_REUSED.load(Relaxed) > before + 200, "buffers let go of are used again");
        // SAFETY: a plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    /// With the sweep once in so many new copies, the copies nothing holds
    /// and nothing asked for lately still go: of a thousand made one after
    /// the other, no more stay than those asked for lately and the copies
    /// one sweep is late by.
    #[test]
    fn copies_nothing_holds_still_go_with_the_sweep_less_often() {
        let _one = super::view_copies_lock();
        if crate::host::host().is_none() {
            return;
        }
        let _setting = super::TestViewCopies::set(true);
        // Addresses no title memory is at: nothing reads them here.
        let base = 0x7b00_0000_0000u64;
        let end = base + 1000 * 0x100;
        super::forget_copies_in(base, end);
        for i in 0..1000u64 {
            drop(super::exact(base + i * 0x100, 0x80).expect("a copy"));
        }
        let kept = super::copies_in(base, end);
        // (512 asks a copy stays for, `exact`'s `LATELY`.)
        assert!(kept <= 512 + super::view_bytes_sweep() as usize, "{kept} kept");
        assert!(kept >= 256, "those asked for lately stay: {kept}");
        super::forget_copies_in(base, end);
    }

    /// A copy a list still holds (recorded, or in the air) is never let go,
    /// and one let go while a submission that may name it has not landed
    /// gives its buffer to no other copy until that one and the lag after it
    /// have.
    #[test]
    fn a_buffer_a_flight_may_read_is_not_handed_out() {
        use windows::core::Interface;
        let _one = super::view_copies_lock();
        if crate::host::host().is_none() || !super::view_bytes_reuse() {
            return;
        }
        // Buffers of their own (`VICTORY_VIEW_BYTES_POOL=0`).
        TEST_POOL.set(Some(false));
        let base = 0x7d00_0000_0000u64;
        let lag = (0..).find(|&n| crate::host::landed_by(1, 1 + n)).unwrap();
        // Submission 100 begun, 50 finished.
        TEST_SUBMISSIONS.set(Some((100, 50)));
        // Held as a list holds the copies it refreshes.
        let held = super::exact(base, 0x80).unwrap();
        let held_buffer = held.buffer.as_raw() as usize;
        // Let go while 100 may still read it.
        let flown = super::exact(base + 0x100, 0x80).unwrap().buffer.as_raw() as usize;
        let before = super::EXACT_REUSED.load(Relaxed);
        let mut i = 2;
        let mut next = || {
            let copy = super::exact(base + i * 0x100, 0x80).unwrap();
            i += 1;
            copy.buffer.as_raw() as usize
        };
        let spare_of = |raw: usize| {
            let spare = super::EXACT_SPARE.lock().unwrap();
            spare.0.iter().find(|s| s.buffer.as_raw() as usize == raw).map(|s| s.ready)
        };
        // Enough asks to let the first copies go from the pool (more than
        // the 256 kept and the 512 asks a copy stays for), fewer than fill
        // the spares.
        for _ in 0..600 {
            let raw = next();
            assert_ne!(raw, held_buffer, "a buffer a list holds is another copy's");
            assert_ne!(raw, flown, "a buffer a flight may read is another copy's");
        }
        assert_eq!(spare_of(flown), Some(None), "let go of, and waiting for its submissions");
        assert_eq!(spare_of(held_buffer), None, "a copy a list holds is not let go of");
        // 100 is past the lag (`crate::host::bury_lag`) only at 100 + lag.
        TEST_SUBMISSIONS.set(Some((200, 100 + lag - 1)));
        let _ = next();
        assert!(spare_of(flown).is_none_or(|ready| ready.is_none()), "not before the lag");
        TEST_SUBMISSIONS.set(Some((200, 100 + lag)));
        for _ in 0..100 {
            assert_ne!(next(), held_buffer, "a buffer a list holds is another copy's");
        }
        TEST_SUBMISSIONS.set(None);
        TEST_POOL.set(None);
        assert!(spare_of(flown).is_none_or(|ready| ready.is_some()), "free once its submissions landed");
        assert!(super::EXACT_REUSED.load(Relaxed) > before, "once landed, buffers are used again");
        drop(held);
    }
}

/// With the frame line: the buffer views that got a copy of their own
/// bytes ([`exact`]), per frame over `frames`, and the copies kept now.
/// Nothing while there are none.
pub(crate) fn exact_line(frames: f64) {
    // (Blocks emptied go with no copy made, too.)
    blocks_let_go(crate::host::now_ms());
    let [asked, made, refused] = [0, 1, 2].map(|i| EXACT_STATS[i].swap(0, Ordering::Relaxed));
    if asked == 0 {
        return;
    }
    let (kept, bytes) = {
        let guard = EXACT.lock().unwrap_or_else(|e| e.into_inner());
        (guard.1.len(), exact_held(&guard.1, guard.2))
    };
    let [in_blocks, own_buffers, blocks, block_bytes] = view_blocks_counts();
    tracing::info!(
        "buffer views off their copy's elements (they were refused and read zeros; VICTORY_VIEW_BYTES=0 refuses them again): \
         {:.1} asked for per frame, {:.1} copies of their own bytes made per frame, {kept} kept ({:.1} MB), {:.1} \
         refused per frame for the limit (VICTORY_VIEW_BYTES_MB); since the start {} of {} copies made on a buffer let go \
         of before, no new memory (VICTORY_VIEW_BYTES_REUSE=0: none), {in_blocks} cut from blocks of which there are \
         {blocks} now ({:.1} MB; VICTORY_VIEW_BYTES_POOL=0: none), and {own_buffers} buffers of their own made",
        asked as f64 / frames,
        made as f64 / frames,
        bytes as f64 / 1e6,
        refused as f64 / frames,
        EXACT_REUSED.load(Ordering::Relaxed),
        OWN_MADE.load(Ordering::Relaxed),
        block_bytes as f64 / 1e6,
    );
}

#[cfg(test)]
mod window_tests {
    use super::{
        EXACT_PIECE, LOOSE, WINDOW, cover, default_card_limits_mb, default_window_kb, exact_cut, fallback_share, grid,
        grid_of, holder, let_go_short, longest_tail, resolve_card_limits, shared_key, tail_of, window_of,
    };

    #[test]
    fn card_limits_scale_with_local_vram_budget() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;

        // Unknown (WARP / query failure) and <= 12 GiB keep the 12 GB baseline.
        assert_eq!(default_card_limits_mb(None), (16, 512));
        assert_eq!(default_card_limits_mb(Some(8 * GIB)), (16, 512));
        assert_eq!(default_card_limits_mb(Some(11 * GIB)), (16, 512));
        assert_eq!(default_card_limits_mb(Some(12 * GIB)), (16, 512));

        // 16 GB tier (> 12 GiB, < 20 GiB), including WDDM budgets around 13.5–15 GiB.
        assert_eq!(default_card_limits_mb(Some(13 * GIB)), (4, 2048));
        assert_eq!(default_card_limits_mb(Some(14 * GIB)), (4, 2048));
        assert_eq!(default_card_limits_mb(Some(15 * GIB)), (4, 2048));
        assert_eq!(default_card_limits_mb(Some(16 * GIB)), (4, 2048));

        // 24–32+ GB tier (>= 20 GiB): 1 MiB min, 25% of budget capped at 8192 MiB.
        assert_eq!(default_card_limits_mb(Some(20 * GIB)), (1, 5120));
        assert_eq!(default_card_limits_mb(Some(24 * GIB)), (1, 6144));
        assert_eq!(default_card_limits_mb(Some(32 * GIB)), (1, 8192));
        assert_eq!(default_card_limits_mb(Some(48 * GIB)), (1, 8192));

        // Explicit env overrides always win, clamp min to >= 1 MiB, and saturate on overflow.
        assert_eq!(resolve_card_limits(Some(32 * GIB), Some(8), Some(4096)), (8 * MIB, 4096 * MIB));
        assert_eq!(resolve_card_limits(Some(12 * GIB), Some(0), Some(1024)), (MIB, 1024 * MIB));
        assert_eq!(resolve_card_limits(None, Some(u64::MAX), Some(u64::MAX)), (u64::MAX, u64::MAX));
        assert_eq!(resolve_card_limits(None, None, None), (16 * MIB, 512 * MIB));
    }

    /// An ask that may take any window takes the longest that holds all of
    /// it, and none that holds only a part.
    #[test]
    fn an_ask_takes_the_longest_window_that_holds_it() {
        let cell = 0xd_1200_0000u64;
        let (ask, end) = (cell + 0x9_0000, cell + 0xb_0000);
        assert_eq!(holder([].into_iter(), ask, end), None);
        let there = [
            (cell, 0x4_0000),            // ends below the ask
            (cell + 0x8_0000, 0x2_0000), // holds its first half only
            (cell + 0x8_0000, 0x4_0000), // holds it
            (cell + 0x4_0000, 0x10_0000), // holds it, longer
            (cell + 0xa_0000, 0x40_0000), // begins above it
        ];
        assert_eq!(holder(there.into_iter(), ask, end), Some((cell + 0x4_0000, 0x10_0000)));
        // Of two as long, the one that begins lower.
        let two = [(cell + 0x8_0000, 0x8_0000), (cell + 0x4_0000, 0x8_0000)];
        assert_eq!(holder(two.into_iter(), ask, end), Some((cell + 0x4_0000, 0x8_0000)));
    }

    /// What windows lie over counts each byte once.
    #[test]
    fn overlapping_windows_cover_their_memory_once() {
        assert_eq!(cover([].into_iter()), 0);
        let apart = [(0x10_0000u64, 0x4_0000u64), (0x20_0000, 0x4_0000)];
        assert_eq!(cover(apart.into_iter()), 0x8_0000);
        // One inside another, one overlapping its end, one touching.
        let over = [
            (0x10_0000u64, 0x10_0000u64),
            (0x14_0000, 0x4_0000),
            (0x1c_0000, 0x8_0000),
            (0x24_0000, 0x4_0000),
        ];
        assert_eq!(cover(over.into_iter()), 0x18_0000);
    }

    /// With no host buffer for the grid's window, a sized ask gets a window
    /// that holds it, else one cut at 64 KiB lines around just the range.
    #[test]
    fn a_window_of_just_the_range_is_cut_at_64_kib_lines() {
        assert_eq!(exact_cut(0x1_0000, 0x1_0001), (0x1_0000, 0x1_0000));
        assert_eq!(exact_cut(0x1_ffff, 0x2_0001), (0x1_0000, 0x2_0000));
        assert_eq!(exact_cut(0x123_4567, 0x123_5000), (0x123_0000, 0x1_0000));
        let (start, len) = exact_cut(0x7f_ff00, 0x80_0100);
        assert!(start <= 0x7f_ff00 && start + len >= 0x80_0100 && start % EXACT_PIECE == 0 && len % EXACT_PIECE == 0);
        // A window that holds the range is taken before one is made.
        let windows = [(0u64, 4 << 20), (0x40_0000, 1 << 20), (0x40_0000, 4 << 20)];
        assert_eq!(holder(windows.into_iter(), 0x40_1000, 0x40_2000), Some((0x40_0000, 4 << 20)));
        assert_eq!(holder(windows.into_iter(), 0x3f_f000, 0x40_1000), None);
    }

    /// In a sparse cell without room, an ask that may take any window takes
    /// a window there that holds its range, never the sparse cell itself;
    /// ranges of draws over the same memory share one instead of each being
    /// a window of its own; and one that none holds makes its own.
    #[test]
    fn fallback_windows_are_shared_by_the_ranges_they_hold() {
        let cell = 0x4000_0000u64;
        // The cell itself (sparse), and the windows of earlier asks.
        let entries = [
            ((cell, WINDOW), true),
            ((cell + 0x1_0000, 0x3_0000), false),
            ((cell + 0x1_0000, 0x1_0000), false),
            ((cell + 0x8_0000, 0x1_0000), false),
        ];
        // Inside the larger of the first two: it, not a new window.
        assert_eq!(shared_key(entries.into_iter(), cell + 0x1_8000, cell + 0x2_0000), Some((cell + 0x1_0000, 0x3_0000)));
        assert_eq!(shared_key(entries.into_iter(), cell + 0x1_0000, cell + 0x1_0100), Some((cell + 0x1_0000, 0x3_0000)));
        // Reaching past every window: none (the sparse cell holds it, but is
        // what has no room).
        assert_eq!(shared_key(entries.into_iter(), cell + 0x3_f000, cell + 0x4_1000), None);
        assert_eq!(shared_key(entries.into_iter(), cell + 0x8_8000, cell + 0x9_8000), None);
        assert_eq!(shared_key(entries.into_iter(), cell + 0x8_8000, cell + 0x8_9000), Some((cell + 0x8_0000, 0x1_0000)));
        // (On by default.)
        assert!(fallback_share());
    }

    /// An emergency let-go with the table held by the caller does nothing
    /// and is not counted: nothing deadlocks.
    #[test]
    fn the_emergency_let_go_does_not_wait_for_a_table_the_caller_holds() {
        let _held = LOOSE.write().unwrap_or_else(|e| e.into_inner());
        assert_eq!(let_go_short(), (0, 0));
    }

    /// A tail runs from the ask's page to the end of its 4 MiB cell, and an
    /// ask takes the longest tail there is that holds it.
    #[test]
    fn tails_run_to_the_cells_end_and_the_longest_is_taken() {
        let cell = 0xd_1200_0000u64;
        let ask = cell + 0x12_3456;
        assert_eq!(tail_of(ask, ask + 1), (cell + 0x10_0000, WINDOW - 0x10_0000));
        // The cell's first page: the whole cell, the window there always was.
        assert_eq!(tail_of(cell + 0xffff, cell + 0x1_0000), (cell, WINDOW));
        let end = cell + WINDOW;
        let tail = |from: u64| (cell + from, WINDOW - from);
        // Nothing there, or only tails that begin above the ask.
        assert_eq!(longest_tail([].into_iter(), ask, ask + 1), None);
        assert_eq!(longest_tail([tail(0x20_0000)].into_iter(), ask, ask + 1), None);
        // The longest of those that hold the ask; windows that do not reach
        // the cell's end (cut on a finer grid for asks with a length) and
        // windows of other cells are not tails.
        let there = [
            (cell - WINDOW, WINDOW),
            (cell, 0x4_0000),
            tail(0x8_0000),
            tail(0x10_0000),
            (cell + 0x10_0000, 0x4_0000),
            tail(0x20_0000),
        ];
        assert_eq!(longest_tail(there.into_iter(), ask, ask + 1), Some(tail(0x8_0000)));
        let (start, bytes) = tail(0x8_0000);
        assert!(start <= ask && start + bytes == end);
        // The whole cell's window is the longest tail of all.
        let with_whole = [(cell, WINDOW), tail(0x8_0000)];
        assert_eq!(longest_tail(with_whole.into_iter(), ask, ask + 1), Some((cell, WINDOW)));
    }

    /// The setting takes powers of two from 64 KiB to 4 MiB; anything else
    /// leaves the grid as it was.
    #[test]
    fn the_grid_is_a_power_of_two_or_the_default() {
        assert_eq!(grid(None), WINDOW);
        assert_eq!(grid(Some(4096)), WINDOW);
        assert_eq!(grid(Some(1024)), 1 << 20);
        assert_eq!(grid(Some(256)), 256 << 10);
        assert_eq!(grid(Some(64)), 64 << 10);
        for bad in [0, 32, 100, 1000, 8192] {
            assert_eq!(grid(Some(bad)), WINDOW, "{bad}");
        }
    }

    /// Unset, the grid is 1 MiB on a PC of 24 GiB or less and 4 MiB on a
    /// bigger one or one whose memory is not known; a setting wins either
    /// way, and one the grid refuses is 4 MiB, as it always was.
    #[test]
    fn cpu_sides_are_plain_on_a_pc_of_24_gib_or_less_unless_set_and_only_with_own_sends() {
        const GIB: u64 = 1 << 30;
        assert!(super::plain_of(None, Some(16 * GIB), true));
        assert!(super::plain_of(None, Some(24 * GIB), true));
        assert!(!super::plain_of(None, Some(32 * GIB), true));
        assert!(!super::plain_of(None, None, true));
        assert!(super::plain_of(Some("plain"), Some(64 * GIB), true));
        assert!(super::plain_of(Some(" plain "), None, true));
        assert!(!super::plain_of(Some("shared"), Some(16 * GIB), true));
        // Anything else is not a setting.
        assert!(super::plain_of(Some("1"), Some(16 * GIB), true));
        // The card cannot copy from memory of ours: never without own sends.
        assert!(!super::plain_of(Some("plain"), Some(16 * GIB), false));
        assert!(!super::plain_of(None, Some(16 * GIB), false));
    }

    /// A CPU side of pageable memory is zeroed, counted while it lives, and
    /// what a copy with two sides reads and writes like any mapping.
    #[test]
    fn a_plain_cpu_side_is_zeroed_memory_counted_until_it_goes() {
        let [copies, bytes] = super::plain_stats();
        let size = 3 * super::PIECE as u64;
        let data = super::plain_memory(size).expect("memory");
        // SAFETY: the allocation, `size` bytes.
        let held = unsafe { std::slice::from_raw_parts_mut(data, size as usize) };
        assert!(held.iter().all(|&b| b == 0));
        held[size as usize - 1] = 9;
        let now = super::plain_stats();
        assert!(now[0] > copies && now[1] >= bytes + size);
        // (Given back by the test: the copy made of it is never dropped.)
        let shadow = super::Shadow::unbacked(0x5000_0000, data, size, false);
        assert_eq!(shadow.plain, 0);
        super::plain_free(data, size as usize);
        // With the card's side turned down nothing is taken.
        assert!(super::plain_two(size, || None, false).is_none());
    }

    #[test]
    fn the_grid_is_finer_on_a_pc_of_24_gib_or_less_unless_set() {
        const GIB: u64 = 1 << 30;
        // What 16 GB and 24 GB PCs report (a little under), and the line.
        for small in [15 * GIB + (700 << 20), 16 * GIB, 23 * GIB + (900 << 20), 24 * GIB] {
            assert_eq!(default_window_kb(Some(small)), 1024, "{small}");
            assert_eq!(grid_of(None, Some(small)), 1 << 20, "{small}");
        }
        for big in [24 * GIB + 1, 32 * GIB, 64 * GIB] {
            assert_eq!(default_window_kb(Some(big)), 4096, "{big}");
            assert_eq!(grid_of(None, Some(big)), WINDOW, "{big}");
        }
        assert_eq!(grid_of(None, None), WINDOW);
        // Set: the setting, on either PC.
        for ram in [Some(16 * GIB), Some(32 * GIB), None] {
            assert_eq!(grid_of(Some("4096"), ram), WINDOW);
            assert_eq!(grid_of(Some(" 256 "), ram), 256 << 10);
            assert_eq!(grid_of(Some("1024"), ram), 1 << 20);
            for bad in ["", "x", "100", "8192"] {
                assert_eq!(grid_of(Some(bad), ram), WINDOW, "{bad:?}");
            }
        }
    }

    /// A window holds its ask and is cut on the grid; on the default grid
    /// it is the window there always was.
    #[test]
    fn windows_hold_their_ask_on_the_grid() {
        let (address, end) = (0xd_1234_5678u64, 0xd_1234_5678u64 + 0x9000);
        assert_eq!(window_of(address, end, WINDOW), (0xd_1200_0000, 4 << 20));
        assert_eq!(window_of(address, end, 1 << 20), (0xd_1230_0000, 1 << 20));
        assert_eq!(window_of(address, end, 256 << 10), (0xd_1234_0000, 256 << 10));
        // An ask across a grid line takes both cells.
        let end = address + 0x4_0000;
        assert_eq!(window_of(address, end, 256 << 10), (0xd_1234_0000, 512 << 10));
        for g in [64u64 << 10, 256 << 10, 1 << 20, WINDOW] {
            let (start, len) = window_of(address, end, g);
            assert!(start <= address && start + len >= end);
            assert!(start % g == 0 && len % g == 0);
        }
    }
}

#[cfg(test)]
mod loose_tests {
    use super::{BUFFERS_CHANGED, LOOSE, LOOSE_FOUND_HITS, LooseWays, MAKE_HOOKS, MAKING, Shadow, WINDOW};
    use super::{let_go_where, loose, loose_found, window, window_of};
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    /// The four ways of the two switches, the default first and the way of
    /// before last.
    const WAYS: [LooseWays; 4] = [
        LooseWays { found: true, locked: false },
        LooseWays { found: false, locked: false },
        LooseWays { found: true, locked: true },
        LooseWays { found: false, locked: true },
    ];

    /// Title addresses no other test asks for: a region of 64 cells for each
    /// test and way.
    fn region(test: u64, way: usize) -> u64 {
        0x5a00_0000_0000 + (test * 8 + way as u64) * 64 * WINDOW
    }

    /// As `lookup` asks for memory outside buffers.
    fn ask(address: u64, end: u64, unsized_ask: bool, any: bool, ways: LooseWays) -> Option<Arc<Shadow>> {
        if ways.found && let Some(shadow) = loose_found(address, end, unsized_ask, any) {
            return Some(shadow);
        }
        loose(address, end, unsized_ask, any, BUFFERS_CHANGED.load(Ordering::SeqCst), ways)
    }

    /// Windows that begin in `[from, from + 64 cells)` are made by `make`
    /// (copies without a host buffer) until this goes; then what is left of
    /// them is taken out of the table.
    struct Hooked(u64);

    impl Hooked {
        fn new(from: u64, make: impl Fn(u64, u64) -> Option<Arc<Shadow>> + Send + Sync + 'static) -> Hooked {
            MAKE_HOOKS.write().unwrap_or_else(|e| e.into_inner()).push((from, from + 64 * WINDOW, Arc::new(make)));
            Hooked(from)
        }

        fn keys(&self) -> BTreeSet<(u64, u64)> {
            let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
            map.range((self.0, 0)..(self.0 + 64 * WINDOW, 0)).map(|(key, _)| (key.0 - self.0, key.1)).collect()
        }
    }

    impl Drop for Hooked {
        fn drop(&mut self) {
            MAKE_HOOKS.write().unwrap_or_else(|e| e.into_inner()).retain(|hook| hook.0 != self.0);
            let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
            let (from, to) = (self.0, self.0 + 64 * WINDOW);
            // (The copies stay: `Shadow::unbacked` keeps each for good.)
            let _ = let_go_where(&mut map, u64::MAX, |key, _| (from..to).contains(&key.0));
        }
    }

    fn unbacked(start: u64, len: u64) -> Option<Arc<Shadow>> {
        Some(Shadow::unbacked(start, std::ptr::null_mut(), len, false))
    }

    fn random(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed >> 8
    }

    /// The `i`-th ask of a fixed list in the region at `base`: (address, end,
    /// without a length, any window). Few enough that every one comes again
    /// and again, in six cells, at odd addresses, some across a grid line.
    fn asked(base: u64, i: u64) -> (u64, u64, bool, bool) {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ ((i % 48) + 1).wrapping_mul(0x2545_f491_4f6c_dd1d);
        let cell = base + (random(&mut seed) % 6) * WINDOW;
        let address = cell + (random(&mut seed) % (WINDOW - (512 << 10))) / 4 * 4;
        let unsized_ask = (i % 48).is_multiple_of(5);
        let len = if unsized_ask { 1 } else { 4 + random(&mut seed) % (300 << 10) };
        (address, address + len, unsized_ask, (i % 48).is_multiple_of(3))
    }

    /// Asks from eight threads while a ninth lets go of the windows nobody
    /// holds, as the sweep does, in each of the four ways: every answer
    /// holds its range; while an ask holds its answer the table has that
    /// very copy under its key (it was not let go behind the thread that
    /// took it without the lock); no window is being made twice at once;
    /// and the threads did remember answers where they may.
    #[test]
    fn asks_from_eight_threads_keep_their_windows_while_a_ninth_lets_idle_ones_go() {
        const ASKS: u64 = 12_000;
        for (way, ways) in WAYS.into_iter().enumerate() {
            let base = region(1, way);
            let making: Arc<Mutex<BTreeSet<(u64, u64)>>> = Arc::default();
            let made = Arc::new(AtomicU64::new(0));
            let hooked = Hooked::new(base, {
                let (making, made) = (making.clone(), made.clone());
                move |start, len| {
                    assert!(making.lock().unwrap().insert((start, len)), "{start:#x}+{len:#x} made twice at once");
                    // (As long as a small allocation: others get to ask.)
                    std::thread::yield_now();
                    let shadow = unbacked(start, len);
                    made.fetch_add(1, Ordering::Relaxed);
                    assert!(making.lock().unwrap().remove(&(start, len)));
                    shadow
                }
            });
            let hits = LOOSE_FOUND_HITS.load(Ordering::Relaxed);
            let stop = AtomicBool::new(false);
            let (sweeps, went) = std::thread::scope(|s| {
                let askers: Vec<_> = (0..8u64)
                    .map(|t| {
                        s.spawn(move || {
                            let mut seed = 0x1234_5678_9abc_def1u64.wrapping_mul(t + 1);
                            for n in 0..ASKS {
                                let (address, end, unsized_ask, any) = asked(base, random(&mut seed));
                                let shadow = ask(address, end, unsized_ask, any, ways).expect("made by the hook");
                                assert!(shadow.start <= address && shadow.start + shadow.len >= end, "ask {address:#x}");
                                // Held: the table's copy under its key is this one.
                                if n.is_multiple_of(4) {
                                    std::thread::yield_now();
                                }
                                let map = LOOSE.read().unwrap_or_else(|e| e.into_inner());
                                let there = map.get(&(shadow.start, shadow.len));
                                let same = there.is_some_and(|there| Arc::ptr_eq(there, &shadow));
                                assert!(same, "let go while held: {address:#x}");
                            }
                        })
                    })
                    .collect();
                let sweeper = s.spawn(|| {
                    let (mut sweeps, mut went) = (0u64, 0u64);
                    while !stop.load(Ordering::Relaxed) {
                        let gone = {
                            let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
                            // Held by the table and by `Shadow::unbacked` only.
                            let_go_where(&mut map, u64::MAX, |key, s| {
                                (base..base + 64 * WINDOW).contains(&key.0) && Arc::strong_count(s) == 2
                            })
                        };
                        sweeps += 1;
                        went += gone.len() as u64;
                        std::thread::sleep(Duration::from_micros(150));
                    }
                    (sweeps, went)
                });
                // (The sweeper is told to end whether or not an asker failed.)
                let asked: Vec<_> = askers.into_iter().map(|asker| asker.join()).collect();
                stop.store(true, Ordering::Relaxed);
                let swept = sweeper.join().expect("the sweeper");
                assert!(asked.iter().all(|asker| asker.is_ok()), "an asker failed");
                swept
            });
            let made = made.load(Ordering::Relaxed);
            let hits = LOOSE_FOUND_HITS.load(Ordering::Relaxed) - hits;
            println!("way {way}: {sweeps} sweeps let {went} windows go, {made} made, {hits} remembered (all tests')");
            assert!(sweeps > 20 && went > 0 && made >= went, "{sweeps} sweeps, {went} let go, {made} made");
            assert!(making.lock().unwrap().is_empty());
            assert!(MAKING.lock().unwrap().range((base, 0)..(base + 64 * WINDOW, 0)).next().is_none());
            if ways.found {
                assert!(hits > 0);
            }
            drop(hooked);
        }
    }

    /// A door a window's making stands at until it is opened.
    #[derive(Default)]
    struct Door {
        state: Mutex<(u32, bool)>,
        told: Condvar,
    }

    impl Door {
        /// Called by the making: counted, then stands until the door is open.
        fn stand(&self) {
            let mut state = self.state.lock().unwrap();
            state.0 += 1;
            self.told.notify_all();
            while !state.1 {
                state = self.told.wait(state).unwrap();
            }
        }

        /// Waits until `n` makings have come to the door.
        fn came(&self, n: u32) {
            let mut state = self.state.lock().unwrap();
            while state.0 < n {
                state = self.told.wait(state).unwrap();
            }
        }

        fn open(&self) {
            self.state.lock().unwrap().1 = true;
            self.told.notify_all();
        }
    }

    /// While a window is being made for one cell (its making stands at a
    /// door), asks for other cells are answered, those for windows that are
    /// there and one whose window must be made; a second ask for the window
    /// being made waits for it and gets the same copy, made once. With
    /// `VICTORY_WINDOW_MAKE_LOCKED=1` an ask for another cell stands until
    /// the making is done, as before.
    #[test]
    fn no_ask_stands_while_a_window_is_made_for_another_cell() {
        let spawn_ask = |address: u64, ways: LooseWays| {
            let (tell, told) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                // (Asked of the table every time: this thread remembers nothing.)
                let _ = tell.send(ask(address, address + 64, false, false, ways));
            });
            told
        };
        for (way, ways) in [WAYS[1], WAYS[3]].into_iter().enumerate() {
            let base = region(2, way);
            let door: Arc<Door> = Arc::default();
            let made: Arc<Mutex<Vec<(u64, u64)>>> = Arc::default();
            let hooked = Hooked::new(base, {
                let (door, made) = (door.clone(), made.clone());
                move |start, len| {
                    made.lock().unwrap().push((start, len));
                    if (base + WINDOW..base + 2 * WINDOW).contains(&start) {
                        door.stand();
                    }
                    unbacked(start, len)
                }
            });
            // Cell 2's window is there before.
            let two = ask(base + 2 * WINDOW + 8, base + 2 * WINDOW + 72, false, false, ways).expect("made");
            let first = spawn_ask(base + WINDOW + 8, ways);
            door.came(1);
            let other = spawn_ask(base + 2 * WINDOW + 8, ways);
            let new = spawn_ask(base + 3 * WINDOW + 8, ways);
            let second = spawn_ask(base + WINDOW + 8, ways);
            if ways.locked {
                // As before: everything stands behind the table's lock.
                assert!(other.recv_timeout(Duration::from_millis(60)).is_err());
                assert!(new.try_recv().is_err() && second.try_recv().is_err() && first.try_recv().is_err());
            } else {
                let other = other.recv_timeout(Duration::from_secs(20)).expect("an ask for a window there stood");
                assert!(Arc::ptr_eq(&other.expect("there"), &two));
                let new = new.recv_timeout(Duration::from_secs(20)).expect("an ask for another cell's new window stood");
                let (address, grid) = (base + 3 * WINDOW + 8, window());
                assert_eq!(new.expect("made").start, window_of(address, address + 64, grid).0);
                // The same window: it waits, and nothing is made beside it.
                assert!(second.recv_timeout(Duration::from_millis(60)).is_err());
                assert!(first.try_recv().is_err());
            }
            door.open();
            let wait = Duration::from_secs(20);
            let first = first.recv_timeout(wait).expect("the making ended").expect("made");
            let second = second.recv_timeout(wait).expect("told").expect("there");
            assert!(Arc::ptr_eq(&first, &second));
            if ways.locked {
                assert!(Arc::ptr_eq(&other.recv_timeout(wait).expect("the lock went").expect("there"), &two));
                assert!(new.recv_timeout(wait).expect("the lock went").is_some());
            }
            let made = made.lock().unwrap().clone();
            let in_one = made.iter().filter(|key| (base + WINDOW..base + 2 * WINDOW).contains(&key.0)).count();
            assert_eq!((made.len(), in_one), (3, 1), "{made:x?}");
            drop(hooked);
        }
    }

    /// A window that could not be made is no answer, and whoever waited for
    /// it tries for itself.
    #[test]
    fn who_waits_for_a_window_that_could_not_be_made_makes_it() {
        let ways = WAYS[1];
        let base = region(3, 0);
        let door: Arc<Door> = Arc::default();
        // The first thread to try is refused every time it tries, not only the
        // first time: an ask whose making is refused lets idle windows go and
        // tries once more (`loose_try`'s retry), and windows other tests left
        // in the process-wide table can be idle enough for that. Refused once
        // only, the retry made the window itself, and this test failed with
        // the suite's timing.
        let hooked = Hooked::new(base, {
            let door = door.clone();
            let refused: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);
            move |start, len| {
                let me = std::thread::current().id();
                let first = {
                    let mut refused = refused.lock().unwrap();
                    *refused.get_or_insert(me)
                };
                if first != me {
                    return unbacked(start, len);
                }
                // (Only the first try finds the door shut.)
                door.stand();
                None
            }
        });
        // (Without a length: an ask with one would get a window of just its
        // range from the host when the grid's cannot be made.)
        let asking = |ways: LooseWays| {
            let (tell, told) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tell.send(ask(base + 100, base + 101, true, false, ways));
            });
            told
        };
        let first = asking(ways);
        door.came(1);
        let second = asking(ways);
        assert!(second.recv_timeout(Duration::from_millis(40)).is_err());
        door.open();
        let wait = Duration::from_secs(20);
        let first = first.recv_timeout(wait).expect("ended");
        let second = second.recv_timeout(wait).expect("told").expect("made by the one that waited");
        // The refused ask has no window of its own making: none at all, or,
        // where it tried once more after the waiter had made the window, that
        // very window.
        assert!(first.is_none_or(|window| Arc::ptr_eq(&window, &second)));
        assert_eq!((second.start, second.len), (base, WINDOW));
        assert_eq!(hooked.keys(), BTreeSet::from([(0, WINDOW)]));
    }

    /// The same asks get the same windows in each of the four ways: one
    /// thread's asks one by one (those that may take any window too, whose
    /// answer hangs on what is there), then eight threads' asks at once
    /// (named by the ask alone); the windows made and the windows in the
    /// table are the same sets.
    #[test]
    fn the_same_windows_are_made_whichever_way_the_switches_stand() {
        type Seen = (Vec<(u64, u64)>, BTreeSet<(u64, u64)>, BTreeSet<(u64, u64)>);
        let mut seen: Vec<Seen> = Vec::new();
        for (way, ways) in WAYS.into_iter().enumerate() {
            let base = region(4, way);
            let made: Arc<Mutex<BTreeMap<(u64, u64), u32>>> = Arc::default();
            let hooked = Hooked::new(base, {
                let made = made.clone();
                move |start, len| {
                    *made.lock().unwrap().entry((start - base, len)).or_default() += 1;
                    unbacked(start, len)
                }
            });
            // One by one, each ask three times: the answer by (start, bytes).
            let mut answers = Vec::new();
            for i in (0..48).chain(0..48).chain((0..48).rev()) {
                let (address, end, unsized_ask, any) = asked(base, i);
                let shadow = ask(address, end, unsized_ask, any, ways).expect("made");
                assert!(shadow.start <= address && shadow.start + shadow.len >= end);
                answers.push((shadow.start - base, shadow.len));
            }
            // At once, in cells of their own: asks named by the ask alone.
            let later = base + 8 * WINDOW;
            std::thread::scope(|s| {
                for t in 0..8u64 {
                    s.spawn(move || {
                        for n in 0..600 {
                            let (address, end, unsized_ask, _) = asked(later, (n * 7 + t * 5) % 48);
                            let shadow = ask(address, end, unsized_ask, false, ways).expect("made");
                            assert!(shadow.start <= address && shadow.start + shadow.len >= end);
                        }
                    });
                }
            });
            let made = made.lock().unwrap().clone();
            // Nothing lets go here: each window is made once.
            assert!(made.values().all(|&n| n == 1), "way {way}: {made:x?}");
            seen.push((answers, made.into_keys().collect(), hooked.keys()));
            assert_eq!(seen[way].1, seen[way].2, "way {way}");
        }
        for way in 1..WAYS.len() {
            assert!(seen[way].0 == seen[0].0, "way {way}: other answers");
            assert_eq!(seen[way].1, seen[0].1, "way {way}: other windows made");
            assert_eq!(seen[way].2, seen[0].2, "way {way}: other windows in the table");
        }
        assert!(seen[0].1.len() >= 12);
    }

    /// Through `find`, as draws ask: memory in no title buffer gets the
    /// window of its ask, the same copy again, and another after the first
    /// was let go.
    #[test]
    fn find_gives_the_window_again_and_a_new_one_after_it_was_let_go() {
        let base = region(5, 0);
        let hooked = Hooked::new(base, unbacked);
        let first = super::find(base + 0x1234, 64).expect("made");
        for _ in 0..3 {
            assert!(Arc::ptr_eq(&super::find(base + 0x1234, 64).expect("there"), &first));
        }
        assert_eq!((first.start, first.len), window_of(base + 0x1234, base + 0x1234 + 64, window()));
        // Held: it stays. Not held: it goes, and the thread's memory with it.
        let let_go = || {
            let mut map = LOOSE.write().unwrap_or_else(|e| e.into_inner());
            let cell = base..base + WINDOW;
            let_go_where(&mut map, u64::MAX, |key, s| cell.contains(&key.0) && Arc::strong_count(s) == 2).len()
        };
        assert_eq!(let_go(), 0);
        let was = Arc::as_ptr(&first);
        drop(first);
        assert_eq!(let_go(), 1);
        let again = super::find(base + 0x1234, 64).expect("made anew");
        assert!(Arc::as_ptr(&again) != was);
        assert_eq!(hooked.keys().len(), 1);
    }
}

#[cfg(test)]
mod ram_tests {
    use super::ram_keep;

    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;

    /// Ten minutes while the PC has room; 5 s and then 1.5 s as it has
    /// less free or the shared memory nears its budget, each with at most
    /// what brings it back under its line (64 MiB at least).
    #[test]
    fn windows_are_kept_while_the_pc_has_room_and_go_sooner_without() {
        // Room: free memory at or above 1.5 GiB, shared memory under 85 %.
        assert_eq!(ram_keep(Some(8 * GIB), GIB, 8 * GIB), (600_000, u64::MAX));
        assert_eq!(ram_keep(Some(1536 * MIB), 0, 0), (600_000, u64::MAX));
        assert_eq!(ram_keep(None, GIB, 8 * GIB), (600_000, u64::MAX));
        // Less free: 5 s, then 1.5 s below half the line.
        assert_eq!(ram_keep(Some(GIB), 0, 8 * GIB), (5_000, 512 * MIB));
        assert_eq!(ram_keep(Some(1500 * MIB), 0, 8 * GIB), (5_000, 64 * MIB));
        assert_eq!(ram_keep(Some(768 * MIB), 0, 8 * GIB), (5_000, 768 * MIB));
        assert_eq!(ram_keep(Some(500 * MIB), 0, 8 * GIB), (1_500, 1036 * MIB));
        assert_eq!(ram_keep(Some(0), 0, 0), (1_500, 1536 * MIB));
        // The shared memory over 85 % and over 95 % of its budget.
        let budget = 8000 * MIB;
        let at = |percent: u64| budget / 100 * percent;
        assert_eq!(ram_keep(Some(8 * GIB), at(85) - 1, budget), (600_000, u64::MAX));
        assert_eq!(ram_keep(Some(8 * GIB), at(90), budget), (5_000, at(90) - at(85)));
        assert_eq!(ram_keep(Some(8 * GIB), at(85), budget), (5_000, 64 * MIB));
        assert_eq!(ram_keep(Some(8 * GIB), at(96), budget), (1_500, at(96) - at(85)));
        // Both: the longer way back.
        assert_eq!(ram_keep(Some(GIB), at(99), budget), (1_500, at(99) - at(85)));
        assert_eq!(ram_keep(Some(100 * MIB), at(86), budget), (1_500, 1436 * MIB));
        // Under a gigabyte free.
        let (ms, most) = ram_keep(Some(900 * MIB), 6000 * MIB, 8000 * MIB);
        assert_eq!((ms, most), (5_000, 636 * MIB));
        // Nothing known: as the older rule with its memory unknown.
        assert_eq!(ram_keep(None, 0, 0), (10_000, u64::MAX));
    }
}

/// For device-removed reports: the copy of title memory whose host range
/// starts closest below host GPU address `va`, and where `va` is in it.
pub(crate) fn near(va: u64) -> String {
    let mut all: Vec<(u64, u64, u64)> = buffers()
        .values()
        .filter_map(|e| e.shadow.as_deref().map(|s| (s.gpu, s.start, s.len)))
        .collect();
    all.extend(
        LOOSE
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|s| (s.gpu, s.start, s.len)),
    );
    let below = all.iter().filter(|c| c.0 <= va).max();
    let above = all.iter().filter(|c| c.0 > va).min();
    let mut text = match below {
        Some(&(gpu, start, len)) => format!(
            "; the nearest title memory copy below it: {start:#x}+{len:#x} at host {gpu:#x}, offset {:#x}",
            va - gpu
        ),
        None => "; no title memory copy below it".into(),
    };
    if let Some(&(gpu, start, len)) = above {
        text.push_str(&format!(
            "; the nearest above: {start:#x}+{len:#x} at host {gpu:#x} ({} copies in all)",
            all.len()
        ));
    }
    text
}

#[cfg(test)]
mod whole_tests {
    use super::{WHOLE_PIECE, copy_changed_pieces};
    use std::collections::BTreeMap;

    /// A small xorshift: the same bytes on every run.
    fn next(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn copied_pieces_are_exactly_the_changed_ones() {
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let base = 3 * WHOLE_PIECE + 4096;
        let len = 7 * WHOLE_PIECE + 12345;
        let mut src: Vec<u8> = (0..len).map(|_| next(&mut rng) as u8).collect();
        let mut dst = vec![0u8; len];
        let mut held = BTreeMap::new();
        let mut room = usize::MAX / 2;
        for step in 0..40 {
            // Change a few bytes in a few pieces (none in some steps).
            let mut touched = std::collections::BTreeSet::new();
            if step % 5 != 4 {
                for _ in 0..(next(&mut rng) % 4) {
                    let i = (next(&mut rng) as usize) % len;
                    src[i] = src[i].wrapping_add(1 + (next(&mut rng) % 255) as u8);
                    touched.insert((base + i) / WHOLE_PIECE);
                }
            }
            let mut put_pieces = Vec::new();
            let copied = copy_changed_pieces(
                base,
                base + len,
                &mut held,
                &mut room,
                &mut |at, into| into.copy_from_slice(&src[at - base..at - base + into.len()]),
                &mut |at, bytes| {
                    dst[at - base..at - base + bytes.len()].copy_from_slice(bytes);
                    put_pieces.push(at / WHOLE_PIECE);
                },
            );
            if step == 0 {
                // First sight: everything, as before.
                assert_eq!(copied, len);
            } else {
                let got: std::collections::BTreeSet<usize> = put_pieces.iter().copied().collect();
                assert_eq!(got, touched, "step {step}");
                assert!(copied <= touched.len() * WHOLE_PIECE);
            }
            assert!(dst == src, "step {step}");
        }
    }

    #[test]
    fn other_ranges_and_a_full_cap_stay_exact() {
        let mut rng = 12345u64;
        let len = 5 * WHOLE_PIECE;
        let mut src: Vec<u8> = (0..len).map(|_| next(&mut rng) as u8).collect();
        let mut dst = vec![0u8; len];
        let mut held = BTreeMap::new();
        // Room for two pieces only: the rest is put every time.
        let mut room = 2 * WHOLE_PIECE;
        for step in 0..12 {
            let i = (next(&mut rng) as usize) % len;
            src[i] ^= 0x5a;
            // Alternating ranges whose ends cut pieces differently.
            let (a, b) = if step % 2 == 0 { (0, len) } else { (1000, len - 777) };
            let copied = copy_changed_pieces(
                a,
                b,
                &mut held,
                &mut room,
                &mut |at, into| into.copy_from_slice(&src[at..at + into.len()]),
                &mut |at, bytes| dst[at..at + bytes.len()].copy_from_slice(bytes),
            );
            assert!(copied <= b - a);
            assert!(dst[a..b] == src[a..b], "step {step}");
            let kept: usize = held.values().map(|v| v.len()).sum();
            assert!(kept <= 2 * WHOLE_PIECE);
            // The pieces held never overlap.
            let mut end = 0;
            for (at, v) in &held {
                assert!(*at >= end);
                end = at + v.len();
            }
        }
    }
}

#[cfg(test)]
mod by_address_tests {
    use super::{AtomicU64, Ordering, card_bytes_for};

    /// Bytes counted for a card side are given back when none is made: past
    /// the cap, or when the card refuses the buffer; a later side that fits
    /// is still made on the card (after upstream e942896). As before, the
    /// count kept them, and nothing fit again.
    #[test]
    fn card_sides_not_made_give_their_bytes_back() {
        let used = AtomicU64::new(0);
        let most = 100;
        assert_eq!(card_bytes_for(&used, 60, most, true, true, || Some(1)), Some(1));
        // Past the cap: none, and the count is as it was.
        assert_eq!(card_bytes_for(&used, 50, most, true, true, || Some(2)), None);
        assert_eq!(used.load(Ordering::Relaxed), 60);
        // The card refuses it: the same.
        assert_eq!(card_bytes_for(&used, 30, most, true, true, || None::<u32>), None);
        assert_eq!(used.load(Ordering::Relaxed), 60);
        // So one that fits is made on the card.
        assert_eq!(card_bytes_for(&used, 40, most, true, true, || Some(3)), Some(3));
        assert_eq!(used.load(Ordering::Relaxed), 100);
        // Without room on the card nothing is asked, nor counted.
        let asked = std::cell::Cell::new(false);
        let none = card_bytes_for(&AtomicU64::new(0), 1, most, false, true, || {
            asked.set(true);
            Some(4)
        });
        assert!(none.is_none() && !asked.get());
        // As before: what is not made stays counted (a refused side, then one
        // past the cap), and a side that would fit beside the 60 bytes made
        // is not made on the card.
        let used = AtomicU64::new(60);
        assert_eq!(card_bytes_for(&used, 30, most, true, false, || None::<u32>), None);
        assert_eq!(card_bytes_for(&used, 20, most, true, false, || Some(5)), None);
        assert_eq!(used.load(Ordering::Relaxed), 110);
        assert_eq!(card_bytes_for(&used, 10, most, true, false, || Some(6)), None);
    }
}
