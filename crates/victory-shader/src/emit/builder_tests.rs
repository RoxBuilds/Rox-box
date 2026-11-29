//! Programs shaped as a console ray-tracing structure builder's, end to end:
//! a compute program whose root parameters are in a spilled user-data table
//! (`crate::spill`), through the whole translation (the spilled loads
//! rewritten, structurisation, resources, lowering), validated by `dxil.dll`
//! when present, and run on the host GPU and WARP of 32-lane waves where it
//! can run without a host that keeps title memory.
//!
//! - The table's root constants reach the program as the host binds root
//!   arguments (by root slot and dword), and a descriptor table named in the
//!   spilled table is the one the program stores through: checked dword for
//!   dword on the card.
//! - A store through a 40-bit address made of two spilled root constants (the
//!   builder's way of writing its nodes) lowers to a store through the host's
//!   directory of title memory: checked to translate, validate and make a
//!   pipeline on the card.

use super::host::{Dispatch, Host, Root, Stride, View};
use super::intersect_tests::build_compute_shader_from;
use crate::native::{ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource};
use crate::{gfx10, spill};

/// Threads of the one group.
const THREADS: u32 = 32;

/// What a thread stores: the four root constants the spilled table holds.
const CONSTANTS: [u32; 4] = [0x1234_5678, 0x9abc_def0, 7, 0xffff_0001];

/// A root parameter of the layout.
fn param(root: RootType, user_data: u8, sgprs: u32, slot: u8) -> RootParam {
    RootParam {
        root,
        table_offset_dwords: 0,
        sgprs,
        base_register: 0,
        user_data,
        slot,
    }
}

