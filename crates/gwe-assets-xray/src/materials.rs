//! Level material resolution: texture names from the `fsL_SHADERS` table →
//! `.dds` / `.thm` files under an [`AssetRoot`], plus header-only scan of the
//! level directory textures (lightmaps, LODs, details).
//!
//! X-Ray lookup order (`CRender::texture_load`, `CTextureDescrMngr::LoadTHM`):
//! an image is searched in `$level$` (`levels/<level>/`) first and then in
//! `$game_textures$` (`textures/`); `.thm` files are loaded from both the
//! same way. Names in the shader table have no extension and use `\` as the
//! separator (`crete\crete_beton_0`).
//!
//! Only DDS headers are parsed here (no pixel decoding): enough for the
//! renderer to know sizes/formats before uploading, and cheap enough to scan
//! every lightmap of a level.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use gwe_assets::{AssetError, AssetRoot};

use crate::dds::{DdsFile, DdsFormatClass};
use crate::level::{is_lightmap_name, LevelFile};
use crate::thm::{self, ThmFile};
use crate::XrayResult;

/// Bytes read from a DDS file for the header probe (`DDS_HEADER` 128 +
/// `DDS_HEADER_DXT10` 20 for DX10 files).
pub const DDS_HEADER_PROBE_BYTES: usize = 148;

// ---------------------------------------------------------------------------
// Header-level info
// ---------------------------------------------------------------------------

/// Header-only summary of a DDS file (no pixels decoded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DdsInfo {
    pub width: u32,
    pub height: u32,
    /// `DDS_HEADER::dwMipMapCount` as stored (0 when the flag is not set).
    pub mipmaps: u32,
    pub depth: u32,
    pub format_class: DdsFormatClass,
    /// Human readable format (`DXT1 (BC1)`, `DX10 R8G8B8A8_UNORM`, ...).
    pub format_desc: String,
    /// FourCC text (`DXT1`, `DXT5`, `DX10`, ...) or empty for mask formats.
    pub fourcc: String,
    /// DXGI format for `DX10` files.
    pub dxgi_format: Option<u32>,
    /// Offset of the pixel data from the start of the file.
    pub data_offset: usize,
    /// File size on disk.
    pub file_bytes: u64,
}

impl DdsInfo {
    /// Summarise an already parsed `DdsFile`.
    pub fn from_dds(dds: &DdsFile, file_bytes: u64) -> Self {
        Self {
            width: dds.header.width,
            height: dds.header.height,
            mipmaps: dds.header.mipmap_count,
            depth: dds.header.depth,
            format_class: dds.format,
            format_desc: dds.format_desc.clone(),
            fourcc: dds.header.pixel_format.fourcc_text(),
            dxgi_format: dds.dxgi_format,
            data_offset: dds.data_offset,
            file_bytes,
        }
    }

    /// Parse a DDS header from its first bytes (no pixel decode).
    pub fn parse_header(data: &[u8], file_bytes: u64) -> XrayResult<Self> {
        let dds = DdsFile::parse_header(data)?;
        Ok(Self::from_dds(&dds, file_bytes))
    }

    /// Pixel payload size (file bytes minus the header).
    pub fn pixel_bytes(&self) -> u64 {
        self.file_bytes.saturating_sub(self.data_offset as u64)
    }
}

/// Summary of the `.thm` parameters a material renderer needs.
#[derive(Debug, Clone, PartialEq)]
pub struct ThmInfo {
    pub version: Option<u16>,
    /// `ETType` (`2D`, `NormalMap`, ...) when `THM_CHUNK_TEXTURE_TYPE` exists.
    pub tex_type: Option<u32>,
    pub type_name: &'static str,
    /// `ETFormat` of the source texture.
    pub format: u32,
    pub format_name: &'static str,
    pub width: u32,
    pub height: u32,
    pub flags: u32,
    pub has_alpha: bool,
    /// `ETBumpMode` of `THM_CHUNK_BUMP`.
    pub bump_mode: Option<u32>,
    pub bump_name: Option<String>,
    pub detail_name: Option<String>,
    pub detail_scale: Option<f32>,
    pub ext_normal_map_name: Option<String>,
    pub material: Option<u32>,
    /// `THM_CHUNK_MATERIAL` weight (`STextureParams::material_weight`):
    /// X-Ray `xmaterial`, the specular / reflection strength (0..1).
    pub material_weight: Option<f32>,
}

