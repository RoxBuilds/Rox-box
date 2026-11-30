//! Pipelines handed over in pieces: the console's device methods 0x1c8 and
//! 0x218 (`DeserializeGraphicsPipelineStateX`,
//! `DeserializeComputePipelineStateX`) take no shader container but the
//! console driver's own parts of a pipeline, each a pointer and a size (the
//! description's words: `victory_gpu::device`). Layout as observed:
//!
//! ```text
//! compute   registers (0x1c B), pipeline metadata (0x14 B), then the stage:
//!           code (at a 256-byte boundary, a whole number of dwords) and
//!           its program metadata. These are an FSPX blob's entries of
//!           kinds 0, 1, 6 and 7 ([`super::fspx_program`]), byte for byte:
//!           the metadata's header is FSPX's (u32 0x403, u32 size - 0x14,
//!           u32 code dwords, ...), its records from +0x18, and the code is
//!           as long as the metadata says.
//! graphics  a block of the driver's registers (0x17c to 0x200 B), a
//!           description of the vertex input (0x50 to 0xbc B, the input
//!           elements by semantic name), then seven stage slots, PS, VS,
//!           GS, ES, HS, LS and one more; each stage's program metadata has
//!           a header of its own (u32 2, u32 size - 0xc, u32 code dwords,
//!           u8 0x40, u8 first user-data dword, u8 count of resource
//!           records, u8 0) and the same 32-byte records from +0x10.
//! records   tag 0x41 a resource the code reads, 0x42 a view declaration,
//!           0x43 the shader hash: 16 bytes from the record's +4, the last
//!           record. The hash is the digest of the `HASH` part of the
//!           shader container the program was compiled from, the one the
//!           title gives the normal creation path.
//! ```
//!
//! The stage code is the console compiler's output for the pipeline, not
//! the container's: its bytes differ from the container's program, so a
//! stage is known by its shader hash.
//!
//! shortcut: a graphics description's register block and vertex input are
//! not decoded, so no graphics pipeline is made from one (see
//! `victory_gpu::device`).

use super::fspx_program;
use crate::ShaderError::{self, Malformed};
use crate::dxbc::u32_at;
use crate::{Container, FourCC, dxbc};

/// The header of a compute stage's metadata (FSPX's kind 7).
const COMPUTE_META: u32 = 0x403;
/// The header of a graphics stage's metadata.
const GRAPHICS_META: u32 = 2;
const RECORD: usize = 32;
const TAG_HASH: u8 = 0x43;
/// The FSPX entry kinds of a compute description's parts, in order.
const FSPX_KINDS: [u32; 4] = [0, 1, 6, 7];
/// The size of a compute description's registers (FSPX kind 0).
pub const COMPUTE_REGISTERS: usize = 0x1c;
/// Parts are a few KiB at most; refuse to build from absurd sizes.
const MOST: usize = 4 << 20;

/// A stage's program metadata, as a description hands it over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageMeta<'a> {
    /// [`COMPUTE_META`] or [`GRAPHICS_META`].
    pub version: u32,
    /// The code's length in dwords (the code given is padded to 64 bytes).
    pub code_dwords: u32,
    /// The 32-byte records, each a tag then its fields.
    pub records: &'a [[u8; RECORD]],
}

impl StageMeta<'_> {
    /// The shader hash of the 0x43 record: the digest of the `HASH` part of
    /// the container the stage was compiled from.
    pub fn shader_hash(&self) -> Option<[u8; 16]> {
        self.records
            .iter()
            .find(|r| r[0] == TAG_HASH)
            .map(|r| r[4..20].try_into().expect("16 bytes"))
    }
}

/// A stage's metadata `meta`: a known header whose size agrees with the
/// bytes, then whole records.
pub fn stage_meta(meta: &[u8]) -> Result<StageMeta<'_>, ShaderError> {
    let version = u32_at(meta, 0)?;
    let (header, records_at) = match version {
        COMPUTE_META => (0x14, 0x18),
        GRAPHICS_META => (0xc, 0x10),
        _ => return Err(Malformed("unknown stage metadata header")),
    };
    if u32_at(meta, 4)? as usize + header != meta.len() {
        return Err(Malformed("stage metadata size disagrees"));
    }
    let records = meta.get(records_at..).ok_or(Malformed("stage metadata truncated"))?;
    let (records, rest) = records.as_chunks::<RECORD>();
    if !rest.is_empty() {
        return Err(Malformed("stage metadata ends inside a record"));
    }
    Ok(StageMeta { version, code_dwords: u32_at(meta, 8)?, records })
}

