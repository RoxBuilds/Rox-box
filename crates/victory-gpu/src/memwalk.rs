//! The process's memory by what it is, as the system sees it: the walk
//! keys (`walk_*`) of the run report's `[memory.map]`
//! (`VICTORY_MEMORY_WALK=0`: not looked at).
//!
//! The memory map adds up our own counters, and a run's private commit was
//! a third more than all of them (21.6 GB against 15.0). So here the system
//! is asked instead, just before a report is written (every 30 s, from the
//! report's thread):
//! - every region of the address space (`VirtualQuery`), its committed bytes
//!   by type: private, image, mapped. The private bytes are told apart by
//!   whose they are: the title's committed ranges (given by the runtime,
//!   [`title_ranges_from`]), ranges of ours registered when they are made
//!   ([`note`]: CPU sides of copies, sparse windows' CPU sides, title
//!   resources' watched memory), thread stacks (an allocation with a guard
//!   page), and the rest by the size of the allocation they lie in;
//! - the process heaps' committed bytes (`HeapSummary`: what our own `Vec`s
//!   and maps and the driver's small objects hold; their segments are
//!   private regions too, so they are in the rest's classes as well);
//! - the private commit that lies in no region of the address space: commit
//!   charged to the process for memory it does not map, which is what the
//!   system charges for the graphics allocations (the card's own memory, and
//!   the PC's memory the card shares that is not mapped), measured by
//!   `tests::card_memory_and_its_commit` on the host's own card.
//!
//! Nothing here takes a lock the frame waits for: the ranges are copied out
//! of their tables with `try_lock` (a table in use leaves its ranges in the
//! rest), and `VirtualQuery` takes the address space's lock shared, for one
//! region at a time. What the walk cost is in the report (`walk_us`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Whose a registered range is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Ours {
    /// CPU sides of copies in pageable memory of ours (`shadow::plain_memory`).
    PlainSides = 0,
    /// Reservations of sparse windows' CPU sides, committed tile by tile.
    SparseSides = 1,
    /// Title resources' memory of ours that the write watch sees
    /// (`resource::watched_memory`).
    Resources = 2,
}

/// Ranges of ours by start: (bytes, whose).
static OURS: Mutex<std::collections::BTreeMap<usize, (usize, Ours)>> = Mutex::new(std::collections::BTreeMap::new());

/// Whether the walk is made (`VICTORY_MEMORY_WALK`, on unless `0`, read
/// once). With it off nothing is registered either.
pub(crate) fn on() -> bool {
    crate::toggled!("VICTORY_MEMORY_WALK")
}

/// `[start, start + len)` is memory of ours of `whose` from now on.
pub(crate) fn note(start: *const u8, len: usize, whose: Ours) {
    if on() && !start.is_null() {
        OURS.lock().unwrap_or_else(|e| e.into_inner()).insert(start as usize, (len, whose));
    }
}

/// The range [`note`]d at `start` is given back.
pub(crate) fn forget(start: *const u8) {
    if on() {
        OURS.lock().unwrap_or_else(|e| e.into_inner()).remove(&(start as usize));
    }
}

/// What gives the title's committed ranges (the runtime's, which keeps
/// them): it pushes (start, end) in order and says whether it could look
/// (its table may be in use).
pub type TitleRanges = fn(&mut Vec<(usize, usize)>) -> bool;

static TITLE: std::sync::OnceLock<TitleRanges> = std::sync::OnceLock::new();

/// The runtime gives the walk the title's committed ranges with `ranges`.
pub fn title_ranges_from(ranges: TitleRanges) {
    let _ = TITLE.set(ranges);
}

/// The size classes of allocations the rest is split by: an allocation of
/// fewer bytes than `CLASSES[i]` (and not fewer than the one before) is in
/// class `i`; the last class has the rest. An allocation of exactly 4 MiB (a
/// window's or a cell's size) has a class of its own. The report names them
/// (`report::WALK_KEYS`).
pub(crate) const CLASSES: [u64; 7] = [64 << 10, 1 << 20, 4 << 20, (4 << 20) + 1, 64 << 20, 256 << 20, u64::MAX];

fn class_of(bytes: u64) -> usize {
    CLASSES.iter().position(|&limit| bytes < limit).unwrap_or(CLASSES.len() - 1)
}

