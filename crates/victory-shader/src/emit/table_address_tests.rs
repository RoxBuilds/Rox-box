//! A buffer view picked from a descriptor table, or from the view heap
//! itself, by an index the program computes, of which the program only takes the address
//! (`VICTORY_TABLE_VIEW_ADDRESSES`, [`super::SLOT_TABLE_ADDRESSES`]): the way
//! a ray-traced shadow pass finds the top-level ray-tracing structure it walks.
//! A synthetic program loads the descriptor at a byte offset from a root
//! constant, keeps the 40-bit base as the console's code does (dword 1's low
//! 16 bits, the pair shifted down by 8), and stores the dwords. Run on the
//! host GPU and WARP with a table of addresses by heap slot, and compared
//! with the addresses put there.

use super::host::{Dispatch, Host, Root, View};
use super::intersect_tests::build_compute_shader;
use super::valu_tests::ONE_AT_A_TIME;
use crate::native::{ComputeIo, HwStage, NativeProgram, ResourceType, RootParam, RootType, StageIo, UsedResource};

/// Threads of the group.
const THREADS: u32 = 32;

/// s0: the view's place in the table (made a byte offset, as the code computes
/// one); s[4:5]: the table. The view's
/// dwords 0-1 (s24, s25), its base in 256-byte units (s26, s27) per thread,
/// stored at 16 bytes a thread through the table's second view.
fn program() -> Vec<u32> {
    vec![
        0xBE85_0380, // s_mov_b32 s5, 0
        0xF408_0302,
        0xFA00_0020, // s_load_dwordx4 s[12:15], s[4:5], 0x20
        0x8718_FF00,
        0x0000_00FF, // s_and_b32 s24, s0, 0xff
        0x8F18_8518, // s_lshl_b32 s24, s24, 5
        0xF408_0602,
        0x3000_0000, // s_load_dwordx4 s[24:27], s[4:5], s24
        0xBF8C_C07F, // s_waitcnt lgkmcnt(0)
        0x8719_FF19,
        0x0000_FFFF, // s_and_b32 s25, s25, 0xffff
        0x909A_8818, // s_lshr_b64 s[26:27], s[24:25], 8
        0x7E02_0218, // v_mov_b32 v1, s24
        0x7E04_0219, // v_mov_b32 v2, s25
        0x7E06_021A, // v_mov_b32 v3, s26
        0x7E08_021B, // v_mov_b32 v4, s27
        0x342A_0084, // v_lshlrev_b32 v21, 4, v0
        0xE078_1000,
        0x8003_0115, // buffer_store_dwordx4 v[1:4], v21, s[12:15], 0 offen
        0xBF81_0000, // s_endpgm
    ]
}

/// The program, with its views in a table (`RootType::Table`) or picked
/// from the view heap itself (`RootType::ResourceHeap`), as ray-traced shadow
/// tracers pick their structure's.
fn native(views: RootType) -> NativeProgram {
    let table = |kind, at| UsedResource {
        kind,
        root: views,
        table_offset_dwords: at,
        lower_bound: 0,
        stride: 4,
        dwords: 4,
        user_data: 4,
        slot: 1,
    };
    NativeProgram {
        stage: HwStage::Cs,
        wave64: false,
        vgprs: 22,
        layout: vec![
            RootParam {
                root: RootType::Constants,
                table_offset_dwords: 0,
                sgprs: 4,
                base_register: 0,
                user_data: 0,
                slot: 0,
            },
            RootParam {
                root: views,
                table_offset_dwords: 0,
                sgprs: 1,
                base_register: 0,
                user_data: 4,
                slot: 1,
            },
        ],
        used: vec![table(ResourceType::Uav, 8)],
        io: StageIo::Cs(ComputeIo {
            rsrc2: 5 << 1,
            threads: [THREADS, 1, 1],
        }),
        code: program().iter().flat_map(|w| w.to_le_bytes()).collect(),
    }
}

