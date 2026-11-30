//! End-to-end tests of what a program tells about a view by how it uses it:
//! descriptors read for sizes (the dwords of a view no instruction uses) and
//! counters, lowered to DXIL, validated by `dxil.dll` when present, and run
//! on the host GPU and WARP.

use super::host::{Stride, View};
use super::waterfall_tests::{run, run_all, run_groups};
use super::{HostShader, lower, validator};
use crate::native::{
    ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource,
};
use crate::{ShaderError, io, ir, resource, structure};

/// Lowers a wave32 compute program of one thread with the table of views at
/// s0 and the view heap at s1; `srv`: the dwords and the stride of the used
/// resource at the table's first entry (the third is a raw UAV).
fn build(words: &[u32], srv: (u8, u32)) -> Result<HostShader, ShaderError> {
    build_with(words, srv, 2 << 1)
}

/// [`build`] with the program's `COMPUTE_PGM_RSRC2` (system SGPRs after s1).
fn build_with(words: &[u32], srv: (u8, u32), rsrc2: u32) -> Result<HostShader, ShaderError> {
    let param = |root, user_data| RootParam {
        root,
        table_offset_dwords: 0,
        sgprs: 1,
        base_register: 0,
        user_data,
        slot: 0,
    };
    let range = |kind, table_offset_dwords, dwords, stride| UsedResource {
        kind,
        root: RootType::Table,
        table_offset_dwords,
        lower_bound: 0,
        stride,
        dwords,
        user_data: 0,
        slot: 0,
    };
    let native = NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 32,
        layout: vec![param(RootType::Table, 0), param(RootType::ResourceHeap, 1)],
        used: vec![
            range(ResourceType::Srv, 0, srv.0, srv.1),
            range(ResourceType::Uav, 16, 4, 0),
        ],
        io: StageIo::Cs(ComputeIo {
            rsrc2,
            threads: [1, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let p = ir::build(&native.code, native.wave64, native.vgprs)?;
    let st = structure::structure(&p)?;
    let res = resource::track(&p, &native.layout, native.stage, Some(&st))?;
    let io = io::raise(&p, &native)?;
    let lowered = lower::lower(&lower::Parts {
        native: &native,
        p: &p,
        st: &st,
        io: &io,
        res: &res,
        inputs: Vec::new(),
        outputs: Vec::new(),
        prims: Vec::new(),
        mesh_stride: 0,
    })?;
    let shader = HostShader {
        stage: HwStage::Cs,
        dxil: lowered.dxil,
        user_data: lowered.user_data,
        samplers: lowered.samplers,
        static_samplers: Vec::new(),
        root_cbvs: lowered.root_cbvs,
        root_srvs: lowered.root_srvs,
        root_uavs: lowered.root_uavs,
        root_indexed_views: Vec::new(),
    };
    if let Ok(mut v) = validator::Validator::load(validator::Validator::default_path().as_deref()) {
        v.validate(&mut shader.dxil.clone())
            .expect("DXIL validation failed");
    } else {
        eprintln!("no dxil.dll; validation skipped");
    }
    Ok(shader)
}

/// The table at s[2:3], its raw UAV's descriptor in s[20:23].
const TABLE: &[u32] = &[
    0xBE82_0300, // s_mov_b32 s2, s0
    0xBE83_0380, // s_mov_b32 s3, 0
    0xF408_0501, // s_load_dwordx4 s[20:23], s[2:3], 64
    0xFA00_0040,
];

/// Stores s4 and s5 at bytes 0 and 4 of the UAV.
const STORE: &[u32] = &[
    0x7E08_0204, // v_mov_b32 v4, s4
    0x7E0A_0205, // v_mov_b32 v5, s5
    0xE070_0000, // buffer_store_dword v4, off, s[20:23], 0
    0x8005_0400,
    0xE070_0004, // buffer_store_dword v5, off, s[20:23], 0 offset:4
    0x8005_0500,
    0xBF81_0000, // s_endpgm
];

/// `GetDimensions` of a texture as the console compiler expands it, from
/// the descriptor in s[8:15]: width in s4, height in s5, base level in s6.
const SIZES: &[u32] = &[
    0x9004_9E09, // s_lshr_b32 s4, s9, 30
    0x8F05_820A, // s_lshl_b32 s5, s10, 2
    0x8804_0504, // s_or_b32 s4, s4, s5
    0x8704_FF04, // s_and_b32 s4, s4, 0xffff
    0x0000_FFFF,
    0x9385_FF0A, // s_bfe_u32 s5, s10, 0x10000e
    0x0010_000E,
    0x9386_FF0B, // s_bfe_u32 s6, s11, 0x4000c
    0x0004_000C,
    0x8104_8104, // s_add_i32 s4, s4, 1
    0x8105_8105, // s_add_i32 s5, s5, 1
    0x9004_0604, // s_lshr_b32 s4, s4, s6
    0x9005_0605, // s_lshr_b32 s5, s5, s6
];

/// s_load_dwordx8 s[8:15], s[6:7], s12: entry 1 of the view heap.
const FROM_HEAP: &[u32] = &[
    0xBE86_0301, // s_mov_b32 s6, s1
    0xBE87_0380, // s_mov_b32 s7, 0
    0xBE8C_03A0, // s_mov_b32 s12, 32
    0xF40C_0203,
    0x1800_0000,
];

/// `s_load_dwordx4 s[8:11], s[2:3], 0`, then the record count in s4 and 0
/// in s5.
const COUNT: &[u32] = &[
    0xF408_0201,
    0xFA00_0000,
    0xBE84_030A, // s_mov_b32 s4, s10
    0xBE85_0380, // s_mov_b32 s5, 0
];

/// A puddle pass of the title picks three textures from the view heap,
/// reads the first one's size and samples the other two.
#[test]
fn the_size_of_a_heap_texture_nothing_reads() {
    let words = [TABLE, FROM_HEAP, SIZES, STORE].concat();
    let shader = build(&words, (8, 0)).expect("translates");
    let (one, texels) = ([[0.0; 4]; 1], [[0.0; 4]; 15]);
    let views = [
        View::Texture(1, 1, &one),
        View::Texture(5, 3, &texels),
        View::RawUav(2),
    ];
    for (label, got) in run(&shader, &views) {
        assert_eq!(got[..2], [5, 3], "{label}");
    }
}

/// Without the height nothing tells a 2D texture from the others: taken for
/// one, as most are. A volume's depth or an array's layers are no 2D
/// texture's.
#[test]
fn sizes_of_a_volume_or_an_array_stay_untranslated() {
    let width = [
        0x9004_9E09, // s_lshr_b32 s4, s9, 30
        0x8F05_820A, // s_lshl_b32 s5, s10, 2
        0x8804_0504, // s_or_b32 s4, s4, s5
    ];
    let words = [TABLE, FROM_HEAP, &width, STORE].concat();
    assert!(build(&words, (8, 0)).is_ok());
    let depth = [
        0x8805_0C05, // s_or_b32 s5, s5, s12
    ];
    let words = [TABLE, FROM_HEAP, SIZES, &depth, STORE].concat();
    assert!(build(&words, (8, 0)).is_err());
}

/// A simulation step runs only while a structured buffer is bound:
/// it tests the record count of a view it never reads.
#[test]
fn the_record_count_of_a_structured_buffer_nothing_reads() {
    let words = [TABLE, COUNT, STORE].concat();
    let shader = build(&words, (4, 16)).expect("translates");
    let (data, texel) = ([0u32; 12], [[0.0; 4]; 1]);
    // The runtime makes structured views raw.
    let views = [
        View::Buffer {
            data: &data,
            stride: Stride::Raw,
        },
        View::Texture(1, 1, &texel),
        View::RawUav(2),
    ];
    for (label, got) in run(&shader, &views) {
        assert_eq!(got[..2], [3, 0], "{label}");
    }
    // A stride of 4 or less may be a typed view's component count.
    assert!(build(&words, (4, 4)).is_err());
    assert!(build(&words, (4, 0)).is_err());
}

/// As [`the_record_count_of_a_structured_buffer_nothing_reads`], of one the
/// program also reads by index.
#[test]
fn the_record_count_of_a_structured_buffer_read_by_index() {
    let load = [
        0x7E06_0280, // v_mov_b32 v3, 0
        0xE030_2000, // buffer_load_dword v5, v3, s[8:11], 0 idxen
        0x8002_0503,
        0x7E0A_0505, // v_readfirstlane_b32 s5, v5
    ];
    let words = [TABLE, COUNT, &load, STORE].concat();
    let shader = build(&words, (4, 16)).expect("translates");
    let (mut data, texel) = ([0u32; 12], [[0.0; 4]; 1]);
    data[0] = 77;
    let views = [
        View::Buffer {
            data: &data,
            stride: Stride::Raw,
        },
        View::Texture(1, 1, &texel),
        View::RawUav(2),
    ];
    for (label, got) in run(&shader, &views) {
        assert_eq!(got[..2], [3, 77], "{label}");
    }
}

/// An upscaler counts its groups in a texture with atomics and sets the
/// counter back with a store of one channel, 16 bits wide.
#[test]
fn a_counter_texture_is_set_by_a_store_of_one_channel() {
    let program = |store: [u32; 2], value: u32| {
        let words = [
            0xF40C_0201u32, // s_load_dwordx8 s[8:15], s[2:3], 0
            0xFA00_0000,
            0x7E00_0280, // v_mov_b32 v0, 0
            0x7E02_0280, // v_mov_b32 v1, 0
            0x7E04_0283, // v_mov_b32 v2, 3
            0xF044_3108, // image_atomic_add v2, v[0:1], s[8:15] dmask:0x1 2D glc
            0x0002_0200,
            value, // v_mov_b32 v3, ..
            store[0],
            store[1],
            0x7E08_0281, // v_mov_b32 v4, 1
            0xF044_3108, // image_atomic_add v4, v[0:1], s[8:15] dmask:0x1 2D glc
            0x0002_0400,
            0xBE84_0380, // s_mov_b32 s4, 0
            0xBE85_0380, // s_mov_b32 s5, 0
        ];
        build(&[TABLE, &words, STORE].concat(), (8, 0))
    };
    // image_store v3, v[0:1], s[8:15] dmask:0x1 2D, with and without d16
    for store in [[0xF020_1108, 0x0002_0300], [0xF020_1108, 0x8002_0300]] {
        let shader = program(store, 0x7E06_0289).expect("translates"); // v3 = 9
        let texel = [[0.0; 4]; 1];
        let views = [
            View::UintTextureUav(1, 1),
            View::Texture(1, 1, &texel),
            View::RawUav(2),
        ];
        for (label, got) in run(&shader, &views) {
            assert_eq!(got[0], 10, "{label}");
        }
    }
    // Sixteen bits of a number only the card knows may be signed.
    assert!(program([0xF020_1108, 0x8002_0300], 0x7E06_0302).is_err()); // v3 = v2
    // A store of two channels says nothing about the view.
    assert!(program([0xF020_1308, 0x0002_0300], 0x7E06_0289).is_err());
}

/// A load past the wave's cache (GLC) of a buffer other groups write: its
/// view is globally coherent on the host, as is every access to it.
#[test]
fn a_buffer_loaded_past_the_cache_is_coherent() {
    let program = |load: u32| {
        let words = [
            0x7E04_028Bu32, // v_mov_b32 v2, 11
            0xE070_0008,    // buffer_store_dword v2, off, s[20:23], 0 offset:8
            0x8005_0200,
            load, // buffer_load_dword v3, off, s[20:23], 0 offset:8
            0x8005_0300,
            0x7E08_0503, // v_readfirstlane_b32 s4, v3
            0xBE85_0380, // s_mov_b32 s5, 0
        ];
        build(&[TABLE, &words, STORE].concat(), (8, 0)).expect("translates")
    };
    let (plain, coherent) = (program(0xE030_0008), program(0xE030_C008));
    // the annotations of the store's and the load's handles
    assert_ne!(plain.dxil, coherent.dxil);
    let texel = [[0.0; 4]; 1];
    let views = [
        View::Texture(1, 1, &texel),
        View::Texture(1, 1, &texel),
        View::RawUav(3),
    ];
    for shader in [&plain, &coherent] {
        for (label, got) in run(shader, &views) {
            assert_eq!(got[..3], [11, 0, 11], "{label}");
        }
    }
}

/// Producers and consumers polling memory: each of two groups stores 11 at
/// its own flag (bytes 8 and 12), then waits until it reads 11 at the other
/// group's (a load without GLC, the way out decided by what it read) and
/// stores the rounds it took and what it read (bytes 16 and 20 for group 0,
/// 24 and 28 for group 1). The polled load is globally coherent on the host
/// as one past the cache is (`VICTORY_POLL_COHERENT`), so a poll ends when
/// the other group's store arrives. Groups need not run side by side (WARP
/// may run one after the other): a group that polls before the other one
/// has run leaves at the loop limit and stores nothing, so the test asks
/// that a group read the other's store well inside the limit, and that no
/// group stored anything else.
#[test]
fn a_poll_of_another_groups_store_ends_when_the_store_arrives() {
    let program = |load: u32, round: u32| {
        let mut words = vec![0xBE98_0302u32]; // s_mov_b32 s24, s2 (the group)
        words.extend_from_slice(TABLE);
        words.extend([
            0x8F1A_8218, // s_lshl_b32 s26, s24, 2 (its flag)
            0x809B_1A84, // s_sub_u32 s27, 4, s26 (the other group's)
            0x8F1C_8318, // s_lshl_b32 s28, s24, 3 (its results)
            0x7E04_028B, // v_mov_b32 v2, 11
            0xE070_0008, // buffer_store_dword v2, off, s[20:23], s26 offset:8
            0x1A05_0200,
            0xBE84_0380, // s_mov_b32 s4, 0
            0x8104_8104, // s_add_i32 s4, s4, 1
            load,        // buffer_load_dword v3, off, s[20:23], s27 offset:8
            0x1B05_0300,
            0xBF8C_3F70, // s_waitcnt vmcnt(0)
            0x7D84_0680, // v_cmp_eq_u32 vcc, 0, v3
            round,       // s_cbranch_vccnz (back to the add), or s_nop
            0x7E0A_0503, // v_readfirstlane_b32 s5, v3
            0x7E08_0204, // v_mov_b32 v4, s4
            0x7E0A_0205, // v_mov_b32 v5, s5
            0xE070_0010, // buffer_store_dword v4, off, s[20:23], s28 offset:16
            0x1C05_0400,
            0xE070_0014, // buffer_store_dword v5, off, s[20:23], s28 offset:20
            0x1C05_0500,
            0xBF81_0000, // s_endpgm
        ]);
        // the group id x in s2, after the two user SGPRs
        build_with(&words, (8, 0), (2 << 1) | (1 << 7)).expect("translates")
    };
    const ROUND: u32 = 0xBF87_FFFA;
    const NOP: u32 = 0xBF80_0000;
    // The poll's load is coherent with or without GLC; without the round
    // (no poll) only the load past the cache is.
    let coherent = |load, round| {
        let shader = program(load, round);
        (shader, lower::COHERENT_LOADS.get())
    };
    let (plain, n) = coherent(0xE030_0008, ROUND);
    assert_eq!(n, 1, "a polled load is coherent as one past the cache");
    assert_eq!(coherent(0xE030_4008, ROUND).1, 1);
    assert_eq!(coherent(0xE030_0008, NOP).1, 0);
    assert_eq!(coherent(0xE030_4008, NOP).1, 1);
    let texel = [[0.0; 4]; 1];
    let views = [View::Texture(1, 1, &texel), View::Texture(1, 1, &texel), View::RawUav(8)];
    for (label, got) in run_groups(&plain, &views, [2, 1, 1]) {
        assert_eq!(got[2..4], [11, 11], "{label}: both groups stored their flags");
        let mut seen = 0;
        for g in 0..2 {
            let (rounds, read) = (got[4 + 2 * g], got[5 + 2 * g]);
            match read {
                // left at the loop limit: nothing stored
                0 => assert_eq!(rounds, 0, "{label}: group {g}"),
                11 => {
                    // A poll runs to the poll limit, not the 4,096 of other
                    // loops: on a card busy with other work the store can take
                    // more than 4,096 rounds to arrive.
                    let most = super::poll_loop_limit().unwrap_or(1 << 12);
                    assert!((1..most).contains(&rounds), "{label}: group {g} took {rounds} rounds");
                    seen += 1;
                }
                other => panic!("{label}: group {g} read {other}"),
            }
        }
        assert!(seen > 0, "{label}: no group's poll saw the other's store");
    }
}

/// The loop limit by the loop's kind, and the count of cut lanes. A poll
/// (here of a flag no one sets) runs to the poll loops' limit
/// (`VICTORY_POLL_LOOP_LIMIT`, 65,536 rounds), a loop decided by its count
/// alone to the compute loops' 4,096, and a loop that stores and waits on
/// what it reads to the poll loops' limit only with
/// `VICTORY_POLL_LOOP_SCOPE=reads`. A lane cut leaves by the loop's way out:
/// each program stores the rounds there were (at byte 0, after the loop or,
/// for the one that stores, in it), and the cut lane counts itself once at
/// its program's dword of the buffer of cut loops.
#[test]
fn a_poll_loop_has_its_own_limit_and_cut_lanes_are_counted() {
    let program = |body: &[u32]| {
        let mut words = TABLE.to_vec();
        words.push(0xBE84_0380); // s_mov_b32 s4, 0
        words.push(0x8104_8104); // s_add_i32 s4, s4, 1
        words.extend_from_slice(body);
        words.extend([
            0x7E08_0204, // v_mov_b32 v4, s4
            0xE070_0000, // buffer_store_dword v4, off, s[20:23], 0
            0x8005_0400,
            0xBF81_0000, // s_endpgm
        ]);
        let shader = build(&words, (8, 0)).expect("translates");
        let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        (shader, super::loop_cut_slot(&code) as usize)
    };
    const FLAG: [u32; 4] = [
        0xE030_4008, // buffer_load_dword v3, off, s[20:23], 0 offset:8 glc
        0x8005_0300,
        0xBF8C_3F70, // s_waitcnt vmcnt(0)
        0x7D84_0680, // v_cmp_eq_u32 vcc, 0, v3
    ];
    let poll = program(&[&FLAG[..], &[0xBF87_FFFA]].concat()); // s_cbranch_vccnz (back to the add)
    let counted = program(&[
        0xBF07_FF04, // s_cmp_lg_u32 s4, 0x7fffffff
        0x7FFF_FFFF,
        0xBF85_FFFC, // s_cbranch_scc1 (back to the add)
    ]);
    let stores = program(&[
        &[
            0x7E08_0204, // v_mov_b32 v4, s4
            0xE070_0000, // buffer_store_dword v4, off, s[20:23], 0
            0x8005_0400,
        ][..],
        &FLAG[..],
        &[0xBF87_FFF7], // s_cbranch_vccnz (back to the add)
    ]
    .concat());
    let polls = super::poll_loop_limit().unwrap_or(1 << 12);
    let reads = if super::poll_loop_scope_reads() { polls } else { 1 << 12 };
    let texel = [[0.0; 4]; 1];
    let views = [View::Texture(1, 1, &texel), View::Texture(1, 1, &texel), View::RawUav(3)];
    for ((shader, slot), limit) in [(poll, polls), (counted, 1 << 12), (stores, reads)] {
        // (`VICTORY_LOOP_CUTS=0`: no count)
        let counts = super::loop_cuts();
        assert_eq!(shader.root_uavs.contains(&super::SLOT_LOOP_CUTS), counts, "the program counts its cut lanes");
        for (label, got) in run_all(&shader, &views, [1, 1, 1]) {
            let rounds = got[0][0];
            assert!(rounds == limit || rounds + 1 == limit, "{label}: {rounds} rounds, the limit {limit}");
            if counts {
                let cuts = got.last().expect("the buffer of cut loops");
                assert_eq!(cuts[slot], 1, "{label}: one lane cut");
                let counts = &cuts[..super::LOOP_CUTS as usize];
                assert_eq!(counts.iter().map(|&n| u64::from(n)).sum::<u64>(), 1, "{label}");
                // The loop it was cut in: its head, the add after the table's words and the move.
                if super::loop_cut_heads() {
                    let head = 4 * (TABLE.len() as u32 + 1);
                    assert_eq!(cuts[(super::LOOP_CUTS as usize) + slot], head + 1, "{label}: the loop noted");
                }
            }
        }
    }
}

/// The host's bail word (`VICTORY_CARD_BAIL`): a poll of a flag no one sets,
/// which runs to the poll loops' limit with the word down, leaves after
/// [`super::BAIL_ROUNDS`] rounds with it up, and its cut lane is counted as
/// before. (With `VICTORY_CARD_BAIL=0` or `VICTORY_LOOP_CUTS=0` the program
/// reads no word and runs to its limit either way.)
#[test]
fn a_raised_bail_word_holds_a_poll_to_a_few_rounds() {
    let mut words = TABLE.to_vec();
    words.extend([
        0xBE84_0380, // s_mov_b32 s4, 0
        0x8104_8104, // s_add_i32 s4, s4, 1
        0xE030_4008, // buffer_load_dword v3, off, s[20:23], 0 offset:8 glc
        0x8005_0300,
        0xBF8C_3F70, // s_waitcnt vmcnt(0)
        0x7D84_0680, // v_cmp_eq_u32 vcc, 0, v3
        0xBF87_FFFA, // s_cbranch_vccnz (back to the add)
        0x7E08_0204, // v_mov_b32 v4, s4
        0xE070_0000, // buffer_store_dword v4, off, s[20:23], 0
        0x8005_0400,
        0xBF81_0000, // s_endpgm
    ]);
    let shader = build(&words, (8, 0)).expect("translates");
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let slot = super::loop_cut_slot(&code) as usize;
    let polls = super::poll_loop_limit().unwrap_or(1 << 12);
    let texel = [[0.0; 4]; 1];
    let views = [View::Texture(1, 1, &texel), View::Texture(1, 1, &texel), View::RawUav(3)];
    let bails = super::card_bail();
    for (up, limit) in [(0, polls), (1, if bails { super::BAIL_ROUNDS } else { polls })] {
        super::host::BAIL_IN_TESTS.set(up);
        let ran = run_all(&shader, &views, [1, 1, 1]);
        super::host::BAIL_IN_TESTS.set(0);
        for (label, got) in ran {
            let rounds = got[0][0];
            assert!(rounds == limit || rounds + 1 == limit, "{label}, word {up}: {rounds} rounds, the limit {limit}");
            if super::loop_cuts() {
                let cuts = got.last().expect("the buffer of cut loops");
                assert_eq!(cuts[slot], 1, "{label}, word {up}: one lane cut");
                assert_eq!(cuts[super::BAIL_WORD as usize], up, "{label}: the word is the host's, left as it was");
            }
        }
    }
}

/// A buffer picked from the view heap and read as raw bytes is read at the
/// host's raw twin of its slot, when the host keeps some; an index past the
/// title's slots reads the last twin, not a slot of something else.
#[test]
fn a_picked_buffer_is_read_at_its_raw_twin() {
    let program = |at: u32| {
        let words = [
            0xBE86_0301, // s_mov_b32 s6, s1
            0xBE87_0380, // s_mov_b32 s7, 0
            0xBE8C_03FF, // s_mov_b32 s12, at
            at,
            0xF408_0203, // s_load_dwordx4 s[8:11], s[6:7], s12
            0x1800_0000,
            0xE030_0004, // buffer_load_dword v5, off, s[8:11], 0 offset:4
            0x8002_0500,
            0x7E0A_0505, // v_readfirstlane_b32 s5, v5
            0xBE84_0380, // s_mov_b32 s4, 0
        ];
        [TABLE, &words, STORE].concat()
    };
    let (title, twin, last, texel) = ([1u32, 2, 3, 4], [5u32, 6, 7, 8], [9u32, 10, 11, 12], [[0.0; 4]; 1]);
    let raw = |data| View::Buffer { data, stride: Stride::Raw };
    // (The store goes through the table's third entry: its twin, too.)
    let views = |twins: bool| {
        let uav = |here: bool| if here { View::RawUav(2) } else { View::Texture(1, 1, &texel) };
        [
            View::Texture(1, 1, &texel),
            raw(&title),
            uav(!twins),
            View::Texture(1, 1, &texel),
            View::Texture(1, 1, &texel),
            raw(&twin),
            uav(twins),
            raw(&last),
        ]
    };
    for (first, at, expected) in [(0, 32, 2), (4, 32, 6), (4, 32 * 1000, 10)] {
        super::shader::RAW_VIEWS_HERE.set(Some(first));
        let shader = build(&program(at), (8, 0)).expect("translates");
        super::shader::RAW_VIEWS_HERE.set(None);
        for (label, got) in run(&shader, &views(first != 0)) {
            assert_eq!(got[..2], [0, expected], "{label}: twins from {first}, byte {at}");
        }
    }
}

/// A table's buffer read as raw bytes is read at its raw twin too.
#[test]
fn a_tables_raw_buffer_is_read_at_its_raw_twin() {
    let load = [
        0xF408_0201u32, // s_load_dwordx4 s[8:11], s[2:3], 0
        0xFA00_0000,
        0xE030_0004, // buffer_load_dword v5, off, s[8:11], 0 offset:4
        0x8002_0500,
        0x7E0A_0505, // v_readfirstlane_b32 s5, v5
        0xBE84_0380, // s_mov_b32 s4, 0
    ];
    let words = [TABLE, &load, STORE].concat();
    let (title, twin, texel) = ([1u32, 2, 3, 4], [5u32, 6, 7, 8], [[0.0; 4]; 1]);
    let raw = |data| View::Buffer { data, stride: Stride::Raw };
    super::shader::RAW_VIEWS_HERE.set(Some(4));
    let shader = build(&words, (4, 0)).expect("translates");
    super::shader::RAW_VIEWS_HERE.set(None);
    let other = || View::Texture(1, 1, &texel);
    let views = [raw(&title), other(), other(), other(), raw(&twin), other(), View::RawUav(2)];
    for (label, got) in run(&shader, &views) {
        assert_eq!(got[..2], [0, 6], "{label}");
    }
}