impl ThmInfo {
    pub fn from_thm(t: &ThmFile) -> Self {
        Self {
            version: t.version,
            tex_type: t.tex_type,
            type_name: thm::type_name(t.tex_type.unwrap_or(thm::texture_type::TT_IMAGE)),
            format: t.fmt,
            format_name: thm::format_name(t.fmt),
            width: t.width,
            height: t.height,
            flags: t.flags,
            has_alpha: t.has_alpha(),
            bump_mode: t.bump_mode,
            bump_name: t.bump_name.clone(),
            detail_name: t.detail_name.clone(),
            detail_scale: t.detail_scale,
            ext_normal_map_name: t.ext_normal_map_name.clone(),
            material: t.material,
            material_weight: t.material_weight,
        }
    }

    /// Whether the `.thm` declares a bump/normal map.
    pub fn has_bump(&self) -> bool {
        self.bump_name.as_ref().is_some_and(|s| !s.is_empty())
    }

    /// Whether the `.thm` declares a detail texture.
    pub fn has_detail(&self) -> bool {
        self.detail_name.as_ref().is_some_and(|s| !s.is_empty())
    }
}

// ---------------------------------------------------------------------------
// Level directory textures
// ---------------------------------------------------------------------------

/// Key of a lightmap file name: `lmap#<sector>_<index>.dds`; the old single
/// `lmap#.dds` has both parts `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LmapKey {
    pub sector: Option<u32>,
    pub index: Option<u32>,
}

/// Parse `lmap#<sector>_<n>.dds` (or a path ending with it) into its key.
/// Returns `None` when the name is not a lightmap. The suffix is parsed
/// leniently: unparsable numeric parts come back as `None`.
pub fn parse_lmap_name(name: &str) -> Option<LmapKey> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let lower = base.to_ascii_lowercase();
    let rest = lower.strip_prefix("lmap#")?;
    let rest = rest.strip_suffix(".dds").unwrap_or(rest);
    if rest.is_empty() {
        return Some(LmapKey {
            sector: None,
            index: None,
        });
    }
    let mut it = rest.split('_');
    let sector = it.next().and_then(|s| s.parse().ok());
    let index = it.next().and_then(|s| s.parse().ok());
    Some(LmapKey { sector, index })
}

/// One level-local texture file (`levels/<level>/...`), header-only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LevelTextureFile {
    /// File name as stored on disk (`lmap#1_1.dds`).
    pub name: String,
    /// Virtual path (`levels/labx8/lmap#1_1.dds`).
    pub virtual_path: String,
    /// File size in bytes.
    pub bytes: u64,
    /// DDS header summary; `None` for `.tga` files and unparsable headers.
    pub dds: Option<DdsInfo>,
}

impl LevelTextureFile {
    /// Lightmap key when the file name is `lmap#...dds`.
    pub fn lmap_key(&self) -> Option<LmapKey> {
        parse_lmap_name(&self.name)
    }
}

/// Header-only scan of the textures kept next to `level.geom`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LevelTextures {
    pub level: String,
    /// Virtual directory (`levels/<level>`).
    pub dir: String,
    /// `lmap#*.dds` — static lightmaps of the level (`lmap#<sector>_<half>.dds`).
    pub lmaps: Vec<LevelTextureFile>,
    /// `level_lods*.dds` / `levellods*.dds` — far LOD textures.
    pub lods: Vec<LevelTextureFile>,
    /// `level_lods_nm.dds` / `levellodsnm.dds` — normals of the LOD textures.
    pub lods_normal: Vec<LevelTextureFile>,
    /// `build_details.dds` / `builddetails.dds`.
    pub build_details: Option<LevelTextureFile>,
    /// `level_stat.tga` / `levelstat.tga` (statistics preview, not DDS).
    pub level_stat: Option<LevelTextureFile>,
    /// Any other `.dds` of the level directory (`level_wallmarks` etc.).
    pub other_dds: Vec<LevelTextureFile>,
    /// Files that could not be classified or parsed.
    pub warnings: Vec<String>,
}

