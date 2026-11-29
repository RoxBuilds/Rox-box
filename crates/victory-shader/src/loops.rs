//! What a program's loops do with memory, from its SSA form ([`crate::ir`]):
//! whether a loop waits on memory (a poll) or only walks it (a gather).
//!
//! A loop is closed by a branch to a block that stands before the branching
//! one on every way from the entry (its head; see `back_edges`); its body is
//! the natural loop (the blocks from which the branching block is reached
//! without passing the head). Then:
//!
//! - a **poll** reads memory at an address the loop does not change (every
//!   register the address is made of is set before the loop) and leaves, or
//!   goes round, on what it read, and stores nothing (an atomic stores, as a
//!   retried compare and swap of a value read just before does, unless all
//!   it writes is set before the loop): it can only end when
//!   something else changes that memory (another group, dispatch, queue or
//!   the CPU), so on the card its time is waiting time;
//! - a **gather** (`Reads`) reads memory and stores nothing but is not a
//!   poll: its addresses move with the loop (a filter kernel over
//!   neighbours, a walk of a list), so its time is the reads' time, which
//!   grows with where the memory is (far memory is slow) but waits on no one;
//! - any other loop is a plain loop.
//!
//! Memory here is the card's memory as a shader reads it: vector loads of
//! buffers, of memory by address and of images (samples included), atomics,
//! and scalar loads past the cache (GLC). Scalar loads without GLC read
//! constants, which no one changes while a program runs: they make a gather
//! at most. The local data share is not memory here (a wait on it is a
//! group's own meeting).

use std::collections::HashSet;

use crate::gfx10::{Fields, Operand};
use crate::ir::{EXEC, Program, Reg, Value};

/// What a program's loops are, the most telling one: a poll before a
/// gather before a plain loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LoopKind {
    None,
    /// A loop that stores to memory, or reads none.
    Loop,
    /// A loop that reads memory, stores none and is not a poll.
    Reads,
    /// A loop that waits on memory something else changes.
    Poll,
}

/// The loops of `p`, the most telling kind of them ([`LoopKind`]).
pub fn kind(p: &Program) -> LoopKind {
    look(p, false).0
}

/// The reads of `p` its poll loops wait on ([`LoopKind::Poll`]): each
/// `(block, instruction)` of a read at an address its loop does not change
/// whose value decides a way out or round. Empty without a poll.
pub fn polled_reads(p: &Program) -> Vec<(usize, usize)> {
    let mut sites = look(p, true).1;
    sites.sort_unstable();
    sites.dedup();
    sites
}

/// The heads (IR blocks) of the loops of `p` that may wait on memory: whose
/// way out, or round, is decided by what the loop itself reads from memory
/// (at one address, as a poll, or at moving ones, as a walk back over other
/// groups' flags that goes on only once a flag is there), stores or not. A
/// loop decided by its count alone is not one, even with a count read from
/// memory before it (the one that runs four billion times on a view that
/// reads zeros). With `VICTORY_POLL_LOOP_SCOPE=reads` the translator gives
/// these loops the poll loops' limit (`emit::poll_loop_limit`; else polls
/// alone, [`poll_heads`]): such a loop may stand while another group works,
/// and one cut short leaves its group's work undone.
pub fn waiting_heads(p: &Program) -> Vec<usize> {
    let mut heads: Vec<usize> = back_edges(p)
        .into_iter()
        .filter(|&(latch, head)| {
            let Some(body) = body(p, head, latch) else { return false };
            let mut order: Vec<usize> = body.iter().copied().collect();
            order.sort_by_key(|&b| (p.blocks[b].offset, b));
            let read: HashSet<Value> = order
                .iter()
                .flat_map(|&b| p.blocks[b].insts.iter())
                .filter(|i| matches!(touch(i.name(), &i.fields), Touch::Read | Touch::Atomic))
                .flat_map(|i| i.writes.iter().map(|w| w.1))
                .collect();
            !read.is_empty() && decides(p, &order, &body, latch, read)
        })
        .map(|(_, head)| head)
        .collect();
    heads.sort_unstable();
    heads.dedup();
    heads
}

