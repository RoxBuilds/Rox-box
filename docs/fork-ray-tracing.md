# Ray tracing architecture: BVH traversal and ambient fallback

One switch: **`VICTORY_RAY_TRACING=on|off`** (`play.cmd -RayTracing` sets
it; off by default until a run of a title shows it correct and affordable).
On, the title's own structure builder runs on the host GPU and the programs
that walk its structures find what it built. Off, the builder's dispatches
are left out and every ray misses cleanly (`VICTORY_BVH_EMPTY`, below);
`VICTORY_AMBIENT=1` (a built-in default) then runs a screen-space indirect
lighting estimator configured via an external shader profile
(`VICTORY_SHADER_PROFILE`). `VICTORY_BVH_BUILDER=1`, the older name, still
turns it on when `VICTORY_RAY_TRACING` is not set to on or off.

What the switch does and does not do:

- It turns on the builder (all of its stages or none, see below).
- Rox-box itself leaves out none of the title's ray-tracing programs, on or
  off: neither the programs that walk the structures nor the programs that
  feed the builder (skinning of the geometry rays see). Programs a person
  names in `VICTORY_LEAVE_OUT` stay out whatever this switch says: with ray
  tracing on, take the programs that only fed ray tracing out of that list.
- The stand-ins (`VICTORY_AMBIENT`, `VICTORY_AMBIENT_SPECULAR`) stand aside
  while the builder runs, and come back while it is left out (one of its
  programs without a host pipeline).
- `VICTORY_BVH_EMPTY` applies only while the builder is left out.

## Console BVH model

Titles targeting console GPUs may trace rays directly inside ordinary compute
shaders rather than calling a host ray-tracing API:

- Traversal is compute code managing a per-thread stack in LDS and loading nodes
  through raw 40-bit guest virtual addresses.
- Static acceleration structures ship pre-packed in the console's native node
  layout (64-byte box nodes with 16-bit float bounds, 128-byte box nodes with
  32-bit float bounds, triangle nodes, and 128-byte instance nodes) and are
  unpacked in place by compute passes after streaming.
- Dynamic structures are built/refitted on the GPU each frame by companion BVH
  builder compute shaders.
- Hardware intrinsics (`image_bvh64_intersect_ray` and
  `image_bvh_intersect_ray`) evaluate box-node slab intersections (returning
  child nodes sorted near-to-far) and ray-triangle intersections (returning
  hit `t`, denominator, and barycentric coordinates).

Because geometry descriptions live exclusively inside guest shaders, this layer
translates both the builder and traversal programs to DXIL and emulates the
hardware ray-intersection intrinsics directly in DXIL.

## Implementation components

1. **Compute builder translation.** Supports spilled user-data parameter tables,
   root unordered-access views, byte and 16-bit raw buffer loads/stores, and
   generalized control-flow lowering across RDNA 3 (wave64/wave32) and 32-lane
   GPUs.
2. **Guest memory by raw shader address (`memory.rs`).** Maps 64 KiB guest pages
   into GPU arenas so shaders can dereference guest pointers safely, backed by
   card copies and read/write-back tracking.
3. **DXIL ray-intersection emulation (`crates/victory-shader/src/bvh.rs`).**
   Implements slab tests + sorting networks for box nodes and watertight
   ray/triangle tests verified bit-for-bit against the Rust reference.
4. **Pipeline completeness guard (`pipeline.rs`, `draw.rs`).** Builder stages
   only execute once all created builder pipelines compile cleanly on the host;
   `VICTORY_BVH_QUARANTINE=1` isolates builder writes from guest memory during
   debugging.

## BVH header & instance layout notes

- Header (64 bytes): dword 0 holds version (6 in low bits) and status flags
  (`0x8000` BLAS, `0x4` compacted, `0x2` unpacked, `0x100` packed), dword 1
  holds node size (64-byte units), dword 3 holds element count, dwords 4-9 hold
  bounds, dword 10/12/13/14 hold box-node offset, root node pointer, element
  offset, and parent-table offset.
- Instance node (128 bytes at TLAS offset 13): 3x4 transform matrix (dwords
  0-11), instance ID/mask/flags, root pointer, and BLAS base address in
  256-byte units.

