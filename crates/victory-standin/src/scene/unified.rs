//! The unified-memory scene: what a console title does with memory both
//! processors share, each part with an exact expected result the title
//! checks by its own means after every frame. It is the workload and the
//! oracle of the unified-memory work (`victory_gpu::pager`): a later way of
//! keeping title memory and the card's copies of it is accepted only if
//! every part still holds.
//!
//! - **(a) jobs**: a heap of [`JOBS_BYTES`] (`CreateHeap`) with one buffer
//!   placed over all of it and one raw unordered view over the whole
//!   buffer, so the dispatch declares every byte as written. Its 64 lanes
//!   read their store's offset from job records the CPU writes into the same
//!   buffer, and the value from a constant ring in it too; the CPU writes
//!   the next frame's ring slot while the card runs. After the fence the
//!   whole buffer must be what the title wrote and what the lanes stored,
//!   byte for byte.
//! - **(b) aliasing**: one physical page mapped at two title addresses
//!   (`XMemMapPhysicalPages`); the CPU writes through the first, a dispatch
//!   reads through a buffer at the second.
//! - **(c) read back**: the jobs' stores are read before the fence, once a
//!   bottom-of-pipe label the list writes after them holds the frame's
//!   value (the CPU spins on that memory, as a title waits for a label), and
//!   again after the fence.
//! - **(d) a mixed page**: one 4 KiB page of the jobs' buffer that eight
//!   lanes store to (even dwords) while the CPU writes its odd dwords and the
//!   rest of the page, after the submission and before the fence.
//! - **(e) a remap under a live view**: a buffer and its view over a title
//!   address whose physical page the title maps anew every frame (two pages
//!   in turn); a dispatch reads through the view, which is never made again.
//! - **(f) a pointer chase**: a dispatch with no view of the memory follows
//!   two pointers from a head whose address is in root constants (global
//!   loads by address) to a value; the pointers and values are in the
//!   title's own committed memory, which no view declares, and move to
//!   another page every 32 frames.
//! - **(g) descriptors as bytes**: the views of the scene are in a
//!   shader-visible heap in the title's own memory, and every frame the
//!   title copies one record into it as 32 bytes (from a heap the shaders do
//!   not see), choosing which buffer a dispatch writes.
//!
//! The parts need the console's memory calls (`xmem.dll`, [`XMem`]): the
//! demo title runs them (`--memory`); the self-test, which has no runtime,
//! does not.

use std::ffi::c_void;

use victory_shader::native::synth;
use victory_shader::native::synth::gfx10::{
    S_ENDPGM, V_ADD_NC_U32, V_LSHLREV_B32, V_MOV_B32, V_XOR_B32, buffer_store_dword_offen, s_mov_b32, vgpr,
    vop1, vop2,
};
use victory_shader::native::{ComputeIo, StageIo};
use victory_shader::{HwStage, NativeProgram, ResourceType, RootParam, RootType, UsedResource};

use crate::pc::*;
use crate::{Failed, Memory, Title, VIEW_STEP};

/// `XMemVirtualAlloc(base, size, kind, flags, protect)`.
pub type VirtualAlloc = extern "system" fn(*mut c_void, usize, u32, u64, u32) -> *mut c_void;
/// `XMemAllocatePhysicalPages(flags, count in/out, pages out)`.
pub type AllocatePages = extern "system" fn(u64, *mut usize, *mut usize) -> i32;
/// `XMemMapPhysicalPages(address, count, pages)`: the address, or null.
pub type MapPages = extern "system" fn(*mut c_void, usize, *const usize) -> *mut c_void;

/// The console's memory calls a title imports from `xmem.dll`, as bound.
#[derive(Clone, Copy)]
pub struct XMem {
    pub virtual_alloc: VirtualAlloc,
    pub allocate_pages: AllocatePages,
    pub map_pages: MapPages,
}

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const PAGE_READWRITE: u32 = 4;
/// The console's 64 KiB pages: a reservation of them takes physical pages
/// later.
const PAGES_64K: u32 = 0x2000_0000 | 0x40_0000;
const PAGE: usize = 64 << 10;

/// Lanes of every dispatch of the scene (one group, wave32).
pub const LANES: usize = 64;

// (a) The jobs' buffer.
/// The heap and the buffer placed over all of it.
pub const JOBS_BYTES: usize = 8 << 20;
/// The constant ring: slots of [`RING_STEP`] bytes from the start.
const RING_SLOTS: u32 = 16;
const RING_STEP: usize = 256;
/// The job records, 16 bytes each: dword 0 is the byte its lane stores to.
const JOBS_AT: usize = 64 << 10;
const RECORD: usize = 16;
/// (d) The page lanes [`MIXED_FROM`].. store to (even dwords) while the
/// CPU writes the rest of it.
const MIXED_AT: usize = 96 << 10;
const MIXED_FROM: usize = LANES - 8;
/// The other lanes store into 64 KiB pages from here (one each).
const TARGETS_AT: usize = 128 << 10;
/// What every dword of a buffer holds before anything stores there.
pub const UNTOUCHED: u32 = 0xdead_beef;