/// The heads (IR blocks) of the poll loops of `p` ([`LoopKind::Poll`]).
pub fn poll_heads(p: &Program) -> Vec<usize> {
    let mut heads: Vec<usize> = back_edges(p)
        .into_iter()
        .filter(|&(latch, head)| loop_kind(p, head, latch, false).0 == LoopKind::Poll)
        .map(|(_, head)| head)
        .collect();
    heads.sort_unstable();
    heads.dedup();
    heads
}

/// The heads of the loops whose body tests ray-tracing structure nodes
/// (an `image_bvh*` instruction): a walk down a structure, which a program
/// bounds itself (a count of steps it checks), often far past the compute loop
/// limit. Sorted, without repeats.
pub fn walk_heads(p: &Program) -> Vec<usize> {
    let mut heads: Vec<usize> = back_edges(p)
        .into_iter()
        .filter(|&(latch, head)| {
            body(p, head, latch).is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|&b| p.blocks[b].insts.iter().any(|i| i.name().starts_with("image_bvh")))
            })
        })
        .map(|(_, head)| head)
        .collect();
    heads.sort_unstable();
    heads.dedup();
    heads
}

/// [`kind`], and with `all` every poll's reads ([`polled_reads`]; else the
/// look ends at the first poll).
fn look(p: &Program, all: bool) -> (LoopKind, Vec<(usize, usize)>) {
    let (mut out, mut sites) = (LoopKind::None, Vec::new());
    for (latch, head) in back_edges(p) {
        let (kind, polled) = loop_kind(p, head, latch, all);
        out = out.max(kind);
        sites.extend(polled);
        if out == LoopKind::Poll && !all {
            return (out, sites);
        }
    }
    (out, sites)
}

/// The branches that close a loop: to a block that stands before the
/// branching one on every way from the entry (its loop's head), as
/// `(latch, head)`. A compiler-rotated loop is entered past its first block
/// and branches back to that block from later in the code: its head is where
/// it is entered (the IR gives every loop one entry), so the branch that
/// closes it may go forward in the code, and the one back is no loop's.
fn back_edges(p: &Program) -> Vec<(usize, usize)> {
    let order = crate::ir::reverse_postorder(&p.blocks);
    let mut index = vec![usize::MAX; p.blocks.len()];
    for (n, &b) in order.iter().enumerate() {
        index[b] = n;
    }
    let idom = crate::ir::idoms(&p.blocks, &order, &index);
    let mut out = Vec::new();
    for &b in &order {
        for s in p.blocks[b].exit.successors() {
            if index.get(s).is_none_or(|&i| i == usize::MAX || i > index[b]) {
                continue;
            }
            // `s` dominates `b`: climb `b`'s dominators to it
            let mut d = b;
            while d != s && idom[d] != d && idom[d] != usize::MAX {
                d = idom[d];
            }
            if d == s {
                out.push((b, s));
            }
        }
    }
    out
}

/// How an instruction touches memory ([`kind`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Touch {
    None,
    /// Reads constants (a scalar load without GLC): a gather at most.
    Constant,
    /// Reads memory others may change.
    Read,
    /// An atomic: reads and changes memory.
    Atomic,
    Store,
}

fn touch(name: &str, fields: &Fields) -> Touch {
    let vector_load = ["buffer_load", "tbuffer_load", "global_load", "flat_load", "image_load", "image_sample", "image_gather"];
    let store = ["buffer_store", "tbuffer_store", "global_store", "flat_store", "image_store"];
    if name.contains("_atomic") {
        Touch::Atomic
    } else if store.iter().any(|p| name.starts_with(p)) {
        Touch::Store
    } else if vector_load.iter().any(|p| name.starts_with(p)) {
        Touch::Read
    } else if name.starts_with("s_load") || name.starts_with("s_buffer_load") {
        match fields {
            Fields::Smem { cache, .. } if cache.glc => Touch::Read,
            _ => Touch::Constant,
        }
    } else {
        Touch::None
    }
}