/// A compute program of 32-lane waves with two user SGPRs (the spilled
/// table's address) and `layout` past them.
fn native(words: &[u32], layout: Vec<RootParam>, used: Vec<UsedResource>) -> NativeProgram {
    NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 24,
        layout,
        used,
        io: StageIo::Cs(ComputeIo {
            rsrc2: 2 << 1,
            threads: [THREADS, 1, 1],
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// The spilled table: a descriptor table at user-data index 16 (root slot
/// 0), four root constants at 20-23 (root slot 1). Each thread stores the
/// four constants to the table's unordered access view at 16 bytes a
/// thread.
fn table_program() -> NativeProgram {
    let words = [
        0x8703_FF01,
        0x0000_00FF, // s_and_b32 s3, s1, 0xff
        0xBE82_0300, // s_mov_b32 s2, s0
        0xF400_0101,
        0xFA00_0000, // s_load_dword s4, s[2:3], 0x0 (index 16: the descriptor table)
        0xF408_0201,
        0xFA00_0010, // s_load_dwordx4 s[8:11], s[2:3], 0x10 (indices 20-23: the constants)
        0xBE85_0380, // s_mov_b32 s5, 0
        0xF408_0302,
        0xFA00_0020, // s_load_dwordx4 s[12:15], s[4:5], 0x20 (the view)
        0xBF8C_0070, // s_waitcnt lgkmcnt(0)
        0x7E1A_0208, // v_mov_b32 v13, s8
        0x7E1C_0209, // v_mov_b32 v14, s9
        0x7E1E_020A, // v_mov_b32 v15, s10
        0x7E20_020B, // v_mov_b32 v16, s11
        0x342A_0084, // v_lshlrev_b32 v21, 4, v0
        0xE078_1000,
        0x8003_0D15, // buffer_store_dwordx4 v[13:16], v21, s[12:15], 0 offen
        0xBF81_0000, // s_endpgm
    ];
    let uav = UsedResource {
        kind: ResourceType::Uav,
        root: RootType::Table,
        table_offset_dwords: 8,
        lower_bound: 0,
        stride: 4,
        dwords: 4,
        user_data: 16,
        slot: 0,
    };
    native(&words, vec![param(RootType::Table, 16, 1, 0), param(RootType::Constants, 20, 4, 1)], vec![uav])
}

/// The builder's way of writing a node: an address in two spilled root
/// constants (indices 16 and 17, root slot 0), each thread storing its index
/// there.
fn address_program() -> NativeProgram {
    let words = [
        0x8703_FF01,
        0x0000_00FF, // s_and_b32 s3, s1, 0xff
        0xBE82_0300, // s_mov_b32 s2, s0
        0xF404_0201,
        0xFA00_0000, // s_load_dwordx2 s[8:9], s[2:3], 0x0 (indices 16, 17: the address)
        0xBF8C_0070, // s_waitcnt lgkmcnt(0)
        0x7E02_0208, // v_mov_b32 v1, s8
        0x7E04_0209, // v_mov_b32 v2, s9
        0x7E06_0300, // v_mov_b32 v3, v0
        0xDC70_8000,
        0x007D_0301, // global_store_dword v[1:2], v3, off
        0xBF81_0000, // s_endpgm
    ];
    native(&words, vec![param(RootType::Constants, 16, 2, 0)], vec![])
}

/// The instructions' names, as decoded: the encodings above are what they say.
fn names(native: &NativeProgram) -> Vec<&'static str> {
    gfx10::decode(&native.code).expect("decodes").iter().map(|i| i.name().expect("a known instruction")).collect()
}

#[test]
fn a_spilled_table_is_a_structure_builders_and_its_loads_go() {
    for native in [table_program(), address_program()] {
        assert!(spill::is_spilled(&native));
        let p = spill::build(&native).expect("builds");
        let loads_through_the_table = p
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|i| i.name().starts_with("s_load_") && i.read(crate::ir::Reg::S(2)).is_some())
            .count();
        assert_eq!(loads_through_the_table, 0, "every load of the spilled table is rewritten");
    }
    assert_eq!(
        names(&address_program()),
        [
            "s_and_b32",
            "s_mov_b32",
            "s_load_dwordx2",
            "s_waitcnt",
            "v_mov_b32",
            "v_mov_b32",
            "v_mov_b32",
            "global_store_dword",
            "s_endpgm"
        ]
    );
}

/// The spilled table's constants and descriptor table reach the program as
/// the host binds them, on the card and on WARP.
#[test]
fn a_builder_s_spilled_root_constants_reach_it_on_the_card() {
    let native = table_program();
    assert!(names(&native).contains(&"buffer_store_dwordx4"));
    let (shader, _) = build_compute_shader_from(&native, spill::build(&native).expect("builds")).expect("lowers");
    // The user data as the host fills it: the root constants by slot and
    // dword, the descriptor table at heap offset 0.
    let mut user = vec![0u32; shader.user_data_dwords() as usize];
    let mut constants_read = 0;
    for u in &shader.user_data {
        match u.root {
            RootType::Constants => {
                assert_eq!(u.slot, 1, "{u:?}");
                user[u.index as usize] = CONSTANTS[u.dword as usize];
                constants_read += 1;
            }
            RootType::Table => assert_eq!(u.slot, 0, "{u:?}"),
            _ => {}
        }
    }
    assert_eq!(constants_read, 4, "{:?}", shader.user_data);
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut ran = 0;
    for (label, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {label} device; skipped");
            continue;
        };
        let (root, pso) = host.compute_pipeline(&shader).unwrap_or_else(|e| panic!("{label}: compute_pipeline failed: {e}"));
        let unused = vec![0u32; 4];
        let out = host
            .dispatch(
                &root,
                &pso,
                &Dispatch {
                    roots: vec![(0, Root::Constants(user.clone()))],
                    views: &[
                        View::Buffer {
                            data: &unused,
                            stride: Stride::Raw,
                        },
                        View::RawUav(4 * THREADS),
                    ],
                    samplers: &[],
                    groups: [1, 1, 1],
                },
            )
            .unwrap_or_else(|e| panic!("{label}: dispatch failed: {e}"));
        for t in 0..THREADS as usize {
            assert_eq!(out[0][4 * t..4 * t + 4], CONSTANTS, "{label}: thread {t}");
        }
        ran += 1;
    }
    if ran == 0 {
        eprintln!("no SM 6.6 device available; the GPU checks are not run");
    }
}

/// A store through an address in spilled root constants goes through the
/// host's directory of title memory, and the program makes a pipeline on the
/// card and on WARP.
#[test]
fn a_builder_s_store_by_address_goes_through_the_directory() {
    let native = address_program();
    let (shader, _) = build_compute_shader_from(&native, spill::build(&native).expect("builds")).expect("lowers");
    assert!(shader.root_srvs.contains(&super::SLOT_MEMORY), "the directory: {:?}", shader.root_srvs);
    assert!(shader.root_uavs.contains(&super::SLOT_FAULTS), "the pages found empty: {:?}", shader.root_uavs);
    // The address's dwords are the host's root constants 0 and 1 of slot 0.
    let mut dwords: Vec<u32> = shader
        .user_data
        .iter()
        .filter(|u| u.root == RootType::Constants && u.slot == 0)
        .map(|u| u.dword)
        .collect();
    dwords.sort_unstable();
    assert_eq!(dwords, [0, 1], "{:?}", shader.user_data);
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for (label, warp) in [("hardware", false), ("warp", true)] {
        let Ok(host) = Host::new(warp) else {
            eprintln!("no SM 6.6 {label} device; skipped");
            continue;
        };
        host.compute_pipeline(&shader).unwrap_or_else(|e| panic!("{label}: compute_pipeline failed: {e}"));
    }
}