| Variable | Effect |
|---|---|
| `VICTORY_RAY_TRACING=on` | The title's own ray tracing: its structure builder runs (off by default) |
| `VICTORY_BVH_BUILDER=1` | The older name of `VICTORY_RAY_TRACING=on` |
| `VICTORY_BVH_EMPTY=0` | Test nodes even while no structure was built (on by default: see below) |
| `VICTORY_RT_MEMORY_MB=<MiB>` | The most memory the arenas of title memory by address may hold (default: a quarter of the card's budget, at most 3 GiB) |
| `VICTORY_RT_MEMORY_SHARED=0` | No arena in the PC's memory when the card's own is full (its pages read zeros) |
| `VICTORY_BVH_FENCES=0` | Disable fences around builder buffer atomics |
| `VICTORY_BVH_SIZES_WAIT=1` | Synchronize size-query submissions |
| `VICTORY_BVH_BOUNDS=0` | Disable builder memory bounds clamping |
| `VICTORY_BVH_TRACE=1` | Trace requested BVH sizes and copies (diagnostics) |
| `VICTORY_BVH_QUARANTINE=1` | Prevent builder writes from propagating back to guest memory |
| `VICTORY_MEMORY_CARD_MB` | Cap on-card BVH memory allocation (default 4096) |
| `VICTORY_MEMORY_DUMP=<folder>` | Write BVH arenas to disk when triggered (diagnostics) |
| `VICTORY_UPLOAD_LOW=0`, `VICTORY_LENT_HEAP=0` | Revert upload-memory and descriptor-heap workarounds |

## Where the structures live

The arenas that hold the structures' pages (`memory.rs`, 64 MiB each) are
made on the card's own memory while it has room (whether it does is asked
before any memory is taken for one). Every step of every ray reads them. When
the card has no room, an arena goes to the PC's memory the card shares, as
before, and the log says so once (`VICTORY_RT_MEMORY_SHARED=0`: none there;
the pages it would have held then read zeros, rays miss in them and the
builder's stores to them are dropped); the line of title memory by address
says how many arenas are there. The arenas take at most a quarter of the
card's budget unless `VICTORY_RT_MEMORY_MB` says otherwise (at least two
arenas, at most 3 GiB), within the cap of all by-address copies on the card
(`VICTORY_MEMORY_CARD_MB`, 4 GiB). Each arena also keeps two sides in the
PC's memory (the title side the pages are taken into, and the CPU side of
its copy): pages a structure touches cost twice their size of PC memory.

## Checking a title's ray-tracing programs offline

A title can keep the builder's programs in a library beside its executable
rather than in its shader archive. `VICTORY_TRANSLATE_KIND` narrows the
offline batch to them, so that whether every stage gets a host pipeline on
this card is known before a run:

```
set VICTORY_HOST_MAX_WAVE=32
set VICTORY_TRANSLATE_KIND=builder
victory translate <game folder> --pipelines --validate --list
```