/// Root constants: four dwords (`b0`), then a table of views (`u0..`).
fn root_layout(views: u32) -> (Vec<RootParam>, Vec<UsedResource>) {
    let layout = vec![
        RootParam { root: RootType::Constants, table_offset_dwords: 0, sgprs: 4, base_register: 0, user_data: 0, slot: 0 },
        RootParam { root: RootType::Table, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data: 4, slot: 1 },
    ];
    let used = (0..views)
        .map(|v| UsedResource {
            kind: ResourceType::Uav,
            root: RootType::Table,
            table_offset_dwords: v * VIEW_STEP / 4,
            lower_bound: v,
            stride: 0,
            dwords: 4,
            user_data: 4,
            slot: 1,
        })
        .collect();
    (layout, used)
}

fn compute(words: &[u32], vgprs: u16, views: u32) -> NativeProgram {
    let (layout, used) = root_layout(views);
    NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs,
        layout,
        used,
        // Five user SGPRs (the constants and the table).
        io: StageIo::Cs(ComputeIo { rsrc2: 5 << 1, threads: [LANES as u32, 1, 1] }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// GFX10 encodings the scene's programs need beyond `synth::gfx10`'s, from
/// the public instruction set reference.
mod isa {
    /// SOPP `s_waitcnt 0`: every counter down to 0.
    pub const S_WAITCNT_ALL: u32 = 0xBF8C_0000;

    /// SMEM `s_load_dwordx4 s[dst:dst+3], s[base:base+1], offset` (bytes).
    pub const fn s_load_dwordx4_at(dst: u8, base: u8, offset: u32) -> [u32; 2] {
        [0x3D << 26 | 0x02 << 18 | (dst as u32) << 6 | (base as u32 >> 1), 125 << 25 | (offset & 0x1F_FFFF)]
    }

    /// MUBUF `buffer_load_dword vdata, vaddr, s[srsrc:srsrc+3], 0 offen`.
    pub const fn buffer_load_dword_offen(vdata: u8, vaddr: u8, srsrc: u8) -> [u32; 2] {
        [0x38 << 26 | 0x0C << 18 | 1 << 12, 0x80 << 24 | ((srsrc as u32 >> 2) & 0x1F) << 16 | (vdata as u32) << 8 | vaddr as u32]
    }

    /// GLOBAL `global_load_dword{,x2} vdst, v[addr:addr+1], off` (`x2`: two
    /// dwords).
    pub const fn global_load(vdst: u8, addr: u8, x2: bool) -> [u32; 2] {
        let op = if x2 { 0x0D } else { 0x0C };
        [0x37 << 26 | op << 18 | 2 << 14, (vdst as u32) << 24 | 0x7D << 16 | addr as u32]
    }
}

/// (a) The jobs program: lane `i` reads its job record at `s0 + 16 i` (the
/// byte offset it stores to) and the ring's constant at `s1`, and stores
/// `(constant ^ i) + s2` there, all through the table's one view.
pub fn jobs_program() -> NativeProgram {
    use isa::*;
    let mut w = vec![s_mov_b32(5, 0x80)];
    w.extend(s_load_dwordx4_at(8, 4, 0));
    w.push(vop2(V_LSHLREV_B32, 1, 0x84, 0)); // v1 = i << 4
    w.push(vop2(V_ADD_NC_U32, 1, 0, 1)); // v1 = s0 + v1
    w.push(vop1(V_MOV_B32, 4, 1)); // v4 = s1
    w.push(S_WAITCNT_ALL);
    w.extend(buffer_load_dword_offen(2, 1, 8)); // v2 = the record's offset
    w.extend(buffer_load_dword_offen(5, 4, 8)); // v5 = the ring's constant
    w.push(S_WAITCNT_ALL);
    w.push(vop2(V_XOR_B32, 3, vgpr(5), 0)); // v3 = v5 ^ i
    w.push(vop2(V_ADD_NC_U32, 3, 2, 3)); // v3 = s2 + v3
    w.extend(buffer_store_dword_offen(3, 2, 8));
    w.push(S_ENDPGM);
    compute(&w, 8, 1)
}

/// (b), (e), (g) The gather program: lane `i` stores the dword at byte
/// `s0 + 4 i` of the table's first view, XORed with `s1`, at byte `s2 + 4 i`
/// of its second.
pub fn gather_program() -> NativeProgram {
    use isa::*;
    let mut w = vec![s_mov_b32(5, 0x80)];
    w.extend(s_load_dwordx4_at(8, 4, 0));
    w.extend(s_load_dwordx4_at(12, 4, VIEW_STEP));
    w.push(vop2(V_LSHLREV_B32, 1, 0x82, 0)); // v1 = i << 2
    w.push(vop2(V_ADD_NC_U32, 2, 0, 1)); // v2 = s0 + v1
    w.push(vop2(V_ADD_NC_U32, 3, 2, 1)); // v3 = s2 + v1
    w.push(S_WAITCNT_ALL);
    w.extend(buffer_load_dword_offen(4, 2, 8));
    w.push(S_WAITCNT_ALL);
    w.push(vop2(V_XOR_B32, 4, 1, 4)); // v4 = s1 ^ v4
    w.extend(buffer_store_dword_offen(4, 3, 12));
    w.push(S_ENDPGM);
    compute(&w, 8, 2)
}

/// (f) The chase program: lane `i` loads the pointer at title address
/// `s0 | s1 << 32` + `8 i`, the pointer that one points at, the dword that
/// one points at, and stores it at byte `4 i` of the table's one view. The
/// head's address is 64 KiB aligned, so adding `8 i` never carries.
pub fn chase_program() -> NativeProgram {
    use isa::*;
    let mut w = vec![s_mov_b32(5, 0x80)];
    w.extend(s_load_dwordx4_at(8, 4, 0));
    w.push(vop2(V_LSHLREV_B32, 1, 0x83, 0)); // v1 = i << 3
    w.push(vop2(V_ADD_NC_U32, 2, 0, 1)); // v2 = s0 + v1
    w.push(vop1(V_MOV_B32, 3, 1)); // v3 = s1
    w.extend(global_load(4, 2, true)); // v[4:5] = the node
    w.push(S_WAITCNT_ALL);
    w.extend(global_load(6, 4, true)); // v[6:7] = the leaf
    w.push(S_WAITCNT_ALL);
    w.extend(global_load(8, 6, false)); // v8 = the value
    w.push(vop2(V_LSHLREV_B32, 9, 0x82, 0)); // v9 = i << 2
    w.push(S_WAITCNT_ALL);
    w.extend(buffer_store_dword_offen(8, 9, 8));
    w.push(S_ENDPGM);
    compute(&w, 12, 1)
}

// What the title writes and expects, frame by frame.

fn ring(f: u32) -> u32 {
    0x5100_0000 ^ f.wrapping_mul(0x9E37_79B9)
}

fn jobs_add(f: u32) -> u32 {
    0x0100_0000 + f
}

/// The byte lane `i` stores to in frame `f`: a page of its own that moves
/// each frame, or a dword of the mixed page.
fn target(f: u32, i: usize) -> usize {
    if i >= MIXED_FROM {
        return MIXED_AT + (i - MIXED_FROM) * 8;
    }
    let page = (i * 7 + f as usize * 3) % LANES;
    TARGETS_AT + page * PAGE + (f as usize % 16) * 4
}

fn stored(f: u32, i: usize) -> u32 {
    (ring(f) ^ i as u32).wrapping_add(jobs_add(f))
}

/// What the CPU writes into the mixed page in frame `f`, at dword `j`.
fn mixed(f: u32, j: usize) -> u32 {
    0x3300_0000 ^ f << 12 ^ j as u32
}

fn alias(f: u32, i: usize) -> u32 {
    0xA1A5_0000 ^ f << 8 ^ i as u32
}

/// Dword `i` of the remapped pages as filled at loading.
fn remapped(page: usize, i: usize) -> u32 {
    0x0E00_0000 + ((page as u32) << 24) + i as u32
}

fn picked_source(f: u32, i: usize) -> u32 {
    0x6000_0000 ^ f << 8 ^ i as u32
}

fn leaf(f: u32, i: usize) -> u32 {
    0xF00D_0000 ^ f << 6 ^ i as u32
}

/// The page of leaves of frame `f` (of three).
fn leaf_page(f: u32) -> usize {
    ((f / 32) % 3) as usize
}

fn word(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]])
}