/// The shader container a compute description's parts make: one `ACCC`
/// part holding them as an FSPX blob (entries of kinds 0, 1, 6, 7, as
/// [`super::fspx_program`] reads them), and a `HASH` part with the stage's
/// shader hash. The same parts make the same bytes, so the shader cache
/// and the pipeline library know it again. Refused unless the registers
/// are FSPX's, the metadata a compute stage's, the code at least as long as
/// the metadata says (the rest is padding and left out), and the blob a
/// program.
pub fn compute_container(
    registers: &[u8],
    pipeline_meta: &[u8],
    code: &[u8],
    meta: &[u8],
) -> Result<Vec<u8>, ShaderError> {
    if registers.len() != COMPUTE_REGISTERS {
        return Err(Malformed("compute registers of another size"));
    }
    if !pipeline_meta.len().is_multiple_of(4) || pipeline_meta.len() > MOST || meta.len() > MOST || code.len() > MOST {
        return Err(Malformed("a compute part of an implausible size"));
    }
    let stage = stage_meta(meta)?;
    if stage.version != COMPUTE_META {
        return Err(Malformed("graphics stage metadata in a compute description"));
    }
    let code = code
        .get(..stage.code_dwords as usize * 4)
        .ok_or(Malformed("compute code shorter than its metadata says"))?;
    let parts: [&[u8]; 4] = [registers, pipeline_meta, code, meta];
    let first = 0x10 + 16 * parts.len();
    let size = first + parts.iter().map(|p| p.len().next_multiple_of(4)).sum::<usize>();
    let mut fspx = Vec::with_capacity(size);
    fspx.extend_from_slice(b"FSPX");
    for word in [1, parts.len() as u32, size as u32] {
        fspx.extend_from_slice(&word.to_le_bytes());
    }
    let mut at = first;
    for (kind, part) in FSPX_KINDS.iter().zip(parts) {
        for word in [*kind, at as u32, part.len() as u32, 0] {
            fspx.extend_from_slice(&word.to_le_bytes());
        }
        at += part.len().next_multiple_of(4);
    }
    for part in parts {
        fspx.extend_from_slice(part);
        fspx.resize(fspx.len().next_multiple_of(4), 0);
    }
    fspx_program(&fspx)?;
    let mut hash = vec![0u8; 20];
    if let Some(h) = stage.shader_hash() {
        hash[4..].copy_from_slice(&h);
    }
    Ok(dxbc::build(&[(FourCC::ACCC, &fspx), (FourCC::HASH, &hash)]))
}