/// What one walk found, in bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Walk {
    /// Regions `VirtualQuery` gave.
    pub(crate) regions: u64,
    /// Committed bytes by the region's type.
    pub(crate) private: u64,
    pub(crate) image: u64,
    pub(crate) mapped: u64,
    /// Of the private bytes: the title's committed ranges, ours by [`Ours`],
    /// thread stacks.
    pub(crate) title: u64,
    pub(crate) ours: [u64; 3],
    pub(crate) stacks: u64,
    /// The rest of the private bytes by the size of the allocation they lie
    /// in ([`CLASSES`]): allocations, bytes.
    pub(crate) rest: [[u64; 2]; CLASSES.len()],
    /// Whether the title's ranges could be read (else they are in the rest).
    pub(crate) title_known: bool,
}

impl Walk {
    pub(crate) fn rest_bytes(&self) -> u64 {
        self.rest.iter().map(|r| r[1]).sum()
    }
}

/// One region as `VirtualQuery` gives it, for [`Tally`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Region {
    pub(crate) base: usize,
    pub(crate) size: usize,
    pub(crate) allocation: usize,
    pub(crate) committed: bool,
    /// 0 private, 1 image, 2 mapped.
    pub(crate) kind: u8,
    pub(crate) guard: bool,
}

/// The walk's tally, region by region in the order of addresses: the
/// regions of one allocation come one after the other, so an allocation is
/// counted when the next one begins ([`Tally::flush`]).
pub(crate) struct Tally<'a> {
    walk: Walk,
    /// Known ranges (start, end, 0 title, 1 + `Ours`), in order, not
    /// overlapping.
    known: &'a [(usize, usize, u8)],
    /// The allocation being gathered: base, reserved bytes, its committed
    /// private ranges, whether it has a guard page.
    at: usize,
    reserved: u64,
    committed: Vec<(usize, usize)>,
    guard: bool,
}

impl<'a> Tally<'a> {
    pub(crate) fn new(known: &'a [(usize, usize, u8)], title_known: bool) -> Tally<'a> {
        Tally {
            walk: Walk { title_known, ..Walk::default() },
            known,
            at: usize::MAX,
            reserved: 0,
            committed: Vec::new(),
            guard: false,
        }
    }

    pub(crate) fn region(&mut self, r: Region) {
        self.walk.regions += 1;
        if r.allocation != self.at {
            self.flush();
            self.at = r.allocation;
        }
        self.reserved += r.size as u64;
        self.guard |= r.guard;
        if !r.committed {
            return;
        }
        match r.kind {
            0 => {
                self.walk.private += r.size as u64;
                self.committed.push((r.base, r.base + r.size));
            }
            1 => self.walk.image += r.size as u64,
            _ => self.walk.mapped += r.size as u64,
        }
    }

    /// The allocation gathered is counted: what lies in known ranges by
    /// whose they are, the rest as a stack or by the allocation's size.
    fn flush(&mut self) {
        let mut rest = 0u64;
        for &(a, b) in &self.committed {
            let from = self.known.partition_point(|k| k.1 <= a);
            let mut covered = 0u64;
            for &(s, e, whose) in self.known[from..].iter().take_while(|k| k.0 < b) {
                let n = (e.min(b) - s.max(a)) as u64;
                covered += n;
                match whose {
                    0 => self.walk.title += n,
                    w => self.walk.ours[usize::from(w - 1).min(2)] += n,
                }
            }
            rest += (b - a) as u64 - covered;
        }
        if rest > 0 {
            if self.guard {
                self.walk.stacks += rest;
            } else {
                let class = &mut self.walk.rest[class_of(self.reserved)];
                class[0] += 1;
                class[1] += rest;
            }
        }
        self.committed.clear();
        self.reserved = 0;
        self.guard = false;
    }

    pub(crate) fn done(mut self) -> Walk {
        self.flush();
        self.walk
    }
}

/// The known ranges in order, joined into one list: the title's (`title`,
/// joined ranges in order) and ours (`ours`: start, bytes, whose). Where two
/// overlap, the first that holds a byte has it.
pub(crate) fn known_of(title: &[(usize, usize)], ours: &[(usize, usize, Ours)]) -> Vec<(usize, usize, u8)> {
    let mut all: Vec<(usize, usize, u8)> = title.iter().map(|&(s, e)| (s, e, 0)).collect();
    all.extend(ours.iter().map(|&(s, n, w)| (s, s + n, 1 + w as u8)));
    all.sort_unstable();
    let mut out: Vec<(usize, usize, u8)> = Vec::with_capacity(all.len());
    for (s, e, w) in all {
        let s = out.last().map_or(s, |last| s.max(last.1));
        if s < e {
            out.push((s, e, w));
        }
    }
    out
}

/// What the process's counters say, in bytes.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Counters {
    pub(crate) private_commit: u64,
    pub(crate) private_working_set: u64,
    pub(crate) working_set: u64,
    pub(crate) shared_commit: u64,
}

