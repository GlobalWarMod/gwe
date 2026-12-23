//! OMF (skeleton motion file) reader.
//!
//! An `.omf` file is a chunk stream with the same layout as the motion part
//! of an animated OGF (`xrRender/ModelPool.cpp`, `SkeletonAnimated.cpp`,
//! `xrCore/Animation/SkeletonMotions.cpp`):
//!
//! * `OGF_S_SMPARAMS` (15): skeleton partition + motion definitions; the
//!   bone slots describe the model the motions belong to;
//! * `OGF_S_MOTIONS` (14): chunk 0 = motion count, chunks `1..=count` =
//!   motion name, key length, per-bone key channels.

use crate::chunk::read_chunks_lenient;
use crate::error::{XrayError, XrayResult};
use crate::ogf::chunk_id;
use crate::skeleton::{parse_motions, parse_smparams, MotionSet, SmParams};

/// Description of an OMF file.
#[derive(Debug, Clone, Default)]
pub struct OmfFile {
    /// All top-level chunk ids/sizes.
    pub chunks: Vec<(u32, usize)>,
    /// `OGF_S_SMPARAMS`.
    pub smparams: Option<SmParams>,
    /// `OGF_S_MOTIONS`.
    pub motions: Option<MotionSet>,
    /// Non-fatal warnings (unknown chunks, skipped payloads etc).
    pub warnings: Vec<String>,
}

impl OmfFile {
    /// Parse an OMF byte stream.
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        let (chunks, tail_err) = read_chunks_lenient(data);
        let mut out = OmfFile::default();
        if let Some(e) = tail_err {
            out.warnings.push(format!("chunk stream: {e}"));
        }
        let mut motions_raw: Option<Vec<u8>> = None;
        for ch in &chunks {
            out.chunks.push((ch.id, ch.size));
            if ch.compressed {
                out.warnings.push(format!("chunk 0x{:X} is compressed (skipped)", ch.id));
                continue;
            }
            let payload = &data[ch.offset..ch.end()];
            match ch.id {
                chunk_id::OGF_S_SMPARAMS => match parse_smparams(payload) {
                    Ok(p) => out.smparams = Some(p),
                    Err(e) => out.warnings.push(format!("OGF_S_SMPARAMS: {e}")),
                },
                chunk_id::OGF_S_MOTIONS => motions_raw = Some(payload.to_vec()),
                other => out
                    .warnings
                    .push(format!("unknown OMF chunk 0x{other:X} ({} bytes)", ch.size)),
            }
        }
        if let Some(raw) = motions_raw {
            let slots = out.smparams.as_ref().map(|p| p.slot_count).filter(|&s| s > 0);
            match parse_motions(&raw, slots) {
                Ok(m) => out.motions = Some(m),
                Err(e) => out.warnings.push(format!("OGF_S_MOTIONS: {e}")),
            }
        }
        if out.smparams.is_none() && out.motions.is_none() {
            return Err(XrayError::invalid(
                "omf",
                "no OGF_S_SMPARAMS or OGF_S_MOTIONS chunk found",
            ));
        }
        Ok(out)
    }

    /// Number of motion definitions (from `S_SMPARAMS`).
    pub fn motion_def_count(&self) -> usize {
        self.smparams.as_ref().map(|p| p.motion_defs.len()).unwrap_or(0)
    }

    /// Number of motion chunks actually stored (from `S_MOTIONS`).
    pub fn motion_chunk_count(&self) -> usize {
        self.motions.as_ref().map(|m| m.motions.len()).unwrap_or(0)
    }
}