fn put(b: &mut [u8], i: usize, v: u32) {
    b[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
}

/// A raw unordered view of a whole buffer of `bytes`.
fn raw_view(bytes: usize) -> RawUav {
    RawUav {
        // R32_TYPELESS, buffer, raw.
        format: 39,
        dimension: 1,
        first: 0,
        count: (bytes / 4) as u32,
        stride: 0,
        counter_offset: 0,
        flags: 1,
        _pad: 0,
    }
}

/// The heap slots of the scene's views (its tables).
mod slots {
    /// (b): the buffer at the alias's second address, then its output.
    pub const ALIAS: u32 = 0;
    /// (e): the buffer under the remapped address, then its output.
    pub const REMAP: u32 = 2;
    /// (g): the source, then the slot whose record the title copies in.
    pub const PICKED: u32 = 4;
    pub const COPIED: u32 = 5;
    /// (a): the jobs' buffer.
    pub const JOBS: u32 = 6;
    /// (f): the chase's output.
    pub const CHASE: u32 = 7;
    pub const COUNT: u32 = 8;
}

/// What became of one frame beyond the exact results: behaviours of the
/// layer that are known or that a later stage must remove, counted, not
/// failed on (the demo's `--strict` fails on them). Of the chase, two of
/// title memory by address (`victory_gpu::memory`): lanes that read 0 from a
/// page the card reached for the first time (an access lost: the page is
/// there from the next frame), and lanes that found a value the title wrote
/// at a leaf in this or an earlier frame, but not the one the pointers lead
/// to now (a page reached by a pointer, and named by no view or constant,
/// is brought up to date only in turn, over many frames). Every other
/// difference fails the check.
#[derive(Debug, Default, Clone, Copy)]
pub struct Outcome {
    pub chase_lost: usize,
    pub chase_stale: usize,
    /// Of the stale lanes, those whose value is of an earlier frame (an
    /// older copy of the leaves too, not only of the pointers).
    pub chase_old_values: usize,
    /// (c) Lanes of the jobs whose store was not yet in title memory when
    /// the label the list writes after them was ([`Unified::wait_label`]):
    /// on the console the label comes after what the work before it wrote.
    /// The check after the fence still has to find them.
    pub label_early: usize,
}

/// A small buffer the title reads back, with every dword [`UNTOUCHED`].
struct Out {
    buffer: Obj,
    memory: Memory,
}

impl Out {
    fn new(title: &Title) -> Result<Out, Failed> {
        let buffer = title.buffer(DEFAULT_HEAP, 4096, UNORDERED_FLAG)?;
        let mut memory = Title::mapped(buffer, 4096)?;
        for i in 0..1024 {
            put(memory.bytes_mut(), i, UNTOUCHED);
        }
        Ok(Out { buffer, memory })
    }

    fn lane(&self, i: usize) -> u32 {
        word(self.memory.bytes(), i)
    }
}

/// The scene: made once at loading, then [`Unified::before`],
/// [`Unified::record`], [`Unified::in_flight`], [`Unified::check`] each
/// frame.
pub struct Unified {
    xmem: XMem,
    jobs_pipeline: Obj,
    gather_pipeline: Obj,
    chase_pipeline: Obj,
    one_view_root: Obj,
    two_view_root: Obj,
    heap: Obj,
    table: u64,
    // (a), (c), (d)
    jobs: Memory,
    /// What the jobs' buffer must hold (the title's writes and the lanes').
    model: Vec<u8>,
    // (b)
    alias_cpu: Memory,
    alias_gpu: Memory,
    alias_out: Out,
    // (e)
    remap_at: u64,
    pages: [usize; 2],
    /// The two pages through addresses of their own, and what each holds.
    remap_pages: [Memory; 2],
    remap_model: [Vec<u32>; 2],
    remap_out: Out,
    // (f)
    chain: Memory,
    chase_out: Out,
    /// The pages of leaves a lane found its value in.
    reached: [bool; 3],
    // (g)
    picked: Memory,
    picked_outs: [Out; 2],
    picked_models: [Vec<u32>; 2],
    /// The records of the two outputs' views, in a heap shaders do not see.
    records: u64,
    copied_slot: u64,
    // (c)
    label: *mut u32,
    /// Lanes whose store was not there when the label was, this frame.
    early: usize,
}

impl Unified {
    pub fn new(title: &Title, xmem: XMem) -> Result<Unified, Failed> {
        let step = title.descriptor_step(VIEW_HEAP);
        if step != VIEW_STEP {
            return Err(format!("the device's view descriptors are {step} bytes apart, not {VIEW_STEP}").into());
        }
        let one = [DescriptorRange { kind: RANGE_UAV, count: 1, base_register: 0, space: 0, offset: 0 }];
        let two = [DescriptorRange { kind: RANGE_UAV, count: 2, base_register: 0, space: 0, offset: 0 }];
        let root = |ranges: &[DescriptorRange]| {
            title.root_signature(&[RootParameter::constants(0, 4, VISIBLE_ALL), RootParameter::table(ranges, VISIBLE_ALL)], 0)
        };
        let one_view_root = root(&one)?;
        let two_view_root = root(&two)?;
        let pipeline = |root: Obj, program: NativeProgram| title.compute_pipeline(root, &synth::container(&[program], &[]));
        let jobs_pipeline = pipeline(one_view_root, jobs_program())?;
        let gather_pipeline = pipeline(two_view_root, gather_program())?;
        let chase_pipeline = pipeline(one_view_root, chase_program())?;

        // The title's own memory: the views' heap, the label and the chain.
        let own = (xmem.virtual_alloc)(std::ptr::null_mut(), 6 * PAGE, MEM_COMMIT | MEM_RESERVE, 0, PAGE_READWRITE);
        if own.is_null() {
            return Err("XMemVirtualAlloc gave no committed memory".into());
        }
        // SAFETY: a committed allocation of the title's, never freed.
        let chain = unsafe { Memory::of_title(own.cast(), 6 * PAGE) };
        let label = chain.address() as *mut u32;
        // The views' heap in the title's memory at the label's page's end.
        let placed = chain.address() + (PAGE / 2) as u64;
        let (heap, cpu, table) = title.view_heap_at(slots::COUNT, true, Some(placed))?;
        if cpu != placed || table != placed {
            return Err(format!("a view heap placed at {placed:#x} starts at {cpu:#x} (GPU {table:#x})").into());
        }
        let slot = |n: u32| cpu + u64::from(n * VIEW_STEP);

        // (a) The jobs' heap and its one buffer.
        let memory_heap = title.memory_heap(DEFAULT_HEAP, JOBS_BYTES as u64)?;
        let jobs_buffer = title.placed_buffer(memory_heap, 0, JOBS_BYTES as u64, UNORDERED_FLAG)?;
        let mut jobs = Title::mapped(jobs_buffer, JOBS_BYTES)?;
        let mut model = vec![0u8; JOBS_BYTES];
        for i in 0..JOBS_BYTES / 4 {
            put(&mut model, i, UNTOUCHED);
        }
        jobs.bytes_mut().copy_from_slice(&model);
        title.raw_uav(jobs_buffer, &raw_view(JOBS_BYTES), slot(slots::JOBS));

        // (b), (e) Pages of the title's: a reservation of 64 KiB pages; the
        // alias's page at its first two, the remapped address at the third,
        // the two remapped pages at the fourth and fifth.
        let reserved = (xmem.virtual_alloc)(std::ptr::null_mut(), 8 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        if reserved.is_null() {
            return Err("XMemVirtualAlloc gave no reservation of 64 KiB pages".into());
        }
        let at = |n: usize| reserved as u64 + (n * PAGE) as u64;
        let mut count = 3usize;
        let mut physical = [0usize; 3];
        if (xmem.allocate_pages)(0, &mut count, physical.as_mut_ptr()) == 0 || count != 3 {
            return Err(format!("XMemAllocatePhysicalPages gave {count} pages of 3").into());
        }
        let map = |address: u64, page: usize| -> Result<(), Failed> {
            if (xmem.map_pages)(address as *mut c_void, 1, &page).is_null() {
                return Err(format!("XMemMapPhysicalPages refused to map a page at {address:#x}").into());
            }
            Ok(())
        };
        for (n, page) in [(0, physical[0]), (1, physical[0]), (2, physical[1]), (3, physical[1]), (4, physical[2])] {
            map(at(n), page)?;
        }
        // SAFETY: mapped pages of the title's reservation, never unmapped
        // (the remapped address always has one of its two pages).
        let page_at = |n: usize| unsafe { Memory::of_title(at(n) as *mut u8, PAGE) };
        let alias_cpu = page_at(0);
        let alias_gpu = page_at(1);
        let alias_buffer = title.buffer_at(at(1), PAGE as u64, UNORDERED_FLAG)?;
        title.raw_uav(alias_buffer, &raw_view(PAGE), slot(slots::ALIAS));
        let alias_out = Out::new(title)?;
        title.raw_uav(alias_out.buffer, &raw_view(4096), slot(slots::ALIAS + 1));

        let mut remap_pages = [page_at(3), page_at(4)];
        let mut remap_model = [vec![0u32; LANES], vec![0u32; LANES]];
        for (k, page) in remap_pages.iter_mut().enumerate() {
            for (i, m) in remap_model[k].iter_mut().enumerate() {
                *m = remapped(k, i);
                put(page.bytes_mut(), i, *m);
            }
        }
        let remap_buffer = title.buffer_at(at(2), PAGE as u64, UNORDERED_FLAG)?;
        title.raw_uav(remap_buffer, &raw_view(PAGE), slot(slots::REMAP));
        let remap_out = Out::new(title)?;
        title.raw_uav(remap_out.buffer, &raw_view(4096), slot(slots::REMAP + 1));

        // (f) The chase's output; its memory is the chain's.
        let chase_out = Out::new(title)?;
        title.raw_uav(chase_out.buffer, &raw_view(4096), slot(slots::CHASE));

        // (g) The source, the two outputs, their records where shaders do
        // not see them.
        let picked_buffer = title.buffer(DEFAULT_HEAP, 4096, UNORDERED_FLAG)?;
        let picked = Title::mapped(picked_buffer, 4096)?;
        title.raw_uav(picked_buffer, &raw_view(4096), slot(slots::PICKED));
        let picked_outs = [Out::new(title)?, Out::new(title)?];
        let (_, records, _) = title.view_heap_at(2, false, None)?;
        for (n, out) in picked_outs.iter().enumerate() {
            title.raw_uav(out.buffer, &raw_view(4096), records + (n as u64) * u64::from(VIEW_STEP));
        }
        Ok(Unified {
            xmem,
            jobs_pipeline,
            gather_pipeline,
            chase_pipeline,
            one_view_root,
            two_view_root,
            heap,
            table,
            jobs,
            model,
            alias_cpu,
            alias_gpu,
            alias_out,
            remap_at: at(2),
            pages: [physical[1], physical[2]],
            remap_pages,
            remap_model,
            remap_out,
            chain,
            chase_out,
            reached: [false; 3],
            picked,
            picked_outs,
            picked_models: [vec![UNTOUCHED; LANES], vec![UNTOUCHED; LANES]],
            records,
            copied_slot: slot(slots::COPIED),
            label,
            early: 0,
        })
    }

    /// The chain's pages: the head, the nodes, three pages of leaves.
    fn head(&self) -> u64 {
        self.chain.address() + PAGE as u64
    }

    fn nodes(&self) -> u64 {
        self.chain.address() + 2 * PAGE as u64
    }

    fn leaves(&self, page: usize) -> u64 {
        self.chain.address() + ((3 + page) * PAGE) as u64
    }

    /// Lane `i`'s leaf in frame `f`.
    fn leaf_at(&self, f: u32, i: usize) -> u64 {
        self.leaves(leaf_page(f)) + (((i * 5 + f as usize) % LANES) * 512) as u64
    }

    fn chain_put(&mut self, address: u64, bytes: &[u8]) {
        let at = (address - self.chain.address()) as usize;
        self.chain.bytes_mut()[at..at + bytes.len()].copy_from_slice(bytes);
    }

    /// What the title writes before it records frame `f`: the ring's slot
    /// and the job records, the alias's first address, the remapped page
    /// (mapped anew first), the chain, the picked source and the record
    /// copied into the heap; the label is cleared.
    pub fn before(&mut self, f: u32) -> Result<(), Failed> {
        // SAFETY: the label's dword of the title's memory.
        unsafe { self.label.write_volatile(0) };
        // (a)
        self.write_ring(f);
        for i in 0..LANES {
            let record = [target(f, i) as u32, 0x10b0_0000 + i as u32, f, !(i as u32)];
            for (k, v) in record.into_iter().enumerate() {
                let at = (JOBS_AT + i * RECORD) / 4 + k;
                put(self.jobs.bytes_mut(), at, v);
                put(&mut self.model, at, v);
            }
        }
        // (b)
        for i in 0..LANES {
            put(self.alias_cpu.bytes_mut(), i, alias(f, i));
        }
        // (e) This frame's page under the live view, and its first dword
        // written through that address.
        let k = f as usize % 2;
        if (self.xmem.map_pages)(self.remap_at as *mut c_void, 1, &self.pages[k]).is_null() {
            return Err(format!("XMemMapPhysicalPages refused to map a page at {:#x} again", self.remap_at).into());
        }
        let first = 0xE0E0_0000 + f;
        // SAFETY: the remapped address, mapped just now.
        unsafe { (self.remap_at as *mut u32).write_volatile(first) };
        self.remap_model[k][0] = first;
        // (f)
        let (head, nodes) = (self.head(), self.nodes());
        for i in 0..LANES {
            let node = nodes + (i * 64) as u64;
            self.chain_put(head + (i * 8) as u64, &node.to_le_bytes());
            let leaf_at = self.leaf_at(f, i);
            self.chain_put(node, &leaf_at.to_le_bytes());
            self.chain_put(leaf_at, &leaf(f, i).to_le_bytes());
        }
        // (g)
        for i in 0..LANES {
            put(self.picked.bytes_mut(), i, picked_source(f, i));
        }
        let from = self.records + (f as u64 % 2) * u64::from(VIEW_STEP);
        // SAFETY: two descriptors of the title's heaps, one shaders do not
        // see and one in its own memory: whole records, as bytes.
        unsafe { std::ptr::copy_nonoverlapping(from as *const u8, self.copied_slot as *mut u8, VIEW_STEP as usize) };
        Ok(())
    }

    fn write_ring(&mut self, f: u32) {
        let slot = (f % RING_SLOTS) as usize * RING_STEP / 4;
        for j in 0..RING_STEP / 4 {
            let v = ring(f).wrapping_add(j as u32);
            put(self.jobs.bytes_mut(), slot + j, v);
            put(&mut self.model, slot + j, v);
        }
    }

    /// Frame `f`'s dispatches, into the list being recorded, then the label.
    pub fn record(&self, title: &Title, f: u32) {
        let table = |n: u32| self.table + u64::from(n * VIEW_STEP);
        title.set_heaps(&[self.heap]);
        // (a)
        title.set_compute_root(self.one_view_root);
        title.set_pipeline(self.jobs_pipeline);
        let ring_at = (f % RING_SLOTS) as usize * RING_STEP;
        title.set_compute_constants(0, &[JOBS_AT as u32, ring_at as u32, jobs_add(f), 0]);
        title.set_compute_table(1, table(slots::JOBS));
        title.dispatch(1, 1, 1);
        // (b), (e), (g)
        title.set_compute_root(self.two_view_root);
        title.set_pipeline(self.gather_pipeline);
        for (slot, xor) in [(slots::ALIAS, f.wrapping_mul(0x0101_0101)), (slots::REMAP, f.rotate_left(7)), (slots::PICKED, !f)] {
            title.set_compute_constants(0, &[0, xor, 0, 0]);
            title.set_compute_table(1, table(slot));
            title.dispatch(1, 1, 1);
        }
        // (f)
        title.set_compute_root(self.one_view_root);
        title.set_pipeline(self.chase_pipeline);
        let head = self.head();
        title.set_compute_constants(0, &[head as u32, (head >> 32) as u32, 0, 0]);
        title.set_compute_table(1, table(slots::CHASE));
        title.dispatch(1, 1, 1);
        // (c)
        title.write_value(self.label as u64, f + 1);
    }

    /// What the title writes while frame `f` runs: the next frame's ring
    /// slot, and its part of the mixed page.
    pub fn in_flight(&mut self, f: u32) {
        self.write_ring(f + 1);
        let page = MIXED_AT / 4;
        let mut cpu = |j: usize| {
            let v = mixed(f, j);
            put(self.jobs.bytes_mut(), page + j, v);
            put(&mut self.model, page + j, v);
        };
        for j in (1..16).step_by(2) {
            cpu(j);
        }
        for j in 64..1024 {
            cpu(j);
        }
    }

    /// (c) Waits for frame `f`'s label (at most `patience`), then checks
    /// the jobs' stores, before the fence: how many lanes' stores were not
    /// there yet ([`Outcome::label_early`]).
    pub fn wait_label(&mut self, f: u32, patience: std::time::Duration) -> Result<usize, Failed> {
        let began = std::time::Instant::now();
        loop {
            // SAFETY: the label's dword; the card's write lands there.
            let got = unsafe { self.label.read_volatile() };
            if got == f + 1 {
                break;
            }
            if began.elapsed() > patience {
                return Err(format!(
                    "(c) the label the list writes after its dispatches never came ({got:#x} after {} ms, waiting for {:#x})",
                    patience.as_millis(),
                    f + 1
                )
                .into());
            }
            std::thread::yield_now();
        }
        // A lane whose byte still holds what stood there before the frame:
        // its store had not landed when the label had (counted, see
        // [`Outcome::label_early`]). Any other value fails.
        let mut early = 0;
        for i in 0..LANES {
            let at = target(f, i);
            let got = word(self.jobs.bytes(), at / 4);
            if got != stored(f, i) && got == word(&self.model, at / 4) {
                early += 1;
            }
        }
        if early == 0 {
            self.jobs_stored(f, "after a wait for the label")?;
        } else if early < LANES {
            // Some landed and some not: the check after the fence says
            // whether the rest came.
            for i in 0..LANES {
                let at = target(f, i);
                let got = word(self.jobs.bytes(), at / 4);
                if got != stored(f, i) && got != word(&self.model, at / 4) {
                    return Err(format!(
                        "(c) after a wait for the label: the jobs' lane {i} stored {got:#010x} at byte {at:#x}, neither its \
                         value {:#010x} nor what stood there",
                        stored(f, i)
                    )
                    .into());
                }
            }
        }
        self.early = early;
        Ok(early)
    }

    fn jobs_stored(&self, f: u32, when: &str) -> Result<(), Failed> {
        for i in 0..LANES {
            let at = target(f, i);
            let got = word(self.jobs.bytes(), at / 4);
            if got != stored(f, i) {
                return Err(format!(
                    "(c) {when}: the jobs' lane {i} stored {got:#010x} at byte {at:#x} of the heap's buffer, not {:#010x}",
                    stored(f, i)
                )
                .into());
            }
        }
        Ok(())
    }

    /// After frame `f`'s fence: every part. An access of the chase lost to a
    /// page the card reaches for the first time (title memory by address
    /// reads 0 until the frame after the card asked for the page,
    /// `victory_gpu::memory`) is counted, not a failure; any other
    /// difference is.
    pub fn check(&mut self, f: u32) -> Result<Outcome, Failed> {
        // (a), (c), (d): the whole buffer.
        for i in 0..LANES {
            put(&mut self.model, target(f, i) / 4, stored(f, i));
        }
        self.jobs_stored(f, "after the fence")?;
        if self.jobs.bytes() != self.model.as_slice() {
            let at = self.jobs.bytes().iter().zip(&self.model).position(|(a, b)| a != b).unwrap_or(0) & !3;
            let what = match at {
                a if a < JOBS_AT => "the constant ring",
                a if a < MIXED_AT => "the job records",
                a if a < MIXED_AT + 4096 => "(d) the mixed page",
                _ => "the lanes' pages",
            };
            return Err(format!(
                "(a) the jobs' buffer differs at byte {at:#x} ({what}): {:#010x}, the title and the lanes left {:#010x}",
                word(self.jobs.bytes(), at / 4),
                word(&self.model, at / 4)
            )
            .into());
        }
        // (b)
        let xor_b = f.wrapping_mul(0x0101_0101);
        for i in 0..LANES {
            let seen = word(self.alias_gpu.bytes(), i);
            if seen != alias(f, i) {
                return Err(format!("(b) the alias's second address holds {seen:#010x} at dword {i}, the first was given {:#010x}", alias(f, i)).into());
            }
            let got = self.alias_out.lane(i);
            if got != alias(f, i) ^ xor_b {
                return Err(format!(
                    "(b) a dispatch read {:#010x} at dword {i} through the alias's second address, the CPU wrote {:#010x} through its first",
                    got ^ xor_b,
                    alias(f, i)
                )
                .into());
            }
        }
        // (e)
        let k = f as usize % 2;
        let xor_e = f.rotate_left(7);
        if word(self.remap_pages[k].bytes(), 0) != self.remap_model[k][0] {
            return Err(format!("(e) the page mapped under the view does not hold what was written through it ({:#010x})", word(self.remap_pages[k].bytes(), 0)).into());
        }
        for i in 0..LANES {
            let got = self.remap_out.lane(i) ^ xor_e;
            if got != self.remap_model[k][i] {
                return Err(format!(
                    "(e) a dispatch read {got:#010x} at dword {i} through a view of an address mapped anew, the page there holds {:#010x} (the other page {:#010x})",
                    self.remap_model[k][i],
                    self.remap_model[1 - k][i]
                )
                .into());
            }
        }
        // (g)
        let k = f as usize % 2;
        for i in 0..LANES {
            self.picked_models[k][i] = picked_source(f, i) ^ !f;
        }
        for (n, out) in self.picked_outs.iter().enumerate() {
            for i in 0..LANES {
                let got = out.lane(i);
                if got != self.picked_models[n][i] {
                    return Err(format!(
                        "(g) the output {n} holds {got:#010x} at dword {i}, not {:#010x} (the title copied the record of output {k} into the heap)",
                        self.picked_models[n][i]
                    )
                    .into());
                }
            }
        }
        // (f)
        // A 0 is an access lost while the card has not yet reached this
        // frame's page of leaves (no lane found its value there before): the
        // head, the nodes and each page of leaves are asked for once.
        let page = leaf_page(f);
        let new_page = !self.reached[page];
        let mut outcome = Outcome { label_early: std::mem::take(&mut self.early), ..Outcome::default() };
        for i in 0..LANES {
            let got = self.chase_out.lane(i);
            if got == leaf(f, i) {
                self.reached[page] = true;
                continue;
            }
            if got == 0 && new_page {
                outcome.chase_lost += 1;
                continue;
            }
            // A value the title wrote at a leaf in this frame or before: the
            // lane followed a pointer the title had changed, or read a leaf
            // it had written again, from an older copy.
            let x = got ^ leaf(0, 0);
            let (then, lane) = (x >> 6, x as usize & 63);
            if then <= f && leaf(then, lane) == got {
                outcome.chase_stale += 1;
                if then < f {
                    outcome.chase_old_values += 1;
                }
                continue;
            }
            return Err(format!(
                "(f) the chase's lane {i} found {got:#010x}, the pointers lead to {:#010x} at {:#x}",
                leaf(f, i),
                self.leaf_at(f, i)
            )
            .into());
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(program: &NativeProgram) -> Vec<String> {
        victory_shader::gfx10::decode(&program.code)
            .expect("decodes")
            .iter()
            .map(|i| i.text(false))
            .collect()
    }

    /// The programs are the instructions they say, by the decoder's reading.
    #[test]
    fn the_programs_decode_as_written() {
        let jobs = texts(&jobs_program());
        assert!(jobs.iter().any(|t| t.starts_with("buffer_load_dword v2, v1, s[8:11]")), "{jobs:?}");
        assert!(jobs.iter().any(|t| t.starts_with("buffer_store_dword v3, v2, s[8:11]")), "{jobs:?}");
        let gather = texts(&gather_program());
        assert!(gather.iter().any(|t| t.starts_with("s_load_dwordx4 s[12:15], s[4:5]")), "{gather:?}");
        let chase = texts(&chase_program());
        assert!(chase.iter().any(|t| t == "global_load_dwordx2 v[4:5], v[2:3], off"), "{chase:?}");
        assert!(chase.iter().any(|t| t == "global_load_dword v8, v[6:7], off"), "{chase:?}");
        for t in [&jobs, &gather, &chase] {
            assert_eq!(t.last().map(String::as_str), Some("s_endpgm"));
        }
    }

    /// The programs translate, and only the chase reaches title memory by
    /// address (the directory of copies, `emit::SLOT_MEMORY`).
    #[test]
    fn the_programs_translate() {
        use victory_shader::emit::{SLOT_MEMORY, translate};
        for (program, by_address) in [(jobs_program(), false), (gather_program(), false), (chase_program(), true)] {
            let shader = translate(&synth::container(&[program], &[])).expect("translates");
            assert_eq!(shader.root_srvs.contains(&SLOT_MEMORY), by_address, "{:?}", shader.root_srvs);
        }
    }

    /// Every lane of the jobs stores to a byte of its own, in its own page
    /// or in the mixed page, never into the ring or the records.
    #[test]
    fn the_jobs_lanes_store_apart() {
        for f in [0, 1, 17, 299] {
            let mut seen = std::collections::HashSet::new();
            for i in 0..LANES {
                let at = target(f, i);
                assert!(seen.insert(at), "frame {f} lane {i}");
                assert!(at >= MIXED_AT && at + 4 <= JOBS_BYTES);
                if i >= MIXED_FROM {
                    assert!(((at - MIXED_AT) / 4).is_multiple_of(2) && at < MIXED_AT + 64);
                }
            }
        }
    }

    /// The leaves' page moves every 32 frames, through three.
    #[test]
    fn the_leaves_move() {
        assert_eq!([0, 31, 33, 70, 100].map(leaf_page), [0, 0, 1, 2, 0]);
        assert!((0..LANES).all(|i| leaf(5, i) != 0));
    }
}