/// `PROCESS_MEMORY_COUNTERS_EX2` of this process (its last two fields 0
/// where the system does not have them).
pub(crate) fn counters() -> Option<Counters> {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS_EX2 { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure (a system without the
    // larger one refuses it, and the smaller is asked).
    if unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast(), c.cb) } != 0 {
        return Some(Counters {
            private_commit: c.PrivateUsage as u64,
            private_working_set: c.PrivateWorkingSetSize as u64,
            working_set: c.WorkingSetSize as u64,
            shared_commit: c.SharedCommitUsage,
        });
    }
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: as above.
    (unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } != 0).then(|| Counters {
        private_commit: c.PagefileUsage as u64,
        working_set: c.WorkingSetSize as u64,
        ..Counters::default()
    })
}

/// Every region of this process's address space, in order.
pub(crate) fn regions(mut each: impl FnMut(Region)) {
    use windows_sys::Win32::System::Memory as mem;
    let mut at = 0usize;
    loop {
        // SAFETY: plain data filled in by the query.
        let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size; any address may be asked.
        if unsafe { mem::VirtualQuery(at as *const _, &mut info, size_of_val(&info)) } == 0 {
            break;
        }
        let base = info.BaseAddress as usize;
        let size = info.RegionSize;
        if info.State != mem::MEM_FREE {
            each(Region {
                base,
                size,
                allocation: info.AllocationBase as usize,
                committed: info.State == mem::MEM_COMMIT,
                kind: match info.Type {
                    mem::MEM_IMAGE => 1,
                    mem::MEM_MAPPED => 2,
                    _ => 0,
                },
                guard: info.Protect & mem::PAGE_GUARD != 0,
            });
        }
        match base.checked_add(size) {
            Some(next) if next > at => at = next,
            _ => break,
        }
    }
}

/// The committed bytes of the process heaps (`HeapSummary`), and how many
/// heaps there are.
pub(crate) fn heaps() -> (u64, u64) {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Memory::{GetProcessHeaps, HEAP_SUMMARY, HeapSummary};
    let mut handles: Vec<HANDLE> = vec![std::ptr::null_mut(); 64];
    // SAFETY: a buffer of as many handles as said.
    let n = unsafe { GetProcessHeaps(handles.len() as u32, handles.as_mut_ptr()) } as usize;
    if n > handles.len() {
        handles.resize(n, std::ptr::null_mut());
        // SAFETY: as above.
        let again = unsafe { GetProcessHeaps(handles.len() as u32, handles.as_mut_ptr()) } as usize;
        handles.truncate(again.min(handles.len()));
    } else {
        handles.truncate(n);
    }
    let mut committed = 0u64;
    for &heap in &handles {
        let mut s = HEAP_SUMMARY { cb: size_of::<HEAP_SUMMARY>() as u32, cbAllocated: 0, cbCommitted: 0, cbReserved: 0, cbMaxReserve: 0 };
        // SAFETY: a heap of this process and a sized structure.
        if unsafe { HeapSummary(heap, 0, &mut s) } != 0 {
            committed += s.cbCommitted as u64;
        }
    }
    (committed, handles.len() as u64)
}

/// The walk now: the address space by what it holds, with the known ranges
/// as they stand.
pub(crate) fn walk() -> Walk {
    let mut title = Vec::new();
    let title_known = TITLE.get().is_some_and(|ranges| ranges(&mut title));
    let ours: Vec<(usize, usize, Ours)> = match OURS.try_lock() {
        Ok(map) => map.iter().map(|(&s, &(n, w))| (s, n, w)).collect(),
        Err(_) => Vec::new(),
    };
    let known = known_of(&title, &ours);
    let mut tally = Tally::new(&known, title_known);
    regions(|r| tally.region(r));
    tally.done()
}

