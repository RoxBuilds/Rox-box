//! A console wave64 compute program of one console wave a thread group (an 8 x 8 tile of
//! pixels) on a host of 32-lane waves: the form `emit` gives it against the same program as
//! one host thread a console wave (`lower::with_serial`, in which no host waves meet). Both
//! run on the card with the same made-up resources (the buffers of `hang_tests`' made-up
//! runs, and every texture made of the same made-up texels), and every texel and dword they
//! write is compared. A tile program whose second host wave (console lanes 32..63: rows 4..7
//! of an 8 x 8 tile) goes wrong shows as differences in those rows only.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use super::hang_tests::{BUFFER_BYTES, Fill, HEAP_VIEWS, Made, RAW_TWINS, Slot, fill_of, made_up_translation, slots, text};
use super::host::Host;
use super::{HostShader, lower};
use crate::dxbc::{Container, FourCC};
use crate::native::{HwStage, RootType};
use crate::{ShaderError, ir};

/// The side of every made-up texture, and the depth or layers of a 3-D or array one.
const SIDE: u32 = 64;
const LAYERS: u32 = 4;

/// What an unordered texture or buffer holds before a run: a texel or dword still this was
/// not written.
const UNWRITTEN: u32 = 0xDEAD_BEEF;

/// `container`'s program as one host thread a console wave, for a made-up run (the view heap
/// and its raw twins as [`made_up_translation`] has them): the first of its forms without
/// skips or early-outs that the lane-serial lowering takes.
fn made_up_serial(container: &[u8]) -> Result<Made, ShaderError> {
    let limit = super::shader::view_heap_limit();
    super::shader::set_view_heap_limit(HEAP_VIEWS - 1);
    let twins = super::shader::RAW_VIEWS_HERE.replace(Some(RAW_TWINS));
    let wave = lower::TEST_HOST_WAVE.replace(Some(32));
    let made = (|| {
        let c = Container::parse(container)?;
        let dxil = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)).ok_or(ShaderError::Malformed("no DXIL part"))?;
        let native = crate::native_programs(dxil.data)?
            .into_iter()
            .find(|p| p.stage == HwStage::Cs)
            .ok_or(ShaderError::Malformed("no compute program"))?;
        let p = crate::spill::build(&native)?;
        let bases = [ir::without_skips(&p, true), ir::without_skips(&p, false), ir::without_early_outs(&p), Some(p.clone())];
        let mut last = Err(ShaderError::Malformed("no form"));
        for base in bases.into_iter().flatten() {
            last = lower::with_serial(|| super::widen(&c, &native, &base, false, true));
            if matches!(last, Ok((_, wave)) if wave != Some(64)) {
                break;
            }
        }
        last.map(|(shader, _)| shader)
    })();
    lower::TEST_HOST_WAVE.set(wave);
    super::shader::RAW_VIEWS_HERE.set(twins);
    super::shader::set_view_heap_limit(limit);
    let shader = made?;
    let key = super::dxil_key(&shader.dxil);
    let views = super::WAITS.with_borrow(|m| m.get(&key).cloned()).unwrap_or_default().1;
    super::WAITS.with_borrow_mut(|m| m.clear());
    Ok(Made { shader, views, form: "a console wave a host thread".to_owned(), key })
}

/// A made-up texel word: channel `c` of texel (x, y, z) of the texture in heap slot `slot`,
/// a float in [0, 1) or, for an integer texture, a byte. `VICTORY_ROWS_TEXELS`: `ramp`, a
/// value that grows along x and y alike in every texture; `half`, 0.5 (and 128) everywhere;
/// else made-up noise.
fn texel(slot: u32, x: u32, y: u32, z: u32, c: u32, integer: bool) -> u32 {
    static MODE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    match MODE.get_or_init(|| std::env::var("VICTORY_ROWS_TEXELS").unwrap_or_default()).as_str() {
        "ramp" => {
            let v = (x + y + z + c) as f32 / (2 * SIDE + LAYERS + 4) as f32;
            return if integer { (v * 255.0) as u32 } else { v.to_bits() };
        }
        "half" => return if integer { 128 } else { 0.5f32.to_bits() },
        _ => {}
    }
    let mut h = slot.wrapping_mul(0x9E37_79B9) ^ x.wrapping_mul(0x85EB_CA6B) ^ y.wrapping_mul(0xC2B2_AE35);
    h ^= z.wrapping_mul(0x27D4_EB2F) ^ c.wrapping_mul(0x1656_67B1);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    if integer { h & 0xFF } else { ((h >> 8) as f32 / (1u32 << 24) as f32).to_bits() }
}