/// The shader hash of a container the title gives the normal creation
/// path: its `HASH` part's digest, else (an `ACCC` part of an FSPX blob)
/// the 0x43 record of the program's metadata. What a description's stage
/// names in [`StageMeta::shader_hash`].
pub fn container_shader_hash(container: &[u8]) -> Option<[u8; 16]> {
    let c = Container::parse(container).ok()?;
    if let Some(digest) = c.part(FourCC::HASH).and_then(|p| p.data.get(4..20)) {
        return digest.try_into().ok().filter(|d| *d != [0; 16]);
    }
    let fspx = c.part(FourCC::ACCC).map(|p| p.data).filter(|d| d.starts_with(b"FSPX"))?;
    let count = u32_at(fspx, 8).ok()? as usize;
    (0..count.min(64)).find_map(|i| {
        let at = 0x10 + 16 * i;
        if u32_at(fspx, at).ok()? != 7 {
            return None;
        }
        let (offset, size) = (u32_at(fspx, at + 4).ok()? as usize, u32_at(fspx, at + 8).ok()? as usize);
        stage_meta(fspx.get(offset..offset.checked_add(size)?)?).ok()?.shader_hash()
    })
    .filter(|d| *d != [0; 16])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::{HwStage, ResourceType, RootType, StageIo};

    fn words(out: &mut Vec<u8>, w: &[u32]) {
        w.iter().for_each(|w| out.extend_from_slice(&w.to_le_bytes()));
    }

    /// A record of `tag` with the fields after it.
    fn record(tag: u8, fields: &[u8]) -> [u8; RECORD] {
        let mut r = [0u8; RECORD];
        r[0] = tag;
        r[4..4 + fields.len()].copy_from_slice(fields);
        r
    }

    /// Metadata with `version`'s header for `code_dwords` and `records`.
    fn meta(version: u32, code_dwords: u32, records: &[[u8; RECORD]]) -> Vec<u8> {
        let (header, at) = if version == COMPUTE_META { (0x14, 0x18) } else { (0xc, 0x10) };
        let size = at + RECORD * records.len();
        let mut m = Vec::new();
        words(&mut m, &[version, (size - header) as u32, code_dwords]);
        m.resize(at - 4, 0);
        m.extend_from_slice(&[0x40, 0, records.iter().filter(|r| r[0] == 0x41).count() as u8, 0]);
        records.iter().for_each(|r| m.extend_from_slice(r));
        m
    }

    /// A table SRV at t3, root slot 1, user-data dword 2.
    fn srv() -> [u8; RECORD] {
        let mut r = record(0x41, &[]);
        r[4] = 0; // SRV
        r[5] = 3; // table
        r[12..16].copy_from_slice(&3u32.to_le_bytes());
        r[20] = 8;
        r[21] = 2;
        r[22] = 1;
        r
    }

    /// FSPX registers: 8x8x1 threads, wave32, RSRC1 and RSRC2.
    fn registers() -> Vec<u8> {
        let mut r = vec![0u8; COMPUTE_REGISTERS];
        r[0x0c..0x12].copy_from_slice(&[8, 0, 8, 0, 1, 0]);
        r[0x12] = 1 << 4;
        r[0x14..0x18].copy_from_slice(&0x0000_0041u32.to_le_bytes());
        r[0x18..0x1c].copy_from_slice(&0x0000_0b8cu32.to_le_bytes());
        r
    }

    const HASH: [u8; 16] = [0x5a; 16];

    #[test]
    fn stage_metadata_of_both_headers_reads() {
        let records = [srv(), record(0x42, &[0, 0, 0, 0, 1]), record(TAG_HASH, &HASH)];
        for version in [COMPUTE_META, GRAPHICS_META] {
            let m = meta(version, 0x46, &records);
            let s = stage_meta(&m).unwrap();
            assert_eq!((s.version, s.code_dwords, s.records.len()), (version, 0x46, 3));
            assert_eq!(s.shader_hash(), Some(HASH));
        }
        // Graphics: 0x10 + 32 n bytes; compute: 0x18 + 32 n.
        assert_eq!(meta(GRAPHICS_META, 1, &records[2..]).len(), 0x30);
        assert_eq!(meta(COMPUTE_META, 1, &records).len(), 0x78);
        let mut m = meta(GRAPHICS_META, 1, &records);
        assert!(stage_meta(&m[..m.len() - 1]).is_err(), "size disagrees");
        m[4] += 1;
        assert!(stage_meta(&m).is_err(), "size field off");
        assert!(stage_meta(&meta(3, 1, &records)).is_err(), "unknown header");
        assert_eq!(stage_meta(&meta(GRAPHICS_META, 1, &records[..2])).unwrap().shader_hash(), None);
    }

    #[test]
    fn compute_parts_make_a_container_of_their_program() {
        let code: Vec<u8> = [crate::native::synth::gfx10::S_ENDPGM, 0, 0].iter().flat_map(|w| w.to_le_bytes()).collect();
        let m = meta(COMPUTE_META, 1, &[srv(), record(TAG_HASH, &HASH)]);
        let pipeline_meta = [7u8; 0x14];
        // The code as given: padded past what the metadata says.
        let c = compute_container(&registers(), &pipeline_meta, &code, &m).unwrap();
        assert_eq!(compute_container(&registers(), &pipeline_meta, &code, &m).unwrap(), c, "the same bytes");
        let container = Container::parse(&c).unwrap();
        let fspx = container.part(FourCC::ACCC).unwrap().data;
        let p = &crate::native_programs(fspx).unwrap()[0];
        assert_eq!((p.stage, p.wave64, p.vgprs), (HwStage::Cs, false, 16));
        assert_eq!(p.code, code[..4]);
        assert_eq!(p.io, StageIo::Cs(crate::native::ComputeIo { rsrc2: 0xb8c, threads: [8, 8, 1] }));
        assert_eq!(p.used.len(), 1);
        assert_eq!((p.used[0].kind, p.used[0].root, p.used[0].lower_bound), (ResourceType::Srv, RootType::Table, 3));
        assert_eq!((p.layout[0].slot, p.layout[0].user_data), (1, 2));
        // Each part where its entry says, kinds 0, 1, 6, 7.
        for (i, (kind, part)) in FSPX_KINDS.iter().zip([&registers()[..], &pipeline_meta, &code[..4], &m]).enumerate() {
            let at = 0x10 + 16 * i;
            assert_eq!(u32_at(fspx, at).unwrap(), *kind);
            let (o, n) = (u32_at(fspx, at + 4).unwrap() as usize, u32_at(fspx, at + 8).unwrap() as usize);
            assert_eq!(&fspx[o..o + n], part);
        }
        assert_eq!(container_shader_hash(&c), Some(HASH));
        // Refused: registers of another size, code short of the metadata,
        // a graphics stage's metadata, a record FSPX does not know.
        assert!(compute_container(&registers()[..0x18], &pipeline_meta, &code, &m).is_err());
        assert!(compute_container(&registers(), &pipeline_meta, &code[..3], &m).is_err());
        let g = meta(GRAPHICS_META, 1, &[record(TAG_HASH, &HASH)]);
        assert!(compute_container(&registers(), &pipeline_meta, &code, &g).is_err());
        let odd = meta(COMPUTE_META, 1, &[record(0x55, &[]), record(TAG_HASH, &HASH)]);
        assert!(compute_container(&registers(), &pipeline_meta, &code, &odd).is_err());
    }

    #[test]
    fn containers_are_known_by_their_shader_hash() {
        let mut hash = vec![0u8; 20];
        hash[4..].copy_from_slice(&HASH);
        let with = dxbc::build(&[(FourCC::SFI0, &[0; 8]), (FourCC::HASH, &hash)]);
        assert_eq!(container_shader_hash(&with), Some(HASH));
        assert_eq!(container_shader_hash(&dxbc::build(&[(FourCC::HASH, &[0; 20])])), None, "no digest");
        assert_eq!(container_shader_hash(&dxbc::build(&[(FourCC::SFI0, &[0; 8])])), None);
        assert_eq!(container_shader_hash(b"not a container"), None);
    }
}