/// Runs `f` with [`super::table_view_addresses`] set to `on` on this thread.
fn with_switch<T>(on: bool, f: impl FnOnce() -> T) -> T {
    super::TABLE_VIEW_ADDRESSES_TEST.set(Some(on));
    let r = f();
    super::TABLE_VIEW_ADDRESSES_TEST.set(None);
    r
}

#[test]
fn without_the_switch_the_address_of_a_view_picked_by_a_computed_offset_does_not_translate() {
    for views in [RootType::Table, RootType::ResourceHeap] {
        let r = with_switch(false, || build_compute_shader(&native(views)));
        match r {
            Err(crate::ShaderError::Unsupported { what, .. }) => assert_eq!(what, "a descriptor read only as data"),
            other => panic!("{:?}", other.map(|_| ())),
        }
    }
}

#[test]
fn the_address_of_a_view_picked_by_a_computed_offset_comes_from_the_hosts_table() {
    let _serial = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for views in [RootType::Table, RootType::ResourceHeap] {
        run(views);
    }
}

fn run(views_by: RootType) {
    let (shader, _) = with_switch(true, || build_compute_shader(&native(views_by))).expect("lowers");
    assert!(shader.root_srvs.contains(&super::SLOT_TABLE_ADDRESSES), "{:?}", shader.root_srvs);
    // The table starts at heap slot `base` (the heap itself at 0); the view
    // the program picks is `pick` descriptors into it.
    let heap = views_by == RootType::ResourceHeap;
    let addresses: [(u64, u32, u32); 3] = [
        (0x00AB_1234_5600, 0, 2),
        (0x001F_FFFF_FF00, if heap { 0 } else { 3 }, 1),
        (0x0000_0010_0000, if heap { 0 } else { 1 }, 3),
    ];
    for (backend, warp) in [("hardware", false), ("warp", true)] {
        let host = match Host::new(warp) {
            Ok(host) => host,
            Err(e) => {
                eprintln!("no SM 6.6 {backend} device ({e}); skipped");
                continue;
            }
        };
        let (root, pso) = host
            .compute_pipeline(&shader)
            .unwrap_or_else(|e| panic!("{backend}: compute_pipeline failed: {e}"));
        for &(address, base, pick) in &addresses {
            // Slots before the table, the table's first view (none), its
            // output view, then the views up to the one picked.
            let mut views = Vec::new();
            for _ in 0..base {
                views.push(View::RawUav(1));
            }
            views.push(View::RawUav(1));
            views.push(View::RawUav(THREADS * 4));
            while views.len() <= (base + pick) as usize {
                views.push(View::RawUav(1));
            }
            // The host's table: the address at the slot picked, others
            // around it that must not be read.
            let mut table = vec![0u32; 2 * (views.len() + 4)];
            for (slot, pair) in table.chunks_exact_mut(2).enumerate() {
                let a = if slot == (base + pick) as usize { address } else { 0xEE00 + slot as u64 * 0x100 };
                pair[0] = a as u32;
                pair[1] = (a >> 32) as u32;
            }
            let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
            for u in &shader.user_data {
                match u.root {
                    RootType::Table if u.slot == 1 => ud[u.index as usize] = base * 32,
                    RootType::Constants if u.slot == 0 && u.dword == 0 => ud[u.index as usize] = pick,
                    _ => {}
                }
            }
            let out = host
                .dispatch(
                    &root,
                    &pso,
                    &Dispatch {
                        roots: vec![(0, Root::Constants(ud)), (1, Root::View { srv: true, data: table })],
                        views: &views,
                        samplers: &[],
                        groups: [1, 1, 1],
                    },
                )
                .unwrap_or_else(|e| panic!("{backend}: dispatch failed: {e}"));
            let got = &out[base as usize + 1];
            let units = address >> 8;
            let want = [address as u32, (address >> 32) as u32 & 0xFFFF, units as u32, (units >> 32) as u32];
            for t in 0..THREADS as usize {
                assert_eq!(got[4 * t..4 * t + 4], want, "{backend}: address {address:#x} at slot {base} + {pick}, thread {t}");
            }
        }
    }
}