/// A texture of a made-up run: its shape and what the card is given and gives back.
struct Texture {
    slot: u32,
    kind: u32,
    uav: bool,
    format: DXGI_FORMAT,
    /// Subresources (layers) and the depth of each.
    layers: u32,
    depth: u32,
}

impl Texture {
    fn of(slot: u32, s: &Slot) -> Option<Texture> {
        let (layers, depth) = match s.kind {
            2 => (1, 1),
            7 => (LAYERS, 1),
            4 => (1, LAYERS),
            _ => return None,
        };
        let format = match s.of & 0xFF {
            4 => DXGI_FORMAT_R32G32B32A32_SINT,
            5 => DXGI_FORMAT_R32G32B32A32_UINT,
            _ => DXGI_FORMAT_R32G32B32A32_FLOAT,
        };
        Some(Texture { slot, kind: s.kind, uav: s.uav, format, layers, depth })
    }

    fn integer(&self) -> bool {
        self.format != DXGI_FORMAT_R32G32B32A32_FLOAT
    }

    /// Words a subresource: texels of four words, rows of `SIDE` texels, `depth` slices.
    fn words(&self) -> usize {
        (SIDE * SIDE * self.depth * 4) as usize
    }

    /// What subresource `layer` holds before the run.
    fn contents(&self, layer: u32) -> Vec<u32> {
        let mut words = Vec::with_capacity(self.words());
        for z in 0..self.depth {
            for y in 0..SIDE {
                for x in 0..SIDE {
                    for c in 0..4 {
                        words.push(if self.uav { UNWRITTEN } else { texel(self.slot, x, y, z + layer, c, self.integer()) });
                    }
                }
            }
        }
        words
    }
}

/// What a made-up run wrote: each unordered texture's words by its heap slot (subresources
/// one after another), and the buffer that unordered buffer views and root views show.
struct Written {
    textures: BTreeMap<u32, (Vec<u32>, u32)>,
    buffer: Vec<u32>,
}