/// The registers an instruction's memory address is made of (descriptor,
/// offsets, coordinates), not the data it reads or writes.
fn address_regs(fields: &Fields) -> Vec<Reg> {
    let mut out = Vec::new();
    let mut add = |op: &Operand| match *op {
        Operand::Scalar { code, dwords } => {
            if code != crate::gfx10::NULL {
                out.extend((0..dwords).map(|i| Reg::S(code.wrapping_add(i))));
            }
        }
        Operand::Vector { reg, dwords } => out.extend((0..dwords).map(|i| Reg::V(reg.wrapping_add(i)))),
        _ => {}
    };
    match fields {
        Fields::Buffer { addr, rsrc, soffset, offen, idxen, .. } => {
            if *offen || *idxen {
                add(addr);
            }
            add(rsrc);
            add(soffset);
        }
        Fields::Image { addr, rsrc, .. } => {
            addr.iter().for_each(&mut add);
            add(rsrc);
        }
        Fields::Flat { addr, saddr, .. } => {
            addr.iter().chain(saddr).for_each(&mut add);
        }
        Fields::Smem { base, soffset, .. } => {
            add(base);
            add(soffset);
        }
        _ => {}
    }
    out
}

/// Whether `i` makes its results from any of `values`. A vector
/// instruction's EXEC is left out: lanes it leaves alone keep their value,
/// which says nothing of what the enabled ones compute.
fn made_from(i: &crate::ir::Inst, values: &HashSet<Value>) -> bool {
    let vector = !i.name().starts_with("s_");
    i.reads.iter().any(|(r, v)| !(vector && matches!(r, Reg::S(c) if *c == EXEC || *c == EXEC + 1)) && values.contains(v))
}

/// The registers of the data an atomic writes (its value and, for a compare
/// and swap, what it compares with).
fn data_regs(fields: &Fields) -> Vec<Reg> {
    let mut out = Vec::new();
    let op = match fields {
        Fields::Buffer { data, .. } | Fields::Flat { data, .. } => *data,
        Fields::Image { data, .. } => Some(*data),
        _ => None,
    };
    match op {
        Some(Operand::Scalar { code, dwords }) => out.extend((0..dwords).map(|i| Reg::S(code.wrapping_add(i)))),
        Some(Operand::Vector { reg, dwords }) => out.extend((0..dwords).map(|i| Reg::V(reg.wrapping_add(i)))),
        _ => {}
    }
    out
}

/// The blocks of the natural loop of the branch from `latch` back to
/// `head`: `head` and those that reach `latch` without passing it. `None`
/// when the entry reaches `latch` without passing `head` (no loop's close:
/// [`back_edges`] gives none such).
fn body(p: &Program, head: usize, latch: usize) -> Option<HashSet<usize>> {
    let mut body = HashSet::from([head]);
    let mut todo = vec![latch];
    while let Some(b) = todo.pop() {
        if b == 0 && head != 0 {
            return None;
        }
        if body.insert(b)
            && let Some(block) = p.blocks.get(b)
        {
            todo.extend(block.preds.iter().copied());
        }
    }
    Some(body)
}