impl LevelTextures {
    /// Scan `levels/<level_name>/`. Fails only when the directory is missing or
    /// unreadable; individual bad DDS headers are collected in `warnings`.
    pub fn scan(root: &AssetRoot, level_name: &str) -> Result<Self, AssetError> {
        let dir = format!("levels/{level_name}");
        let dir_path = root.find(&dir)?;
        let entries = root.list_dir(&dir)?;
        let mut out = LevelTextures {
            level: level_name.to_owned(),
            dir: dir.clone(),
            ..Default::default()
        };
        for entry in entries {
            if entry.ends_with('/') {
                continue;
            }
            let lower = entry.to_ascii_lowercase();
            let vp = format!("{dir}/{entry}");
            let path = dir_path.join(&entry);
            let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if lower.ends_with(".dds") {
                let dds = read_dds_header(&path, bytes);
                if dds.is_none() {
                    out.warnings.push(format!("{vp}: unreadable DDS header"));
                }
                let file = LevelTextureFile {
                    name: entry.clone(),
                    virtual_path: vp,
                    bytes,
                    dds,
                };
                if lower.starts_with("lmap#") {
                    out.lmaps.push(file);
                } else if lower.contains("lod") {
                    if lower.contains("nm") {
                        out.lods_normal.push(file);
                    } else {
                        out.lods.push(file);
                    }
                } else if lower == "build_details.dds" || lower == "builddetails.dds" {
                    if out.build_details.is_none() {
                        out.build_details = Some(file);
                    }
                } else {
                    out.other_dds.push(file);
                }
            } else if lower.ends_with(".tga") && lower.contains("stat") {
                if out.level_stat.is_none() {
                    out.level_stat = Some(LevelTextureFile {
                        name: entry.clone(),
                        virtual_path: vp,
                        bytes,
                        dds: None,
                    });
                }
            }
        }
        Ok(out)
    }

    /// All scanned DDS files (lightmaps, LODs, details, other).
    pub fn dds_files(&self) -> impl Iterator<Item = &LevelTextureFile> {
        self.lmaps
            .iter()
            .chain(self.lods.iter())
            .chain(self.lods_normal.iter())
            .chain(self.build_details.iter())
            .chain(self.other_dds.iter())
    }

    /// Total size of all scanned DDS files.
    pub fn total_dds_bytes(&self) -> u64 {
        self.dds_files().map(|f| f.bytes).sum()
    }

    /// Total size of every scanned file (including `level_stat.tga`).
    pub fn total_bytes(&self) -> u64 {
        self.total_dds_bytes() + self.level_stat.as_ref().map(|f| f.bytes).unwrap_or(0)
    }

    pub fn lmap_count(&self) -> usize {
        self.lmaps.len()
    }

    /// Lightmap keys present in the level directory.
    pub fn lmap_keys(&self) -> Vec<LmapKey> {
        self.lmaps.iter().filter_map(|f| f.lmap_key()).collect()
    }
}

fn read_dds_header(path: &Path, file_bytes: u64) -> Option<DdsInfo> {
    let mut f = File::open(path).ok()?;
    let mut buf = [0u8; DDS_HEADER_PROBE_BYTES];
    let mut got = 0usize;
    while got < buf.len() {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(_) => return None,
        }
    }
    DdsInfo::parse_header(&buf[..got], file_bytes).ok()
}

// ---------------------------------------------------------------------------
// Material resolution
// ---------------------------------------------------------------------------

/// One texture name from the shader table resolved against the asset root.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedMaterial {
    /// Texture name as written in the table (`crete\crete_beton_0`).
    pub name: String,
    /// Virtual path of the DDS image when found (`textures/crete/crete_beton_0.dds`).
    pub texture_path: Option<String>,
    /// Virtual path of the `.thm` when found.
    pub thm_path: Option<String>,
    /// DDS header of the image when found and readable.
    pub dds: Option<DdsInfo>,
    /// Parsed `.thm` parameters when found and readable.
    pub thm: Option<ThmInfo>,
    /// Whether the DDS image exists in the root (`texture_path.is_some()`).
    pub exists: bool,
}