/// `shader` run once on `host` with `groups` thread groups: buffers as `hang_tests`' made-up
/// runs have them (`fill`, root constants `constants`), every 2-D, 2-D array and 3-D texture
/// in its heap slot made of [`texel`]s, every unordered one and the written buffer
/// [`UNWRITTEN`] before; what it wrote.
fn run(host: &Host, shader: &HostShader, views: &[super::bitcode::HeapView], fill: &Fill, constants: &[u32], groups: [u32; 3]) -> Result<Written, String> {
    let dev = &host.device;
    let (root, pso) = host.compute_pipeline(shader)?;
    // SAFETY: D3D12 calls with descriptions that outlive them; the resources live until the
    // fence says the card is done, or are leaked when it never does.
    unsafe {
        let make = |heap: D3D12_HEAP_TYPE, desc: &D3D12_RESOURCE_DESC, state| -> Result<ID3D12Resource, String> {
            let mut r: Option<ID3D12Resource> = None;
            dev.CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() }, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut r)
                .map_err(text)?;
            r.ok_or_else(|| "no resource".to_owned())
        };
        let sample = DXGI_SAMPLE_DESC { Count: 1, Quality: 0 };
        let buffer = |bytes: u64, flags| D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: sample,
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        };
        let filled = |words: &[u32]| -> Result<ID3D12Resource, String> {
            let b = make(D3D12_HEAP_TYPE_UPLOAD, &buffer((words.len() * 4) as u64, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_GENERIC_READ)?;
            let mut p = std::ptr::null_mut();
            b.Map(0, None, Some(&mut p)).map_err(text)?;
            std::ptr::copy_nonoverlapping(words.as_ptr(), p.cast::<u32>(), words.len());
            b.Unmap(0, None);
            Ok(b)
        };
        let transition = |r: &ID3D12Resource, from, to| D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::transmute_copy(r),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: from,
                    StateAfter: to,
                }),
            },
        };
        let placed = |r: &ID3D12Resource, offset: u64, t: &Texture| D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(r),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: offset,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: t.format, Width: SIDE, Height: SIDE, Depth: t.depth, RowPitch: SIDE * 16 },
                },
            },
        };
        let sub = |r: &ID3D12Resource, i: u32| D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(r),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i },
        };
        let alloc: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(text)?;
        let list: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &pso).map_err(text)?;
        let mut keep: Vec<ID3D12Resource> = Vec::new();
        let mut uploads = Vec::new();
        for words in fill {
            let all: Vec<u32> = words.iter().copied().cycle().take((BUFFER_BYTES / 4) as usize).collect();
            uploads.push(filled(&all)?);
        }
        let written = make(D3D12_HEAP_TYPE_DEFAULT, &buffer(BUFFER_BYTES, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS), D3D12_RESOURCE_STATE_COPY_DEST)?;
        let start = filled(&vec![UNWRITTEN; (BUFFER_BYTES / 4) as usize])?;
        list.CopyBufferRegion(&written, 0, &start, 0, BUFFER_BYTES);
        list.ResourceBarrier(&[transition(&written, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
        keep.push(start);
        let heap = |ty, n: u32| -> Result<ID3D12DescriptorHeap, String> {
            dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: ty, NumDescriptors: n, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, ..Default::default() })
                .map_err(text)
        };
        let view_heap = heap(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, HEAP_VIEWS)?;
        let sampler_heap = heap(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, 2048)?;
        let view_size = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let sampler_size = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER) as usize;
        let slot = |i: u32| {
            let mut at = view_heap.GetCPUDescriptorHandleForHeapStart();
            at.ptr += i as usize * view_size;
            at
        };
        let mapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
        let null_texture = |kind: u32| D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
            ViewDimension: match kind {
                4 => D3D12_SRV_DIMENSION_TEXTURE3D,
                5 => D3D12_SRV_DIMENSION_TEXTURECUBE,
                7 => D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                9 => D3D12_SRV_DIMENSION_TEXTURECUBEARRAY,
                _ => D3D12_SRV_DIMENSION_TEXTURE2D,
            },
            Shader4ComponentMapping: mapping,
            ..Default::default()
        };
        let plain = null_texture(2);
        let null_raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: mapping,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Buffer: D3D12_BUFFER_SRV { Flags: D3D12_BUFFER_SRV_FLAG_RAW, ..Default::default() } },
        };
        for i in 0..HEAP_VIEWS {
            dev.CreateShaderResourceView(None, Some(if (RAW_TWINS..HEAP_VIEWS - 1).contains(&i) { &null_raw } else { &plain }), slot(i));
        }
        // the unordered textures: (texture, readback, its shape)
        let mut out: Vec<(ID3D12Resource, ID3D12Resource, Texture)> = Vec::new();
        for (i, s) in slots(views) {
            if let Some(t) = Texture::of(i, &s) {
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: if t.kind == 4 { D3D12_RESOURCE_DIMENSION_TEXTURE3D } else { D3D12_RESOURCE_DIMENSION_TEXTURE2D },
                    Width: u64::from(SIDE),
                    Height: SIDE,
                    DepthOrArraySize: (t.layers * t.depth) as u16,
                    MipLevels: 1,
                    Format: t.format,
                    SampleDesc: sample,
                    Flags: if t.uav { D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS } else { D3D12_RESOURCE_FLAG_NONE },
                    ..Default::default()
                };
                let tex = make(D3D12_HEAP_TYPE_DEFAULT, &desc, D3D12_RESOURCE_STATE_COPY_DEST)?;
                for layer in 0..t.layers {
                    let up = filled(&t.contents(layer))?;
                    list.CopyTextureRegion(&sub(&tex, layer), 0, 0, 0, &placed(&up, 0, &t), None);
                    keep.push(up);
                }
                if t.uav {
                    list.ResourceBarrier(&[transition(&tex, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                    let mut v = D3D12_UNORDERED_ACCESS_VIEW_DESC { Format: t.format, ..Default::default() };
                    match t.kind {
                        4 => {
                            v.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
                            v.Anonymous.Texture3D = D3D12_TEX3D_UAV { WSize: t.depth, ..Default::default() };
                        }
                        7 => {
                            v.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
                            v.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV { ArraySize: t.layers, ..Default::default() };
                        }
                        _ => v.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D,
                    }
                    dev.CreateUnorderedAccessView(&tex, None, Some(&v), slot(i));
                    let back = make(
                        D3D12_HEAP_TYPE_READBACK,
                        &buffer((t.words() * t.layers as usize * 4) as u64, D3D12_RESOURCE_FLAG_NONE),
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    )?;
                    out.push((tex, back, t));
                } else {
                    list.ResourceBarrier(&[transition(&tex, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
                    let mut v = D3D12_SHADER_RESOURCE_VIEW_DESC { Format: t.format, Shader4ComponentMapping: mapping, ..Default::default() };
                    match t.kind {
                        4 => {
                            v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE3D;
                            v.Anonymous.Texture3D = D3D12_TEX3D_SRV { MipLevels: 1, ..Default::default() };
                        }
                        7 => {
                            v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2DARRAY;
                            v.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_SRV { MipLevels: 1, ArraySize: t.layers, ..Default::default() };
                        }
                        _ => {
                            v.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
                            v.Anonymous.Texture2D = D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() };
                        }
                    }
                    dev.CreateShaderResourceView(&tex, Some(&v), slot(i));
                    keep.push(tex);
                }
                continue;
            }
            // buffers and constant buffers, as `hang_tests`' made-up runs have them
            let typed = match (s.of & 0xFF, s.of >> 8 & 0xFF) {
                (4 | 5, 1) => (DXGI_FORMAT_R32_UINT, 4),
                (4 | 5, 2) => (DXGI_FORMAT_R32G32_UINT, 8),
                (4 | 5, _) => (DXGI_FORMAT_R32G32B32A32_UINT, 16),
                (_, 1) => (DXGI_FORMAT_R32_FLOAT, 4),
                (_, 2) => (DXGI_FORMAT_R32G32_FLOAT, 8),
                _ => (DXGI_FORMAT_R32G32B32A32_FLOAT, 16),
            };
            let as_buffer = match s.kind {
                10 => Some((typed.0, typed.1, 0, false)),
                11 => Some((DXGI_FORMAT_R32_TYPELESS, 4, 0, true)),
                12 => Some((DXGI_FORMAT_UNKNOWN, s.of.max(4), s.of.max(4), false)),
                _ => None,
            };
            match (as_buffer, s.kind, s.uav) {
                (Some((format, bytes, stride, raw)), _, false) => dev.CreateShaderResourceView(
                    &uploads[s.buffer],
                    Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: mapping,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_SRV {
                                FirstElement: 0,
                                NumElements: (BUFFER_BYTES / u64::from(bytes)) as u32,
                                StructureByteStride: stride,
                                Flags: if raw { D3D12_BUFFER_SRV_FLAG_RAW } else { D3D12_BUFFER_SRV_FLAG_NONE },
                            },
                        },
                    }),
                    slot(i),
                ),
                (Some((format, bytes, stride, raw)), _, true) => dev.CreateUnorderedAccessView(
                    &written,
                    None,
                    Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_UAV {
                                FirstElement: 0,
                                NumElements: (BUFFER_BYTES / u64::from(bytes)) as u32,
                                StructureByteStride: stride,
                                CounterOffsetInBytes: 0,
                                Flags: if raw { D3D12_BUFFER_UAV_FLAG_RAW } else { D3D12_BUFFER_UAV_FLAG_NONE },
                            },
                        },
                    }),
                    slot(i),
                ),
                (None, 13, _) => dev.CreateConstantBufferView(
                    Some(&D3D12_CONSTANT_BUFFER_VIEW_DESC {
                        BufferLocation: uploads[s.buffer].GetGPUVirtualAddress(),
                        SizeInBytes: s.of.clamp(256, 0x1_0000).next_multiple_of(256),
                    }),
                    slot(i),
                ),
                (None, _, true) => dev.CreateUnorderedAccessView(
                    None,
                    None,
                    Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC { Format: DXGI_FORMAT_R32G32B32A32_FLOAT, ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D, ..Default::default() }),
                    slot(i),
                ),
                (None, _, false) => dev.CreateShaderResourceView(None, Some(&null_texture(s.kind)), slot(i)),
            }
        }
        let sampler = D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
            ComparisonFunc: D3D12_COMPARISON_FUNC_ALWAYS,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        for i in 0..2048usize {
            let mut at = sampler_heap.GetCPUDescriptorHandleForHeapStart();
            at.ptr += i * sampler_size;
            dev.CreateSampler(&sampler, at);
        }
        let mut ud = vec![0u32; shader.user_data_dwords().max(1) as usize];
        for u in &shader.user_data {
            ud[u.index as usize] =
                if u.root == RootType::Constants { constants.get(u.dword as usize).or(constants.last()).copied().unwrap_or(0) } else { (u.index + 1) << 17 };
        }
        let mut root_views: Vec<(u8, u8)> = shader
            .root_cbvs
            .iter()
            .map(|&r| (r, 0))
            .chain(shader.root_srvs.iter().map(|&r| (r, 1)))
            .chain(shader.root_uavs.iter().map(|&r| (r, 2)))
            .collect();
        root_views.sort_unstable();
        root_views.dedup();
        list.SetDescriptorHeaps(&[Some(view_heap.clone()), Some(sampler_heap.clone())]);
        list.SetComputeRootSignature(&root);
        list.SetComputeRoot32BitConstants(0, ud.len() as u32, ud.as_ptr().cast(), 0);
        for (n, &(_, kind)) in root_views.iter().enumerate() {
            let param = n as u32 + 1;
            match kind {
                0 => list.SetComputeRootConstantBufferView(param, uploads[0].GetGPUVirtualAddress()),
                1 => list.SetComputeRootShaderResourceView(param, uploads[0].GetGPUVirtualAddress()),
                _ => list.SetComputeRootUnorderedAccessView(param, written.GetGPUVirtualAddress()),
            }
        }
        list.Dispatch(groups[0], groups[1], groups[2]);
        let back = make(D3D12_HEAP_TYPE_READBACK, &buffer(BUFFER_BYTES, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COPY_DEST)?;
        list.ResourceBarrier(&[transition(&written, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        list.CopyBufferRegion(&back, 0, &written, 0, BUFFER_BYTES);
        for (tex, rb, t) in &out {
            list.ResourceBarrier(&[transition(tex, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            for layer in 0..t.layers {
                list.CopyTextureRegion(&placed(rb, (t.words() * 4) as u64 * u64::from(layer), t), 0, 0, 0, &sub(tex, layer), None);
            }
        }
        list.Close().map_err(text)?;
        let queue: ID3D12CommandQueue =
            dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).map_err(text)?;
        let fence: ID3D12Fence = dev.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(text)?;
        queue.ExecuteCommandLists(&[Some(list.cast().map_err(text)?)]);
        queue.Signal(&fence, 1).map_err(text)?;
        let started = Instant::now();
        while fence.GetCompletedValue() < 1 {
            if let Err(e) = dev.GetDeviceRemovedReason() {
                return Err(format!("device removed: {}", text(e)));
            }
            if started.elapsed() > Duration::from_secs(10) {
                std::mem::forget((uploads, written, keep, out, back, view_heap, sampler_heap, alloc, root, pso, queue, fence));
                return Err("not done after 10 s".to_owned());
            }
            std::thread::yield_now();
        }
        let read = |r: &ID3D12Resource, words: usize| -> Result<Vec<u32>, String> {
            let mut p = std::ptr::null_mut();
            r.Map(0, None, Some(&mut p)).map_err(text)?;
            let v = std::slice::from_raw_parts(p.cast::<u32>(), words).to_vec();
            r.Unmap(0, None);
            Ok(v)
        };
        let mut textures = BTreeMap::new();
        for (_, rb, t) in &out {
            textures.insert(t.slot, (read(rb, t.words() * t.layers as usize)?, t.depth * t.layers));
        }
        Ok(Written { textures, buffer: read(&back, (BUFFER_BYTES / 4) as usize)? })
    }
}

/// The texels of `a` and `b` (textures of [`SIDE`] x [`SIDE`] texels of four words, `slices`
/// slices) that differ, as (x, y, slice).
fn differing(a: &[u32], b: &[u32], slices: u32) -> Vec<(u32, u32, u32)> {
    let mut out = Vec::new();
    for z in 0..slices {
        for y in 0..SIDE {
            for x in 0..SIDE {
                let at = (((z * SIDE + y) * SIDE + x) * 4) as usize;
                if a[at..at + 4] != b[at..at + 4] {
                    out.push((x, y, z));
                }
            }
        }
    }
    out
}

/// The texels of `a` that are not [`UNWRITTEN`] in all four words.
fn written_texels(a: &[u32]) -> usize {
    a.chunks(4).filter(|t| t.iter().any(|&w| w != UNWRITTEN)).count()
}

/// The container `VICTORY_ROWS_FILE` (a console wave64 compute program of 64 threads), in the
/// form `emit` gives it for a host of 32-lane waves and as one host thread a console wave, run
/// on the card with the made-up resources of [`run`] (fills `VICTORY_ROWS_FILLS`, as
/// `hang_tests` reads `VICTORY_HANG_FILLS`; root constants `VICTORY_ROWS_CONSTANTS`, hex): for
/// each unordered texture, how many texels each form wrote and where they differ, by row and
/// column of the 8 x 8 tile. A tool: it checks nothing.
#[test]
#[ignore = "a tool: VICTORY_ROWS_FILE=<container>"]
fn where_two_host_waves_and_a_wave_a_thread_write_apart() {
    let Some(file) = std::env::var_os("VICTORY_ROWS_FILE") else {
        eprintln!("VICTORY_ROWS_FILE is not set; nothing run");
        return;
    };
    let bytes = std::fs::read(&file).expect("the container");
    let hex = |x: &str| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).unwrap_or(0);
    let constants: Vec<u32> = std::env::var("VICTORY_ROWS_CONSTANTS").ok().map(|v| v.split(',').map(hex).collect()).unwrap_or_else(|| vec![0]);
    let fills: Vec<Fill> =
        std::env::var("VICTORY_ROWS_FILLS").ok().map(|v| v.split(',').map(fill_of).collect()).unwrap_or_else(|| vec![[[0; 4]; 4]]);
    let _one = super::valu_tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(host) = Host::new(std::env::var_os("VICTORY_WARP").is_some()) else {
        eprintln!("no SM 6.6 device; not run");
        return;
    };
    let groups = std::env::var("VICTORY_ROWS_GROUPS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1u32);
    let two = made_up_translation(&bytes).expect("emit's form");
    let one = made_up_serial(&bytes).expect("a console wave a host thread");
    println!("emit's form: {} (dxil {:016x}); against: {} (dxil {:016x})", two.form, two.key, one.form, one.key);
    for fill in &fills {
        let a = run(&host, &two.shader, &two.views, fill, &constants, [groups, 1, 1]).expect("emit's form ran");
        let b = run(&host, &one.shader, &one.views, fill, &constants, [groups, 1, 1]).expect("the serial form ran");
        println!("fill {fill:x?}");
        let apart: Vec<(usize, u32, u32)> =
            a.buffer.iter().zip(&b.buffer).enumerate().filter(|(_, (x, y))| x != y).map(|(i, (x, y))| (i, *x, *y)).collect();
        println!("  written buffer: {} dwords differ (dword, emit's, serial): {:x?}", apart.len(), &apart[..apart.len().min(8)]);
        for (slot, (words, slices)) in &a.textures {
            let other = &b.textures[slot].0;
            let diff = differing(words, other, *slices);
            let mut rows = [0usize; 8];
            let mut columns = [0usize; 8];
            for &(x, y, _) in &diff {
                rows[(y % 8) as usize] += 1;
                columns[(x % 8) as usize] += 1;
            }
            println!(
                "  slot {slot}: written {} (emit's) {} (serial), {} differ; by tile row {rows:?}, by tile column {columns:?}",
                written_texels(words),
                written_texels(other),
                diff.len()
            );
            if !diff.is_empty() {
                // which texels of the first 16 x 16 each form wrote: `e` emit's, `s` the serial
                // form's, `b` both
                for y in 0..16u32 {
                    let row: String = (0..16u32)
                        .map(|x| {
                            let at = ((y * SIDE + x) * 4) as usize;
                            let mine = words[at..at + 4].iter().any(|&w| w != UNWRITTEN);
                            let theirs = other[at..at + 4].iter().any(|&w| w != UNWRITTEN);
                            match (mine, theirs) {
                                (true, true) => 'b',
                                (true, false) => 'e',
                                (false, true) => 's',
                                _ => '.',
                            }
                        })
                        .collect();
                    println!("    {row}");
                }
            }
            for &(x, y, z) in diff.iter().take(6) {
                let at = (((z * SIDE + y) * SIDE + x) * 4) as usize;
                println!("    ({x},{y},{z}): {:08x?} against {:08x?}", &words[at..at + 4], &other[at..at + 4]);
            }
        }
    }
}