/// The kind of the loop of the branch from `latch` back to `head`, and for
/// a poll with `sites` the reads it waits on.
fn loop_kind(p: &Program, head: usize, latch: usize, sites: bool) -> (LoopKind, Vec<(usize, usize)>) {
    // (No loop's close: a loop, never a poll or a gather.)
    let Some(body) = body(p, head, latch) else {
        return (LoopKind::Loop, Vec::new());
    };
    let mut order: Vec<usize> = body.iter().copied().collect();
    order.sort_by_key(|&b| (p.blocks[b].offset, b));
    let insts = || order.iter().flat_map(|&b| p.blocks[b].insts.iter().enumerate().map(move |(n, i)| ((b, n), i)));

    // Values the loop changes: its blocks' phis, what memory gives, and
    // everything made from them (to a fixed point: a block may use a value
    // made later in the code, round the loop).
    let mut varies: HashSet<Value> = order.iter().flat_map(|&b| p.blocks[b].phis.iter().map(|f| f.value)).collect();
    loop {
        let before = varies.len();
        for (_, i) in insts() {
            let loaded = !matches!(touch(i.name(), &i.fields), Touch::None);
            if loaded || made_from(i, &varies) {
                varies.extend(i.writes.iter().map(|w| w.1));
            }
        }
        if varies.len() == before {
            break;
        }
    }

    let (mut reads, mut stores) = (false, false);
    // The reads at an address the loop does not change, and their values.
    let mut reads_at: Vec<((usize, usize), Vec<Value>)> = Vec::new();
    for (site, i) in insts() {
        let t = touch(i.name(), &i.fields);
        let still = || address_regs(&i.fields).iter().all(|&r| i.read(r).is_none_or(|v| !varies.contains(&v)));
        match t {
            Touch::None => {}
            Touch::Constant => reads = true,
            Touch::Store => stores = true,
            Touch::Read => {
                reads = true;
                if still() {
                    reads_at.push((site, i.writes.iter().map(|w| w.1).collect()));
                }
            }
            Touch::Atomic => {
                // An atomic that writes the same at the same place each round
                // waits for others; one that writes what the loop made (a
                // compare and swap of a value read just before, retried when
                // another lane came first) changes memory itself: a store. (A
                // register an atomic returns into is written in the loop, so
                // a lock's compare and swap is mostly a store here too: the
                // look errs towards fewer polls.)
                reads = true;
                let same = data_regs(&i.fields).iter().all(|&r| i.read(r).is_none_or(|v| !varies.contains(&v)));
                if still() && same {
                    reads_at.push((site, i.writes.iter().map(|w| w.1).collect()));
                } else {
                    stores = true;
                }
            }
        }
    }
    if !reads || stores {
        return (LoopKind::Loop, Vec::new());
    }
    // What the reads at a fixed address decide, through everything made
    // from them, phis too: all of them at once, then (for their sites) each
    // alone.
    let all: HashSet<Value> = reads_at.iter().flat_map(|(_, values)| values.iter().copied()).collect();
    if all.is_empty() || !decides(p, &order, &body, latch, all) {
        return (LoopKind::Reads, Vec::new());
    }
    if !sites {
        return (LoopKind::Poll, Vec::new());
    }
    let waited: Vec<(usize, usize)> = reads_at
        .into_iter()
        .filter(|(_, values)| decides(p, &order, &body, latch, values.iter().copied().collect()))
        .map(|(site, _)| site)
        .collect();
    if waited.is_empty() { (LoopKind::Reads, Vec::new()) } else { (LoopKind::Poll, waited) }
}