`builder`: the compute programs with a spilled user-data table (the
builder's, as the runtime tells them); `walks`: the programs that test
structure nodes; `ray-tracing`: both. `VICTORY_HOST_MAX_WAVE=32` translates
as for a card of 32-lane waves (NVIDIA); a program that keeps a costly form
for such a card is said on standard error (`VICTORY_WAVE_WHY=1` says why).
The output names the title's programs: keep it outside the repository.

## Measuring it: the A/B

The card's time by compute pipeline (`VICTORY_GPU_SPLIT`, on by default)
names each pipeline of the structure builder (`structure builder`) and each
that tests structure nodes (`walks structures`), and each line of the table
ends with their sums over every pipeline that ran:
`ray tracing: the structure builder <ms> <share>, <n> dispatches; programs
that walk structures <ms> ...`. The table over the steady state at the run's
end says the same over its seconds. So one run with `VICTORY_RAY_TRACING=on`
and one without, the same route, give:

- what the builder costs a frame (its line, on; 0 off);
- what the walking programs cost with structures built against what they
  cost with every ray missing at its first node (off);
- the frame's card time (`[gpu_time.steady]`) and frame time of each;
- in the log, `the ray-tracing structure builder runs: all of its programs
  have host pipelines` (or `stays off`, naming those that have none), and
  the lines of title memory by address (pages held, faults, arenas).

Look at the picture too: reflections on water and other reflective surfaces
(the walking programs' output), light indoors, and whether the builder's
stores went anywhere they should not (garbage in objects' textures or
geometry).

## Known limitations

- **Compaction size readback race:** Dynamic BVH compaction can overlap in
  card memory if guest code reads size write-backs asynchronously while host
  submissions trail by 1-2 frames. The structures are in arenas on the card,
  whose pages never go back into title memory, so an overlap reaches other
  structures' pages, not the title's own objects; `VICTORY_BVH_TRACE=1`
  (diagnostics builds) says each size asked for and when it came.
- **Costly forms on 32-lane cards:** a builder program written for 64-lane
  waves whose cross-lane code needs both halves may only have the form whose
  halves meet by themselves, with meetings inside loops; it is exact, but a
  lane that leaves a loop at the translator's loop limit can leave the other
  half waiting at a meeting, and every meeting in a loop costs a round.
  The log names each such program once.
- **Unmapped-page reads:** Reads from unmapped virtual pages return 0 and stores
  are dropped safely instead of faulting the GPU.
- **Structure views picked by a computed index:** a tracer that picks the
  view of the structure it walks from a table, or from the view heap itself,
  at an offset it computes, and takes only the view's address (the
  shadow passes some titles have), reads that
  address from a table the host keeps by heap slot (`SLOT_TABLE_ADDRESSES`,
  `VICTORY_TABLE_VIEW_ADDRESSES`, on). `=0` gives the old translation, in
  which they do not translate (`emit: a descriptor read only as data`).
  The host cannot name the structure before the dispatch, so its pages come
  from the faults (a frame late) where no other program named them first.
- **Pages reached only through pointers:** a page of title memory by address
  that no dispatch names is looked at again only by the sweep (one page in
  128 a frame), and a page a dispatch names is taken when the dispatch is
  recorded. `VICTORY_RT_REFRESH` (on; `=0`: as before) takes every held page the title wrote
  since it was last taken at each submission that uses title memory by
  address.
- **Which loop was cut:** the log's line of cut loops names, per pipeline, the
  code offset of the loop head its lanes were last cut at
  (`VICTORY_LOOP_CUT_HEADS`, on with `VICTORY_LOOP_CUTS`).

## With the builder off: every structure is empty

A builder dispatch that is left out writes nothing. Nothing clears the
memory it would have written, either. Static structures stay packed, as the
title streamed them in, and dynamic ones are never written. So their memory
holds the packed bytes, zeros, or whatever the title had there before. The
traversal programs still run, and they read that memory as nodes:

- **Zeros:** a triangle node of zeros has no area, so it is a miss. A box
  node of zeros has child pointer 0 (not "none") and a point box at the
  origin, so a ray through the origin enters all four children at distance 0.
- **Packed bytes or other data:** the boxes and triangles are made of random
  floats. A ray hits at random distances with valid barycentrics (the test
  itself makes no NaN). Child pointers lead anywhere in memory, so the faults
  bring in pages all over it. Then the program reads the hit's instance and
  primitive IDs, and with them its material, out of that same memory.

With `VICTORY_BVH_EMPTY` on (the default), once a builder dispatch has been
left out and no builder dispatch has run, the host sets
the user-data word `USER_BVH_EMPTY` for every program with a node test. The
translated test then reads no node and returns what a node of an empty
structure gives (`bvh::empty`): no child for a box node, a miss for a
triangle. Each walk ends at its first node, every ray misses, and the title's
own handling of a miss applies (sky, probes). The word is read at every bind,
so it is not part of the translation, and `VICTORY_AB` can turn it on and off
during one run in diagnostics builds. Before any builder dispatch, and once
one has run, the nodes are tested as before.

## Without rays: screen-space ambient estimate (`crates/victory-gpu/src/ambient.rs`)

When BVH ray traversal is disabled, `VICTORY_AMBIENT=<share>` substitutes a
screen-space estimate of indirect diffuse light after the shaders identified by
`VICTORY_SHADER_PROFILE` (`[ambient]` section: resolve, radiance, and air passes):

| Variable | Effect |
|---|---|
| `VICTORY_AMBIENT=<share>` | Estimate multiplier, e.g. `1` (unset/0 disables) |
| `VICTORY_AMBIENT=constant:<level>` | Fixed ambient constant fallback |
| `VICTORY_AMBIENT_SHADE=<strength>,<metres>` | Screen-space depth crease shading (`1,0.6`) |
| `VICTORY_AMBIENT_FLOOR=<level>` | Minimum night cell luminance (`0.05`; `off` disables) |
| `VICTORY_AMBIENT_AIR=<multiple>` | Bound volumetric air scattering against surrounding light |

The ambient fallback stands aside while the structure builder runs
(`VICTORY_RAY_TRACING=on` and all of its programs have host pipelines), and
stays while it is left out.

## Source files

- `crates/victory-shader/src/bvh.rs` — BVH intersection reference & tests
- `crates/victory-shader/src/emit/lower.rs` — DXIL lowering for BVH ops & guest memory
- `crates/victory-shader/src/resource.rs` — Descriptor & raw address usage tracking
- `crates/victory-gpu/src/pipeline.rs`, `draw.rs`, `memory.rs`, `ambient.rs` — Host runtime & fallback