impl ResolvedMaterial {
    /// Whether a `.thm` parameter file was found (even if it failed to parse).
    pub fn has_thm(&self) -> bool {
        self.thm_path.is_some()
    }
}

/// Resolves shader table texture names to `.dds` / `.thm` files through an
/// [`AssetRoot`] (case-insensitive, like the original engine on Windows).
#[derive(Debug, Clone)]
pub struct MaterialResolver {
    root: AssetRoot,
}

impl MaterialResolver {
    pub fn new(root: &AssetRoot) -> Self {
        Self { root: root.clone() }
    }

    pub fn root(&self) -> &AssetRoot {
        &self.root
    }

    /// Resolve one texture name (as written in the shader table, with or
    /// without extension) for `level`.
    ///
    /// The image is looked up in `levels/<level>/<name>.dds` first, then
    /// `textures/<name>.dds` (`CRender::texture_load` order); the `.thm` file
    /// in `levels/<level>/<name>.thm`, then `textures/<name>.thm`.
    pub fn resolve(&self, name: &str, level: &str) -> ResolvedMaterial {
        let clean = normalize_texture_name(name);
        if clean.is_empty() {
            return ResolvedMaterial {
                name: name.to_owned(),
                ..Default::default()
            };
        }
        let mut texture_path = None;
        let mut dds = None;
        for cand in dds_candidates(&clean, level) {
            let Ok(path) = self.root.find(&cand) else { continue };
            if !path.is_file() {
                continue;
            }
            let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            texture_path = Some(cand);
            dds = read_dds_header(&path, bytes);
            break;
        }
        let mut thm_path = None;
        let mut thm = None;
        for cand in thm_candidates(&clean, level) {
            let Ok(bytes) = self.root.read(&cand) else { continue };
            thm_path = Some(cand);
            if let Ok(parsed) = ThmFile::parse(&bytes) {
                thm = Some(ThmInfo::from_thm(&parsed));
            }
            break;
        }
        let exists = texture_path.is_some();
        ResolvedMaterial {
            name: name.to_owned(),
            texture_path,
            thm_path,
            dds,
            thm,
            exists,
        }
    }

    /// Resolve every unique texture name of the `level` shader table (base
    /// textures, lightmaps and extra slots) in table order.
    pub fn resolve_level(&self, level: &LevelFile, level_name: &str) -> Vec<ResolvedMaterial> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for shader in &level.shader_entries {
            if shader.is_empty() {
                continue;
            }
            for t in &shader.textures {
                if seen.insert(t.to_ascii_lowercase()) {
                    out.push(self.resolve(t, level_name));
                }
            }
        }
        out
    }

    /// Resolve the unique base (non-lightmap) textures of the table.
    pub fn resolve_base_textures(&self, level: &LevelFile, level_name: &str) -> Vec<ResolvedMaterial> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for shader in &level.shader_entries {
            if shader.is_empty() || shader.texture.is_empty() || is_lightmap_name(&shader.texture) {
                continue;
            }
            if seen.insert(shader.texture.to_ascii_lowercase()) {
                out.push(self.resolve(&shader.texture, level_name));
            }
        }
        out
    }
}

fn normalize_texture_name(name: &str) -> String {
    let mut s = name.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix('/') {
        s = rest.to_owned();
    }
    let lower = s.to_ascii_lowercase();
    for ext in [".dds", ".thm", ".tga"] {
        if lower.ends_with(ext) {
            s.truncate(s.len() - ext.len());
            break;
        }
    }
    s
}

fn dds_candidates(clean: &str, level: &str) -> Vec<String> {
    let mut v = Vec::with_capacity(2);
    if !level.is_empty() {
        v.push(format!("levels/{level}/{clean}.dds"));
    }
    v.push(format!("textures/{clean}.dds"));
    v
}

fn thm_candidates(clean: &str, level: &str) -> Vec<String> {
    let mut v = Vec::with_capacity(2);
    if !level.is_empty() {
        v.push(format!("levels/{level}/{clean}.thm"));
    }
    v.push(format!("textures/{clean}.thm"));
    v
}