/// Whether values made from `from` decide a branch of the loop (`order`,
/// `body`, its `latch`) that leaves it or goes round.
fn decides(p: &Program, order: &[usize], body: &HashSet<usize>, latch: usize, mut from: HashSet<Value>) -> bool {
    loop {
        let before = from.len();
        for &b in order {
            for f in &p.blocks[b].phis {
                if f.args.iter().any(|a| from.contains(a)) {
                    from.insert(f.value);
                }
            }
            for i in &p.blocks[b].insts {
                if made_from(i, &from) {
                    from.extend(i.writes.iter().map(|w| w.1));
                }
            }
        }
        if from.len() == before {
            break;
        }
    }
    // A branch of the loop that leaves it or goes round, on a polled value:
    // its condition (SCC, VCC, EXEC) is the last instruction's reads.
    order.iter().any(|&b| {
        let block = &p.blocks[b];
        let next = block.exit.successors();
        let leaves = next.iter().any(|n| !body.contains(n));
        (next.len() > 1 && (leaves || b == latch))
            && block.insts.last().is_some_and(|i| {
                i.name().starts_with("s_cbranch") && i.reads.iter().any(|(_, v)| from.contains(v))
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENDPGM: u32 = 0xBF81_0000;

    fn kind_of(words: &[u32]) -> LoopKind {
        let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        kind(&crate::ir::build(&code, false, 32).expect("builds"))
    }

    /// Waits until the dword at byte 0 of the buffer in s[20:23] is not 0:
    /// the same address each round, and the way out decided by what it
    /// read.
    const POLL: &[u32] = &[
        0xBE82_0300, // s_mov_b32 s2, s0
        0xE030_4000, // buffer_load_dword v1, off, s[20:23], 0 glc
        0x8005_0100,
        0xBF8C_3F70, // s_waitcnt vmcnt(0)
        0x7D84_0280, // v_cmp_eq_u32 vcc, 0, v1
        0xBF87_FFFB, // s_cbranch_vccnz (back to the load)
    ];

    /// Sums 16 dwords of the buffer in s[20:23]: the address moves with the
    /// loop's count, and the count alone decides the way out.
    const GATHER: &[u32] = &[
        0x7E04_0280, // v_mov_b32 v2, 0
        0xE030_1000, // buffer_load_dword v1, v2, s[20:23], 0 offen
        0x8005_0102,
        0xBF8C_3F70, // s_waitcnt vmcnt(0)
        0x4A04_0484, // v_add_nc_u32 v2, 4, v2
        0x7D88_04C0, // v_cmp_gt_u32 vcc, 64, v2
        0xBF87_FFFA, // s_cbranch_vccnz (back to the load)
    ];

    /// A rotated loop: entered past its first block, closed by the fall
    /// from that block into the entry, with a branch back in the code to the
    /// first block. The read before the loop is no part of it: a loop, not a
    /// poll (taking the branch back in the code for the loop's close took the
    /// way in, read and all, for its body).
    #[test]
    fn a_rotated_loop_is_closed_where_it_is_entered() {
        let words = [
            0xE030_4000, // buffer_load_dword v1, off, s[20:23], 0 glc
            0x8005_0100,
            0xBF8C_3F70, // s_waitcnt vmcnt(0)
            0xBE84_0380, // s_mov_b32 s4, 0
            0xBF82_0001, // s_branch (into the loop, past its first block)
            0x8104_8104, // s_add_i32 s4, s4, 1
            0x7D84_0280, // v_cmp_eq_u32 vcc, 0, v1
            0xBF87_FFFD, // s_cbranch_vccnz (back to the add)
            ENDPGM,
        ];
        assert_eq!(kind_of(&words), LoopKind::Loop);
    }

    /// Walks a structure: a node test each round, 64 rounds counted in s2.
    const WALK: &[u32] = &[
        0xBE82_0380, // s_mov_b32 s2, 0
        // image_bvh_intersect_ray v[13:16], [v1, v3 .. v12], s[8:11]
        0xF198_9F07,
        0x0002_0D01,
        0x0605_0403,
        0x0A09_0807,
        0x0000_0C0B,
        0xBF8C_3F70, // s_waitcnt vmcnt(0)
        0x8002_8102, // s_add_u32 s2, s2, 1
        0xBF0A_C002, // s_cmp_lt_u32 s2, 64
        0xBF85_FFF7, // s_cbranch_scc1 (back to the node test)
    ];

    #[test]
    fn a_loop_that_tests_structure_nodes_is_a_walk() {
        let heads = |words: &[u32]| {
            let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            walk_heads(&crate::ir::build(&code, false, 32).expect("builds")).len()
        };
        assert_eq!(heads(&[WALK, &[ENDPGM]].concat()), 1);
        assert_eq!(heads(&[POLL, &[ENDPGM]].concat()), 0);
        assert_eq!(heads(&[GATHER, &[ENDPGM]].concat()), 0);
    }

    #[test]
    fn a_loop_that_waits_on_one_address_is_a_poll() {
        assert_eq!(kind_of(&[POLL, &[ENDPGM]].concat()), LoopKind::Poll);
        let code: Vec<u8> = [POLL, &[ENDPGM]].concat().iter().flat_map(|w| w.to_le_bytes()).collect();
        let p = crate::ir::build(&code, false, 32).unwrap();
        let sites = polled_reads(&p);
        assert_eq!(sites.len(), 1);
        assert_eq!(p.blocks[sites[0].0].insts[sites[0].1].name(), "buffer_load_dword");
        // Without GLC the same loop still waits on memory.
        let mut plain = POLL.to_vec();
        plain[1] = 0xE030_0000;
        assert_eq!(kind_of(&[&plain[..], &[ENDPGM]].concat()), LoopKind::Poll);
    }

    #[test]
    fn a_loop_whose_addresses_move_is_a_gather() {
        assert_eq!(kind_of(&[GATHER, &[ENDPGM]].concat()), LoopKind::Reads);
        // A search: the way out is decided by what it read, but at an
        // address that moves (v2), so it waits on no one.
        let mut search = GATHER.to_vec();
        search[5] = 0x7D84_0280; // v_cmp_eq_u32 vcc, 0, v1
        assert_eq!(kind_of(&[&search[..], &[ENDPGM]].concat()), LoopKind::Reads);
    }

    /// The loops that may wait on memory: a poll, a search decided by what
    /// it reads at moving addresses; not a loop decided by its count.
    #[test]
    fn loops_decided_by_what_they_read_may_wait() {
        let heads = |words: &[u32]| {
            let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            waiting_heads(&crate::ir::build(&code, false, 32).expect("builds")).len()
        };
        assert_eq!(heads(&[POLL, &[ENDPGM]].concat()), 1);
        assert_eq!(heads(&[GATHER, &[ENDPGM]].concat()), 0);
        let mut search = GATHER.to_vec();
        search[5] = 0x7D84_0280; // v_cmp_eq_u32 vcc, 0, v1
        assert_eq!(heads(&[&search[..], &[ENDPGM]].concat()), 1);
        // of them, the poll alone is a poll
        let polls = |words: &[u32]| {
            let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            poll_heads(&crate::ir::build(&code, false, 32).expect("builds")).len()
        };
        assert_eq!(polls(&[POLL, &[ENDPGM]].concat()), 1);
        assert_eq!(polls(&[&search[..], &[ENDPGM]].concat()), 0);
    }

    /// A compare and swap retried until no one came first changes memory
    /// itself: a loop, not a poll, though it reads one address and leaves on
    /// what came back.
    #[test]
    fn a_retried_update_is_no_poll() {
        let words = [
            0xBE82_0300, // s_mov_b32 s2, s0
            0xE030_4000, // buffer_load_dword v5, off, s[20:23], 0 glc
            0x8005_0500,
            0xBF8C_3F70, // s_waitcnt vmcnt(0)
            0x4A08_0A81, // v_add_nc_u32 v4, 1, v5
            0xE0C4_4000, // buffer_atomic_cmpswap v[4:5], off, s[20:23], 0 glc
            0x8005_0400,
            0xBF8C_3F70, // s_waitcnt vmcnt(0)
            0x7D8A_0B04, // v_cmp_ne_u32 vcc, v4, v5
            0xBF87_FFF7, // s_cbranch_vccnz (back to the load)
            ENDPGM,
        ];
        assert_eq!(kind_of(&words), LoopKind::Loop);
    }

    #[test]
    fn a_loop_that_stores_or_reads_nothing_is_a_plain_loop() {
        // the poll with a store of what it read in the loop
        let mut stores = POLL[..5].to_vec();
        stores.extend([
            0xE070_0004, // buffer_store_dword v1, off, s[20:23], 0 offset:4
            0x8005_0100,
            0xBF87_FFF9, // s_cbranch_vccnz (back to the load)
            ENDPGM,
        ]);
        assert_eq!(kind_of(&stores), LoopKind::Loop);
        let count = [
            0x7E04_0280, // v_mov_b32 v2, 0
            0x4A04_0484, // v_add_nc_u32 v2, 4, v2
            0x7D88_04C0, // v_cmp_gt_u32 vcc, 64, v2
            0xBF87_FFFD, // s_cbranch_vccnz (back to the add)
            ENDPGM,
        ];
        assert_eq!(kind_of(&count), LoopKind::Loop);
        assert_eq!(kind_of(&[0x7E04_0280, ENDPGM]), LoopKind::None);
    }
}