/// The last walk's cost and the largest, in microseconds.
pub(crate) static WALK_US: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Walks and gives the report the walk keys of `[memory.map]`
/// (`report::WALK_KEYS`, in their order): the address space, the heaps, the
/// process's counters, and the card's memory groups as the system gives
/// them.
pub(crate) fn report() {
    if !on() {
        return;
    }
    let began = std::time::Instant::now();
    let w = walk();
    let (heap_bytes, _) = heaps();
    let us = began.elapsed().as_micros() as u64;
    WALK_US[0].store(us, Ordering::Relaxed);
    WALK_US[1].fetch_max(us, Ordering::Relaxed);
    let c = counters().unwrap_or_default();
    let groups = crate::host::made_host().and_then(|h| h.video_memory_groups());
    let (made, loaded) = crate::pipeline::host_counts();
    let mut v = [u64::MAX; victory_pipeline::report::WALK_KEYS.len()];
    let fixed = [
        us,
        w.regions,
        c.private_commit,
        c.private_working_set,
        c.working_set,
        c.shared_commit,
        w.private,
        c.private_commit.saturating_sub(w.private),
        w.image,
        w.mapped,
        if w.title_known { w.title } else { u64::MAX },
        w.ours[Ours::PlainSides as usize],
        w.ours[Ours::SparseSides as usize],
        w.ours[Ours::Resources as usize],
        w.stacks,
        w.rest_bytes(),
        heap_bytes,
    ];
    v[..fixed.len()].copy_from_slice(&fixed);
    for (i, [_, bytes]) in w.rest.iter().enumerate() {
        v[fixed.len() + i] = *bytes;
    }
    let at = fixed.len() + CLASSES.len();
    v[at] = w.rest.iter().map(|r| r[0]).sum();
    if let Some([own, shared]) = groups {
        v[at + 1] = own[1];
        v[at + 2] = shared[1];
    }
    v[at + 3] = made + loaded;
    victory_pipeline::report::walk_set(v);
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1 << 20;

    fn region(base: usize, size: usize, allocation: usize, committed: bool, kind: u8, guard: bool) -> Region {
        Region { base, size, allocation, committed, kind, guard }
    }

    /// Private bytes go to the title's ranges and ours where they lie in
    /// them, to stacks in an allocation with a guard page, else to the class
    /// of their allocation's size; image and mapped bytes by their type.
    #[test]
    fn regions_are_told_apart_by_whose_they_are() {
        let title = [(0x1000_0000, 0x1000_0000 + 8 * MIB)];
        let ours = [(0x2000_0000, 4 * MIB, Ours::SparseSides), (0x3000_0000, 2 * MIB, Ours::PlainSides)];
        let known = known_of(&title, &ours);
        let mut t = Tally::new(&known, true);
        // A title arena of 16 MiB: half committed, all of it the title's.
        t.region(region(0x1000_0000, 8 * MIB, 0x1000_0000, true, 0, false));
        t.region(region(0x1000_0000 + 8 * MIB, 8 * MIB, 0x1000_0000, false, 0, false));
        // A cell: a quarter committed.
        t.region(region(0x2000_0000, MIB, 0x2000_0000, true, 0, false));
        t.region(region(0x2000_0000 + MIB, 3 * MIB, 0x2000_0000, false, 0, false));
        // A CPU side, then a block of ours nobody registered next to it.
        t.region(region(0x3000_0000, 2 * MIB, 0x3000_0000, true, 0, false));
        t.region(region(0x3100_0000, 4 * MIB, 0x3100_0000, true, 0, false));
        // A stack: reserved, a guard page, the committed top.
        t.region(region(0x4000_0000, MIB - 8192, 0x4000_0000, false, 0, false));
        t.region(region(0x4000_0000 + MIB - 8192, 4096, 0x4000_0000, true, 0, true));
        t.region(region(0x4000_0000 + MIB - 4096, 4096, 0x4000_0000, true, 0, false));
        // An image and a view.
        t.region(region(0x5000_0000, MIB, 0x5000_0000, true, 1, false));
        t.region(region(0x6000_0000, 3 * MIB, 0x6000_0000, true, 2, false));
        // A big driver block of 300 MiB, all committed.
        t.region(region(0x7000_0000, 300 * MIB, 0x7000_0000, true, 0, false));
        let w = t.done();
        assert_eq!(w.regions, 12);
        assert_eq!(w.title, (8 * MIB) as u64);
        assert_eq!(w.ours, [(2 * MIB) as u64, MIB as u64, 0]);
        assert_eq!(w.stacks, 8192);
        assert_eq!(w.image, MIB as u64);
        assert_eq!(w.mapped, (3 * MIB) as u64);
        assert_eq!(w.rest[3], [1, (4 * MIB) as u64], "the block of exactly 4 MiB");
        assert_eq!(w.rest[6], [1, (300 * MIB) as u64]);
        assert_eq!(w.rest_bytes(), (304 * MIB) as u64);
        assert_eq!(w.private, w.title + w.ours[0] + w.ours[1] + w.stacks + w.rest_bytes());
    }

    /// A range that reaches past a region counts only within it, and ranges
    /// that overlap count each byte once.
    #[test]
    fn known_ranges_count_each_byte_once() {
        let known = known_of(&[(0x1000, 0x5000)], &[(0x3000, 0x4000, Ours::PlainSides)]);
        assert_eq!(known, [(0x1000, 0x5000, 0), (0x5000, 0x7000, 1)]);
        let mut t = Tally::new(&known, true);
        t.region(region(0x2000, 0x4000, 0x2000, true, 0, false));
        let w = t.done();
        assert_eq!((w.title, w.ours[0]), (0x3000, 0x1000));
        assert_eq!(w.rest_bytes(), 0);
    }

    #[test]
    fn allocations_have_their_size_class() {
        assert_eq!(class_of(4096), 0);
        assert_eq!(class_of(64 << 10), 1);
        assert_eq!(class_of((1 << 20) - 1), 1);
        assert_eq!(class_of(1 << 20), 2);
        assert_eq!(class_of(4 << 20), 3);
        assert_eq!(class_of((4 << 20) + 4096), 4);
        assert_eq!(class_of(64 << 20), 5);
        assert_eq!(class_of(1 << 30), 6);
        assert_eq!(victory_pipeline::report::WALK_KEYS.len(), 17 + CLASSES.len() + 4);
    }

    /// The walk of this process finds what the system counts: its private
    /// regions hold at most the private commit, a block of ours shows in its
    /// class, and a range noted as ours is counted as ours.
    #[test]
    fn the_walk_of_this_process_finds_its_own_blocks() {
        use windows_sys::Win32::System::Memory as mem;
        let size = 24 * MIB;
        // SAFETY: a fresh reservation of ours, committed whole.
        let p = unsafe { mem::VirtualAlloc(std::ptr::null(), size, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE) };
        assert!(!p.is_null());
        let before = walk();
        note(p.cast(), size, Ours::PlainSides);
        let noted = walk();
        forget(p.cast());
        // SAFETY: the allocation above, nothing reads it.
        unsafe { mem::VirtualFree(p, 0, mem::MEM_RELEASE) };
        assert!(before.rest[4][1] >= size as u64, "{before:?}");
        assert!(noted.ours[0] >= size as u64, "{noted:?}");
        let c = counters().expect("the process's counters");
        assert!(c.private_commit > 0 && c.working_set > 0);
        let (heap_bytes, heap_count) = heaps();
        assert!(heap_bytes > 0 && heap_count >= 1);
    }

    /// What the walk costs on this process, said (the run report has the
    /// run's own figure).
    #[test]
    fn the_walk_is_cheap() {
        let began = std::time::Instant::now();
        let w = walk();
        let us = began.elapsed().as_micros();
        eprintln!("walk: {} regions in {us} us", w.regions);
        assert!(w.regions > 0);
    }

    /// A measurement, not a check: whether the system charges this process's
    /// commit for memory in the card's own memory, and what host objects cost
    /// in commit. On the high-performance adapter it makes, in steps: buffers
    /// in the card's own memory (a default heap), made resident and then
    /// evicted; a buffer in the PC's memory the CPU maps (an upload heap);
    /// command allocators with a list each, recording some barriers; and
    /// says, after each, how the process's private commit, its private bytes
    /// in the address space, the system's commit and the card's two memory
    /// groups moved. Run with
    /// `cargo test -p victory-gpu --lib card_memory_and_its_commit -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement on the host's own card"]
    fn card_memory_and_its_commit() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
        use windows::Win32::Graphics::Dxgi::*;
        use windows::core::Interface;
        use windows_sys::Win32::System::ProcessStatus::{K32GetPerformanceInfo, PERFORMANCE_INFORMATION};
        const M: i64 = 1 << 20;
        // SAFETY: plain object creation; every out pointer is ours.
        let (adapter, device) = unsafe {
            let factory: IDXGIFactory6 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).expect("a factory");
            let adapter: IDXGIAdapter3 =
                factory.EnumAdapterByGpuPreference(0, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE).expect("an adapter");
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).expect("a device");
            (adapter, device.expect("a device"))
        };
        let look = || {
            let c = counters().unwrap();
            let w = walk();
            let mut p = PERFORMANCE_INFORMATION { cb: size_of::<PERFORMANCE_INFORMATION>() as u32, ..Default::default() };
            // SAFETY: a sized structure.
            unsafe { K32GetPerformanceInfo(&mut p, p.cb) };
            let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            // SAFETY: plain queries.
            unsafe {
                adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own).unwrap();
                adapter.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared).unwrap();
            }
            [
                c.private_commit as i64,
                w.private as i64,
                (p.CommitTotal * p.PageSize) as i64,
                own.CurrentUsage as i64,
                shared.CurrentUsage as i64,
                c.private_working_set as i64,
            ]
        };
        let tell = |what: &str, a: [i64; 6], b: [i64; 6]| {
            eprintln!(
                "{what}: private commit {:+} MiB, private bytes in the address space {:+} MiB, system commit {:+} MiB, \
                 card's own memory {:+} MiB, shared memory {:+} MiB, private working set {:+} MiB",
                (b[0] - a[0]) / M,
                (b[1] - a[1]) / M,
                (b[2] - a[2]) / M,
                (b[3] - a[3]) / M,
                (b[4] - a[4]) / M,
                (b[5] - a[5]) / M
            );
        };
        let buffer = |kind: D3D12_HEAP_TYPE, bytes: u64| {
            let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: bytes,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let state = if kind == D3D12_HEAP_TYPE_UPLOAD { D3D12_RESOURCE_STATE_GENERIC_READ } else { D3D12_RESOURCE_STATE_COMMON };
            let mut b: Option<ID3D12Resource> = None;
            // SAFETY: plain creation of a buffer.
            unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut b) }.expect("a buffer");
            b.expect("a buffer")
        };
        let start = look();
        let card: Vec<ID3D12Resource> = (0..4).map(|_| buffer(D3D12_HEAP_TYPE_DEFAULT, 256 << 20)).collect();
        let with_card = look();
        tell("1024 MiB of buffers in the card's own memory", start, with_card);
        let pageable: Vec<Option<ID3D12Pageable>> = card.iter().map(|b| b.cast::<ID3D12Pageable>().ok()).collect();
        // SAFETY: live objects of this device, nothing uses them.
        unsafe { device.Evict(&pageable) }.expect("evicted");
        let evicted = look();
        tell("the same evicted", with_card, evicted);
        // SAFETY: as above.
        unsafe { device.MakeResident(&pageable) }.expect("resident");
        let back = look();
        tell("the same resident again", evicted, back);
        drop(pageable);
        drop(card);
        let gone = look();
        tell("the same released", back, gone);
        let upload = buffer(D3D12_HEAP_TYPE_UPLOAD, 512 << 20);
        let mut data = std::ptr::null_mut();
        // SAFETY: a buffer of the upload heap, mapped whole and touched.
        unsafe {
            upload.Map(0, None, Some(&mut data)).expect("mapped");
            std::ptr::write_bytes(data.cast::<u8>(), 1, 512 << 20);
        }
        let with_upload = look();
        tell("512 MiB of an upload buffer, mapped and written", gone, with_upload);
        drop(upload);
        // Reserved buffers of 4 MiB with no memory (a sparse window's), then
        // heaps of 64 MiB of the card's (a tile pool's).
        let before = look();
        let reserved: Vec<ID3D12Resource> = (0..256)
            .map(|_| crate::shadow::reserved_buffer_for_tests(&device, 4 << 20).expect("a reserved buffer"))
            .collect();
        let after = look();
        tell("256 reserved buffers of 4 MiB, no memory", before, after);
        drop(reserved);
        let before = look();
        let heaps: Vec<ID3D12Heap> = (0..8)
            .map(|_| {
                let desc = D3D12_HEAP_DESC {
                    SizeInBytes: 64 << 20,
                    Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    Alignment: 0,
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
                };
                let mut h: Option<ID3D12Heap> = None;
                // SAFETY: plain creation of a heap.
                unsafe { device.CreateHeap(&desc, &mut h) }.expect("a heap");
                h.expect("a heap")
            })
            .collect();
        let after = look();
        tell("8 heaps of 64 MiB of the card's own memory", before, after);
        drop(heaps);
        // Allocators, each with a list, recording `barriers` barriers.
        let lists = |barriers: usize| {
            let before = look();
            let mut lists = Vec::new();
            for _ in 0..256 {
                // SAFETY: plain creation of an allocator and a list on it.
                let (allocator, list) = unsafe {
                    let a: ID3D12CommandAllocator =
                        device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("an allocator");
                    let l: ID3D12GraphicsCommandList =
                        device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &a, None).expect("a list");
                    let barrier = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
                    for _ in 0..barriers {
                        l.ResourceBarrier(std::slice::from_ref(&barrier));
                    }
                    l.Close().expect("closed");
                    (a, l)
                };
                lists.push((allocator, list));
            }
            let after = look();
            tell(&format!("256 allocators, each with a list of {barriers} barriers"), before, after);
            eprintln!("  about {} KiB of private commit an allocator and its list", ((after[0] - before[0]) / 256) >> 10);
        };
        lists(0);
        lists(4096);
        lists(65536);
        // Compute pipelines of distinct small programs.
        use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        let blob_bytes = |b: &ID3DBlob| {
            // SAFETY: a live blob's own bytes.
            unsafe { std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()).to_vec() }
        };
        // SAFETY: a root signature of one UAV root descriptor, serialised and
        // made.
        let root: ID3D12RootSignature = unsafe {
            let parameter = D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            };
            let desc = D3D12_ROOT_SIGNATURE_DESC { NumParameters: 1, pParameters: &parameter, ..Default::default() };
            let mut blob: Option<ID3DBlob> = None;
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).expect("serialised");
            device.CreateRootSignature(0, &blob_bytes(&blob.expect("a blob"))).expect("a root signature")
        };
        let programs: Vec<Vec<u8>> = (0..256)
            .map(|i| {
                let text = format!(
                    "RWByteAddressBuffer o : register(u0); [numthreads(64,1,1)] void main(uint3 t : SV_DispatchThreadID) \
                     {{ uint v = t.x * {i}u; for (uint k = 0; k < 32; k++) v = v * 1664525u + {i}u; o.Store(t.x * 4, v); }}"
                );
                let mut code: Option<ID3DBlob> = None;
                // SAFETY: our own text and out pointers.
                unsafe {
                    D3DCompile(
                        text.as_ptr().cast(),
                        text.len(),
                        None,
                        None,
                        None,
                        windows::core::s!("main"),
                        windows::core::s!("cs_5_1"),
                        0,
                        0,
                        &mut code,
                        None,
                    )
                }
                .expect("compiled");
                blob_bytes(&code.expect("code"))
            })
            .collect();
        let before = look();
        let pipelines: Vec<Option<ID3D12PipelineState>> = programs
            .iter()
            .map(|code| {
                let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                };
                // SAFETY: a description of live objects and bytes.
                let made: windows::core::Result<ID3D12PipelineState> = unsafe { device.CreateComputePipelineState(&desc) };
                drop(std::mem::ManuallyDrop::into_inner(desc.pRootSignature));
                made.ok()
            })
            .collect();
        let after = look();
        let n = pipelines.iter().flatten().count() as i64;
        tell(&format!("{n} compute pipelines of small programs"), before, after);
        if n > 0 {
            eprintln!("  about {} KiB of private commit a pipeline", ((after[0] - before[0]) / n) >> 10);
        }
    }
}
