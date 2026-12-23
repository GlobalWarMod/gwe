//! THM (texture parameter file) reader.
//!
//! `.thm` files are X-Ray chunk containers written by `STextureParams::Save`
//! (`xrRender/ETextureParams.cpp`) and read by `CTextureDescrMngr::LoadTHM`:
//!
//! * chunk `0x0810` (`THM_CHUNK_VERSION`): `u16` version (e.g. 18);
//! * chunk `0x0813` (`THM_CHUNK_TYPE`): `u32` (legacy type marker; read and
//!   discarded by `LoadTHM`: `F->r_u32()`);
//! * chunk `0x0812` (`THM_CHUNK_TEXTUREPARAM`): fixed 32-byte record:
//!   `fmt: u32` (ETFormat), `flags: u32`, `border_color: u32`,
//!   `fade_color: u32`, `fade_amount: u32`, `mip_filter: u32`,
//!   `width: u32`, `height: u32`;
//! * optional chunk `0x0814` (`THM_CHUNK_TEXTURE_TYPE`): `u32` ETType;
//! * optional chunk `0x0815` (`THM_CHUNK_DETAIL_EXT`): detail texture name
//!   (Z-string) + `f32` detail_scale;
//! * optional chunk `0x0816` (`THM_CHUNK_MATERIAL`): `u32` ETMaterial +
//!   `f32` material_weight;
//! * optional chunk `0x0817` (`THM_CHUNK_BUMP`): `f32` bump_virtual_height +
//!   `u32` bump_mode + bump texture name (Z-string);
//! * optional chunk `0x0818` (`THM_CHUNK_EXT_NORMALMAP`): name (Z-string);
//! * optional chunk `0x0819` (`THM_CHUNK_FADE_DELAY`): `u8`.

use crate::chunk::{read_chunks_lenient, Cursor};
use crate::error::{XrayError, XrayResult};

/// THM chunk ids (`ETextureParams.h`).
pub mod thm_chunk {
    pub const THM_CHUNK_VERSION: u32 = 0x0810;
    pub const THM_CHUNK_DATA: u32 = 0x0811;
    pub const THM_CHUNK_TEXTUREPARAM: u32 = 0x0812;
    pub const THM_CHUNK_TYPE: u32 = 0x0813;
    pub const THM_CHUNK_TEXTURE_TYPE: u32 = 0x0814;
    pub const THM_CHUNK_DETAIL_EXT: u32 = 0x0815;
    pub const THM_CHUNK_MATERIAL: u32 = 0x0816;
    pub const THM_CHUNK_BUMP: u32 = 0x0817;
    pub const THM_CHUNK_EXT_NORMALMAP: u32 = 0x0818;
    pub const THM_CHUNK_FADE_DELAY: u32 = 0x0819;
}

/// `STextureParams::ETType`.
pub mod texture_type {
    pub const TT_IMAGE: u32 = 0;
    pub const TT_CUBE_MAP: u32 = 1;
    pub const TT_BUMP_MAP: u32 = 2;
    pub const TT_NORMAL_MAP: u32 = 3;
    pub const TT_TERRAIN: u32 = 4;
}

/// `STextureParams::ETFormat`.
pub mod texture_format {
    pub const TF_DXT1: u32 = 0;
    pub const TF_ADXT1: u32 = 1;
    pub const TF_DXT3: u32 = 2;
    pub const TF_DXT5: u32 = 3;
    pub const TF_4444: u32 = 4;
    pub const TF_1555: u32 = 5;
    pub const TF_565: u32 = 6;
    pub const TF_RGB: u32 = 7;
    pub const TF_RGBA: u32 = 8;
    pub const TF_NVHS: u32 = 9;
    pub const TF_NVHU: u32 = 10;
    pub const TF_A8: u32 = 11;
    pub const TF_L8: u32 = 12;
    pub const TF_A8L8: u32 = 13;
}

/// `ETFormat` name.
pub fn format_name(fmt: u32) -> &'static str {
    match fmt {
        0 => "DXT1",
        1 => "DXT1 Alpha",
        2 => "DXT3",
        3 => "DXT5",
        4 => "4444",
        5 => "1555",
        6 => "565",
        7 => "RGB",
        8 => "RGBA",
        9 => "NVHS",
        10 => "NVHU",
        11 => "A8",
        12 => "L8",
        13 => "A8L8",
        _ => "?",
    }
}

/// `ETType` name.
pub fn type_name(t: u32) -> &'static str {
    match t {
        0 => "2D",
        1 => "CubeMap",
        2 => "BumpMap",
        3 => "NormalMap",
        4 => "Terrain",
        _ => "?",
    }
}

/// Flags of `STextureParams::flags`.
pub mod tp_flags {
    pub const FL_GENERATE_MIP_MAPS: u32 = 1 << 0;
    pub const FL_BINARY_ALPHA: u32 = 1 << 1;
    pub const FL_ALPHA_BORDER: u32 = 1 << 4;
    pub const FL_COLOR_BORDER: u32 = 1 << 5;
    pub const FL_FADE_TO_COLOR: u32 = 1 << 6;
    pub const FL_FADE_TO_ALPHA: u32 = 1 << 7;
    pub const FL_DITHER_COLOR: u32 = 1 << 8;
    pub const FL_DITHER_EACH_MIP: u32 = 1 << 9;
    pub const FL_DIFFUSE_DETAIL: u32 = 1 << 23;
    pub const FL_IMPLICIT_LIGHTED: u32 = 1 << 24;
    pub const FL_HAS_ALPHA: u32 = 1 << 25;
    pub const FL_BUMP_DETAIL: u32 = 1 << 26;
}

/// Parsed `.thm` file (`STextureParams` subset used by `CTextureDescrMngr`).
#[derive(Debug, Clone, Default)]
pub struct ThmFile {
    /// `THM_CHUNK_VERSION` value, if present.
    pub version: Option<u16>,
    /// `THM_CHUNK_TYPE` value (legacy marker), if present.
    pub chunk_type: Option<u32>,
    pub fmt: u32,
    pub flags: u32,
    pub border_color: u32,
    pub fade_color: u32,
    pub fade_amount: u32,
    pub mip_filter: u32,
    pub width: u32,
    pub height: u32,
    pub tex_type: Option<u32>,
    pub detail_name: Option<String>,
    pub detail_scale: Option<f32>,
    pub material: Option<u32>,
    pub material_weight: Option<f32>,
    pub bump_virtual_height: Option<f32>,
    pub bump_mode: Option<u32>,
    pub bump_name: Option<String>,
    pub ext_normal_map_name: Option<String>,
    pub fade_delay: Option<u8>,
    /// Top-level chunk ids and sizes as stored.
    pub chunks: Vec<(u32, usize)>,
    pub warnings: Vec<String>,
}

impl ThmFile {
    /// Parse a `.thm` file.
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        let (chunks, tail_err) = read_chunks_lenient(data);
        let mut out = ThmFile::default();
        if let Some(e) = tail_err {
            out.warnings.push(format!("chunk stream: {e}"));
        }
        for ch in &chunks {
            out.chunks.push((ch.id, ch.size));
        }
        let find = |id: u32| -> Option<&[u8]> {
            chunks
                .iter()
                .find(|c| c.id == id && !c.compressed)
                .map(|c| &data[c.offset..c.end()])
        };

        if let Some(p) = find(thm_chunk::THM_CHUNK_VERSION) {
            if p.len() >= 2 {
                out.version = Some(u16::from_le_bytes([p[0], p[1]]));
            }
        }
        if let Some(p) = find(thm_chunk::THM_CHUNK_TYPE) {
            if p.len() >= 4 {
                out.chunk_type = Some(u32::from_le_bytes(p[..4].try_into().unwrap()));
            }
        }

        let Some(tp) = find(thm_chunk::THM_CHUNK_TEXTUREPARAM) else {
            return Err(XrayError::invalid(
                "thm",
                "no THM_CHUNK_TEXTUREPARAM (0x0812) chunk",
            ));
        };
        {
            let mut cur = Cursor::new(tp);
            out.fmt = cur.u32()?;
            out.flags = cur.u32()?;
            out.border_color = cur.u32()?;
            out.fade_color = cur.u32()?;
            out.fade_amount = cur.u32()?;
            out.mip_filter = cur.u32()?;
            out.width = cur.u32()?;
            out.height = cur.u32()?;
        }
        if let Some(p) = find(thm_chunk::THM_CHUNK_TEXTURE_TYPE) {
            if p.len() >= 4 {
                out.tex_type = Some(u32::from_le_bytes(p[..4].try_into().unwrap()));
            }
        }
        if let Some(p) = find(thm_chunk::THM_CHUNK_DETAIL_EXT) {
            let mut cur = Cursor::new(p);
            match cur.string_z() {
                Ok(name) => {
                    out.detail_name = Some(name);
                    out.detail_scale = cur.f32().ok();
                }
                Err(e) => out.warnings.push(format!("THM_CHUNK_DETAIL_EXT: {e}")),
            }
        }
        if let Some(p) = find(thm_chunk::THM_CHUNK_MATERIAL) {
            let mut cur = Cursor::new(p);
            if let (Ok(m), Ok(w)) = (cur.u32(), cur.f32()) {
                out.material = Some(m);
                out.material_weight = Some(w);
            } else {
                out.warnings.push("THM_CHUNK_MATERIAL truncated".to_owned());
            }
        }
        if let Some(p) = find(thm_chunk::THM_CHUNK_BUMP) {
            let mut cur = Cursor::new(p);
            match (cur.f32(), cur.u32(), cur.string_z()) {
                (Ok(h), Ok(mode), Ok(name)) => {
                    out.bump_virtual_height = Some(h);
                    out.bump_mode = Some(mode);
                    out.bump_name = Some(name);
                }
                _ => out.warnings.push("THM_CHUNK_BUMP truncated".to_owned()),
            }
        }
        if let Some(p) = find(thm_chunk::THM_CHUNK_EXT_NORMALMAP) {
            let mut cur = Cursor::new(p);
            if let Ok(name) = cur.string_z() {
                out.ext_normal_map_name = Some(name);
            }
        }
        if let Some(p) = find(thm_chunk::THM_CHUNK_FADE_DELAY) {
            if !p.is_empty() {
                out.fade_delay = Some(p[0]);
            }
        }
        Ok(out)
    }

    /// Whether `flHasAlpha` is set (source texture had alpha).
    pub fn has_alpha(&self) -> bool {
        self.flags & tp_flags::FL_HAS_ALPHA != 0
    }
}
