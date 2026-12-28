//! UI-2: GlobalWar UI screens rendered through the `gwe-render` UI pass.
//!
//! Pipeline (all CPU work happens once per screen load / size change, the hot
//! frame loop only replays the frame the renderer already holds):
//! 1. [`UiResources::load_with_lang`] loads strings/fonts/texture descriptors/
//!    named colors of the game data root.
//! 2. Real UI DDS files are present under `gamedata/textures` now, so the real
//!    dimensions are probed from their headers and written into
//!    `TextureCatalog::dds_sizes` **before** the layout runs — the layout then
//!    derives the atlas-cell UVs from the real image size instead of the
//!    descriptor extent fallback.
//! 3. [`UiDocument::parse_file`] + [`UiDocument::layout`] lay the screen out for
//!    the target size in physical pixels, [`UiLayout::draw_list`] shapes the
//!    text into `gwe-ui-xray`'s RGBA8 atlas pages and produces the POD draw
//!    list.
//! 4. Every batch texture named by the draw list is decoded from its DDS file
//!    (BC1..BC5 via `gwe-assets-xray`) into RGBA8; missing/unreadable textures
//!    share one white 1x1 fallback; the text atlas pages are appended after
//!    them. The draw list is converted into a [`gwe_render::UiFrame`]
//!    (vertices/indices/batches) and handed to
//!    [`gwe_render::Renderer::set_ui_frame`].

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::startup::Cancel;
use gwe_assets_xray::DdsFile;
use gwe_render::{Renderer, UiBatch, UiFrame, UiVertex, WorldTexture};
use gwe_ui_xray::{
    normalize_gamedata_root, TextShaper, UiDocument, UiResources,
};

/// Maximum image side accepted by the renderer's RGBA8 texture upload.
pub(crate) const MAX_TEXTURE_DIM: u32 = 4096;
/// Bytes of a DDS prefix read for the early header / size check (plan 63 L4):
/// the fixed 128-byte header plus a possible 20-byte DX10 extension.
pub(crate) const DDS_PREFIX_BYTES: usize = 148;

/// One built-but-not-yet-uploaded UI frame.
struct PendingFrame {
    frame: UiFrame,
    textures: Vec<WorldTexture>,
    stats: UiStats,
}

/// CPU-side statistics of the last built UI frame.
#[derive(Clone, Debug, Default)]
pub struct UiStats {
    pub screen: String,
    pub lang: String,
    pub width: u32,
    pub height: u32,
    pub vertices: usize,
    pub indices: usize,
    pub triangles: usize,
    pub texture_batches: usize,
    pub text_batches: usize,
    pub glyph_quads: usize,
    /// Screen textures decoded from DDS into RGBA8.
    pub screen_textures: usize,
    /// Text atlas pages uploaded after the screen textures.
    pub atlas_pages: usize,
    /// Batch textures that could not be decoded (mapped to the white 1x1).
    pub missing_textures: usize,
    /// Total RGBA8 bytes uploaded as UI textures.
    pub rgba_bytes: u64,
    pub resources_ms: f64,
    pub layout_ms: f64,
    pub draw_ms: f64,
    pub texture_ms: f64,
    pub total_ms: f64,
    pub layout_warnings: usize,
    pub draw_warnings: usize,
}

/// A loaded GlobalWar UI screen ready to be drawn by the renderer UI pass.
pub struct UiScreen {
    screen: String,
    lang: String,
    width: u32,
    height: u32,
    resources: UiResources,
    doc: UiDocument,
    shaper: TextShaper,
    pending: Option<PendingFrame>,
    stats: UiStats,
    /// Number of (re)builds performed (initial load + size changes).
    pub rebuilds: u64,
    report: Vec<String>,
}

impl UiScreen {
    /// Loads `screen` (`gw_main_tiles`, `maingame_16`, `pda.xml`, ...) for
    /// `width` x `height` physical pixels. The layout/draw list/textures are
    /// built on the CPU; call [`UiScreen::attach`] once the renderer exists.
    pub fn load(
        root: &str,
        screen: &str,
        lang: &str,
        width: u32,
        height: u32,
        cancel: &Cancel,
    ) -> Result<Self, String> {
        cancel.check()?;
        let _z = gwe_profiler::zone!("ui/load");
        let t_total = Instant::now();
        let root_path = Path::new(root);
        let gamedata = normalize_gamedata_root(root_path);

        // ---- resources ----------------------------------------------------
        let t0 = Instant::now();
        let mut resources = UiResources::load_with_lang(root_path, lang);
        let resources_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let probed = fill_real_texture_sizes(&mut resources, cancel)?;
        cancel.check()?;

        // ---- document -----------------------------------------------------
        let path = resolve_screen_path(&gamedata, screen)?;
        let doc = UiDocument::parse_file(&path);
        let mut report = Vec::new();
        report.push(format!(
            "ui document: {} ({} nodes, {} roots, {} errors, {} warnings)",
            path.display(),
            doc.node_count,
            doc.roots.len(),
            doc.errors.len(),
            doc.warnings.len()
        ));
        if let Some(e) = doc.errors.first() {
            report.push(format!("  parse error: {e}"));
        }
        let shaper = resources.text_shaper();

        let mut me = Self {
            screen: screen.to_string(),
            lang: lang.to_string(),
            width: width.max(1),
            height: height.max(1),
            resources,
            doc,
            shaper,
            pending: None,
            stats: UiStats::default(),
            rebuilds: 0,
            report,
        };
        let mut pending = me.build(Some(cancel))?;
        cancel.check()?;
        // Patch the timing / resource counters collected around the shared
        // build helper.
        pending.stats.resources_ms = resources_ms;
        pending.stats.total_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        me.stats = pending.stats.clone();
        me.pending = Some(pending);
        me.rebuilds = 1;
        if probed > 0 {
            me.report.push(format!(
                "ui textures: {probed} real DDS sizes probed into the descriptor catalog"
            ));
        }
        Ok(me)
    }

    pub fn screen_name(&self) -> &str {
        &self.screen
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> &UiStats {
        &self.stats
    }

    /// Application-layer memory snapshot for the unified memory report
    /// (plan 63 M2). The legacy `gwe-ui-xray` text shaper does not expose its
    /// cache counters yet, so text fields stay `None` (`unavailable`); the
    /// pending decoded textures / atlas pages are reported.
    pub fn memory_snapshot(&self) -> crate::stats_app::AppMemorySnapshot {
        let (textures, texture_bytes) = match self.pending.as_ref() {
            Some(p) => (
                p.textures.len() as u32,
                p.textures
                    .iter()
                    .map(|t| t.data.len() as u64)
                    .sum::<u64>(),
            ),
            None => (0, self.stats.rgba_bytes),
        };
        crate::stats_app::AppMemorySnapshot {
            ui_present: true,
            ui_atlas_pages: Some(self.stats.atlas_pages.min(u32::MAX as usize) as u32),
            ui_textures: Some(textures),
            ui_texture_bytes: Some(texture_bytes),
            ..crate::stats_app::AppMemorySnapshot::default()
        }
    }

    pub fn report_lines(&self) -> Vec<String> {
        let s = &self.stats;
        let mut out = self.report.clone();
        out.push(format!(
            "ui: screen '{}' (lang {}) | {}x{} | {} vertices, {} indices ({} triangles) | {} texture batches + {} text batches ({} draw cmds) | {} DDS textures decoded + {} atlas pages + {} missing (white 1x1), {:.1} MB rgba8 | glyph quads {} | build {:.1} ms (resources {:.1} ms, layout {:.1} ms, draw {:.1} ms, textures {:.1} ms) | rebuilds {} | warnings {}",
            s.screen,
            s.lang,
            s.width,
            s.height,
            s.vertices,
            s.indices,
            s.triangles,
            s.texture_batches,
            s.text_batches,
            s.texture_batches + s.text_batches,
            s.screen_textures,
            s.atlas_pages,
            s.missing_textures,
            s.rgba_bytes as f64 / (1024.0 * 1024.0),
            s.glyph_quads,
            s.total_ms,
            s.resources_ms,
            s.layout_ms,
            s.draw_ms,
            s.texture_ms,
            self.rebuilds,
            s.layout_warnings + s.draw_warnings
        ));
        out
    }

    /// Uploads the pending textures + UI frame to the renderer. Call once after
    /// the renderer is created (and again via [`UiScreen::ensure_size`] on a
    /// primary size change).
    pub fn attach(&mut self, renderer: &mut Renderer) -> Result<(), String> {
        let Some(pending) = self.pending.take() else {
            return Ok(());
        };
        self.upload(renderer, pending)
    }

    /// Rebuilds and re-uploads the screen when the renderer's primary target
    /// size changed. Returns `true` when a rebuild happened; a no-op otherwise
    /// (cheap per-frame call).
    pub fn ensure_size(&mut self, renderer: &mut Renderer) -> Result<bool, String> {
        let (w, h) = renderer.primary_size();
        if w == self.width && h == self.height {
            return Ok(false);
        }
        self.width = w.max(1);
        self.height = h.max(1);
        let t = Instant::now();
        let mut pending = self.build(None)?;
        pending.stats.total_ms = t.elapsed().as_secs_f64() * 1000.0;
        self.stats = pending.stats.clone();
        self.upload(renderer, pending)?;
        self.rebuilds += 1;
        Ok(true)
    }

    fn upload(&mut self, renderer: &mut Renderer, pending: PendingFrame) -> Result<(), String> {
        let _z = gwe_profiler::zone!("ui/attach");
        let PendingFrame {
            frame,
            textures,
            stats,
        } = pending;
        renderer
            .set_ui_textures(textures)
            .map_err(|e| format!("set_ui_textures: {e}"))?;
        if !frame.is_empty() {
            renderer
                .set_ui_frame(Some(frame))
                .map_err(|e| format!("set_ui_frame: {e}"))?;
        } else {
            log::warn!("ui screen '{}' produced an empty draw list", self.screen);
        }
        self.stats = stats;
        Ok(())
    }

    /// Lays out the document for the current size, shapes the text and builds
    /// the renderer frame + decoded textures.
    fn build(&mut self, cancel: Option<&Cancel>) -> Result<PendingFrame, String> {
        if let Some(cancel) = cancel {
            cancel.check()?;
        }
        let t_layout = Instant::now();
        let layout = self.doc.layout(&self.resources, self.width, self.height);
        let layout_ms = t_layout.elapsed().as_secs_f64() * 1000.0;

        let t_draw = Instant::now();
        let draw = layout.draw_list(&mut self.shaper);
        let draw_ms = t_draw.elapsed().as_secs_f64() * 1000.0;

        let t_tex = Instant::now();
        let gamedata = self.resources.gamedata.clone();

        // ---- resolve screen batch textures (decoded once per unique name) ---
        let mut tex_map: HashMap<String, u32> = HashMap::new();
        let mut textures: Vec<WorldTexture> = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        let mut missing_count: usize = 0;
        let mut decoded_bytes: u64 = 0;
        let mut white_index: Option<u32> = None;
        let tex_for = |name: &str,
                       textures: &mut Vec<WorldTexture>,
                       missing: &mut Vec<String>,
                       missing_count: &mut usize,
                       decoded_bytes: &mut u64,
                       white_index: &mut Option<u32>|
         -> u32 {
            let idx = match decode_ui_texture(&gamedata, name) {
                Ok((tex, _fmt)) => {
                    *decoded_bytes += tex.data.len() as u64;
                    let idx = textures.len() as u32;
                    textures.push(tex);
                    idx
                }
                Err(err) => {
                    *missing_count += 1;
                    if missing.len() < 8 {
                        missing.push(format!("{name}: {err}"));
                    }
                    if let Some(wi) = *white_index {
                        wi
                    } else {
                        let wi = textures.len() as u32;
                        textures.push(white_texture());
                        *white_index = Some(wi);
                        wi
                    }
                }
            };
            idx
        };

        let mut batches: Vec<UiBatch> = Vec::with_capacity(draw.batches.len() + draw.text_batches.len());
        for b in &draw.batches {
            let idx = match tex_map.get(&b.texture) {
                Some(&idx) => idx,
                None => {
                    if let Some(cancel) = cancel {
                        cancel.check()?;
                    }
                    let idx = tex_for(
                        &b.texture,
                        &mut textures,
                        &mut missing,
                        &mut missing_count,
                        &mut decoded_bytes,
                        &mut white_index,
                    );
                    tex_map.insert(b.texture.clone(), idx);
                    idx
                }
            };
            batches.push(UiBatch {
                index_range: b.index_range.clone(),
                texture: idx,
            });
        }
        let screen_texture_count = tex_map.len();

        // ---- text atlas pages (appended after the screen textures) ---------
        let atlas_base = textures.len() as u32;
        let pages = self.shaper.pages();
        for page in pages {
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            textures.push(WorldTexture::rgba8(
                page.width,
                page.height,
                page.pixels.clone(),
            ));
            decoded_bytes += page.pixels.len() as u64;
        }
        for tb in &draw.text_batches {
            let texture = atlas_base + tb.atlas_page;
            if (texture as usize) >= textures.len() {
                log::warn!(
                    "ui text batch references atlas page {} but only {} pages exist",
                    tb.atlas_page,
                    pages.len()
                );
                continue;
            }
            batches.push(UiBatch {
                index_range: tb.index_range.clone(),
                texture,
            });
        }
        let texture_ms = t_tex.elapsed().as_secs_f64() * 1000.0;

        // ---- convert to the renderer frame --------------------------------
        let vertices: Vec<UiVertex> = draw
            .vertices
            .iter()
            .map(|v| UiVertex {
                pos: v.pos,
                uv: v.uv,
                color: v.color,
                // Legacy XML UI (`gwe-ui-xray`) has no SDF metadata: plain
                // textured quads only (`radius = 0`, `mode = 0`).
                radius: 0.0,
                mode: 0,
            })
            .collect();
        let frame = UiFrame {
            vertices,
            indices: draw.indices.clone(),
            batches,
            clips: Vec::new(),
        };
        frame
            .validate(textures.len())
            .map_err(|e| format!("invalid ui frame: {e}"))?;

        let stats = UiStats {
            screen: self.screen.clone(),
            lang: self.lang.clone(),
            width: self.width,
            height: self.height,
            vertices: frame.vertices.len(),
            indices: frame.indices.len(),
            triangles: frame.triangle_count(),
            texture_batches: draw.batches.len(),
            text_batches: draw.text_batches.len(),
            glyph_quads: draw.glyph_quads,
            screen_textures: screen_texture_count,
            atlas_pages: pages.len(),
            missing_textures: missing_count,
            rgba_bytes: decoded_bytes,
            resources_ms: 0.0,
            layout_ms,
            draw_ms,
            texture_ms,
            total_ms: 0.0,
            layout_warnings: layout.warnings.len(),
            draw_warnings: draw.warnings.len(),
        };
        if missing_count > 0 {
            log::warn!(
                "ui screen '{}': {} texture(s) could not be decoded, using the white fallback: {}",
                self.screen,
                missing_count,
                missing.join("; ")
            );
        }
        for w in layout.warnings.iter().take(3).chain(draw.warnings.iter().take(3)) {
            log::debug!("ui '{}': {w}", self.screen);
        }

        Ok(PendingFrame {
            frame,
            textures,
            stats,
        })
    }
}

/// Resolves the screen XML under `<gamedata>/configs/ui`.
fn resolve_screen_path(gamedata: &Path, screen: &str) -> Result<PathBuf, String> {
    let ui_dir = gamedata.join("configs").join("ui");
    let mut candidates = Vec::with_capacity(2);
    let name = screen.trim();
    if name.to_ascii_lowercase().ends_with(".xml") {
        candidates.push(ui_dir.join(name));
    } else {
        candidates.push(ui_dir.join(format!("{name}.xml")));
        candidates.push(ui_dir.join(name));
    }
    for c in &candidates {
        if c.is_file() {
            return Ok(c.clone());
        }
    }
    Err(format!(
        "screen '{screen}' not found (tried {})",
        candidates
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Fills `TextureCatalog::dds_sizes` with the real DDS header dimensions for
/// every descriptor-referenced texture file that exists on disk, so the layout
/// derives UVs from the real image size. Returns the number of sizes probed.
fn fill_real_texture_sizes(resources: &mut UiResources, cancel: &Cancel) -> Result<usize, String> {
    cancel.check()?;
    let gamedata = resources.gamedata.clone();
    let files: Vec<String> = resources.textures.extents.keys().cloned().collect();
    let mut probed = 0usize;
    for file in files {
        cancel.check()?;
        if resources.textures.dds_sizes.contains_key(&file) {
            continue;
        }
        if let Some([w, h]) = probe_dds_size(&gamedata, &file) {
            resources.textures.dds_sizes.insert(file, [w, h]);
            probed += 1;
        }
    }
    Ok(probed)
}

/// Reads the width/height of a UI DDS file from its 20-byte header.
fn probe_dds_size(gamedata: &Path, name: &str) -> Option<[f32; 2]> {
    let rel = name.replace('\\', "/");
    let rel = rel.trim_start_matches('/');
    let path = gamedata
        .join("textures")
        .join(format!("{rel}.dds"));
    let mut file = fs::File::open(path).ok()?;
    let mut header = [0u8; 20];
    file.read_exact(&mut header).ok()?;
    if &header[0..4] != b"DDS " {
        return None;
    }
    let height = u32::from_le_bytes(header[12..16].try_into().ok()?);
    let width = u32::from_le_bytes(header[16..20].try_into().ok()?);
    if width > 0 && height > 0 {
        Some([width as f32, height as f32])
    } else {
        None
    }
}

/// `DDS_HEADER::dwSize` value of a valid header.
const DDS_HEADER_SIZE: u32 = 124;
/// Upper bound of one decoded RGBA8 UI texture (4096x4096x4 = 64 MiB).
pub(crate) const MAX_TEXTURE_RGBA_BYTES: u64 =
    (MAX_TEXTURE_DIM as u64) * (MAX_TEXTURE_DIM as u64) * 4;
/// Upper bound of a UI DDS input read into memory: one 4096x4096 RGBA8 image
/// plus a full mip chain (4/3) and header slack. Anything larger cannot be a
/// valid 4096-limited UI texture and is rejected before it is read (plan
/// 63 L4).
pub(crate) const MAX_DDS_INPUT_BYTES: u64 =
    MAX_TEXTURE_RGBA_BYTES * 4 / 3 + 4096;

/// Validates the DDS magic / header size / dimensions from a prefix (plan 63
/// L4) so an oversized or malformed file is rejected before the whole input
/// is read or parsed. Returns `(width, height)`.
fn validate_ui_dds_header(prefix: &[u8]) -> Result<(u32, u32), String> {
    if prefix.len() < 20 {
        return Err(format!(
            "dds header: file too short ({} bytes, need at least 20)",
            prefix.len()
        ));
    }
    if &prefix[0..4] != b"DDS " {
        return Err("dds header: bad magic (expected 'DDS ')".to_owned());
    }
    let header_size = u32::from_le_bytes([prefix[4], prefix[5], prefix[6], prefix[7]]);
    if header_size != DDS_HEADER_SIZE {
        return Err(format!(
            "dds header: DDS_HEADER size {header_size}, expected {DDS_HEADER_SIZE}"
        ));
    }
    let height = u32::from_le_bytes([prefix[12], prefix[13], prefix[14], prefix[15]]);
    let width = u32::from_le_bytes([prefix[16], prefix[17], prefix[18], prefix[19]]);
    if width == 0 || height == 0 {
        return Err(format!("unusable image {width}x{height}"));
    }
    if width > MAX_TEXTURE_DIM || height > MAX_TEXTURE_DIM {
        return Err(format!(
            "unusable image {width}x{height} (limit {MAX_TEXTURE_DIM})"
        ));
    }
    Ok((width, height))
}

/// Checked RGBA8 byte size of `w` x `h`; rejects dimensions over the texture
/// limit (plan 63 L4: post-transform size check before allocation/return).
pub(crate) fn checked_rgba_bytes(w: u32, h: u32) -> Result<usize, String> {
    if w > MAX_TEXTURE_DIM || h > MAX_TEXTURE_DIM {
        return Err(format!(
            "unusable image {w}x{h} (limit {MAX_TEXTURE_DIM})"
        ));
    }
    let bytes = (w as u64)
        .checked_mul(h as u64)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| format!("image size overflow {w}x{h}"))?;
    if bytes > MAX_TEXTURE_RGBA_BYTES {
        return Err(format!(
            "image {w}x{h} needs {bytes} bytes (limit {MAX_TEXTURE_RGBA_BYTES})"
        ));
    }
    usize::try_from(bytes).map_err(|_| format!("image {w}x{h} size does not fit usize"))
}

/// Decodes one UI DDS texture (`<gamedata>/textures/<name>.dds`) into RGBA8.
pub(crate) fn decode_ui_texture(gamedata: &Path, name: &str) -> Result<(WorldTexture, String), String> {
    let rel = name.replace('\\', "/");
    let rel = rel.trim_start_matches('/');
    let path = gamedata.join("textures").join(format!("{rel}.dds"));
    let mut file = fs::File::open(&path).map_err(|e| format!("read: {e}"))?;
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_len > MAX_DDS_INPUT_BYTES {
        return Err(format!(
            "dds input {file_len} bytes exceeds limit {MAX_DDS_INPUT_BYTES}"
        ));
    }
    // Early header check before the rest of the file is read / decoded
    // (plan 63 L4): magic, header size, dimensions and the parseable header.
    let mut prefix = [0u8; DDS_PREFIX_BYTES];
    let mut have = 0usize;
    while have < prefix.len() {
        match file.read(&mut prefix[have..]) {
            Ok(0) => break,
            Ok(n) => have += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read header: {e}")),
        }
    }
    let (hdr_w, hdr_h) = validate_ui_dds_header(&prefix[..have])?;
    let expected_rgba = checked_rgba_bytes(hdr_w, hdr_h)?;
    let header = DdsFile::parse_header(&prefix[..have])
        .map_err(|e| format!("parse header: {e}"))?;
    if (header.width(), header.height()) != (hdr_w, hdr_h) {
        return Err(format!(
            "dds header mismatch {}x{} vs {hdr_w}x{hdr_h}",
            header.width(),
            header.height()
        ));
    }
    // Read the rest with a hard cap (guards against the file growing after
    // the metadata check) into a fallibly reserved buffer.
    let remaining_cap = MAX_DDS_INPUT_BYTES.saturating_sub(have as u64) as usize;
    let mut bytes: Vec<u8> = Vec::new();
    bytes
        .try_reserve_exact(file_len.min(MAX_DDS_INPUT_BYTES) as usize)
        .map_err(|_| format!("dds input allocation failed ({file_len} bytes)"))?;
    bytes.extend_from_slice(&prefix[..have]);
    let mut rest = (&mut file).take(remaining_cap as u64 + 1);
    rest.read_to_end(&mut bytes)
        .map_err(|e| format!("read: {e}"))?;
    if bytes.len() as u64 > MAX_DDS_INPUT_BYTES {
        return Err(format!(
            "dds input exceeds limit {MAX_DDS_INPUT_BYTES} bytes while reading"
        ));
    }
    let mut dds = DdsFile::parse(&bytes).map_err(|e| format!("parse: {e}"))?;
    let (w, h) = (dds.width(), dds.height());
    let format_desc = dds.format_desc.clone();
    let decode_note = dds.decode_note.clone();
    let Some(rgba8) = dds.rgba8.take() else {
        return Err(format!(
            "no decoded pixels ({format_desc}){}",
            decode_note
                .map(|n| format!(": {n}"))
                .unwrap_or_default()
        ));
    };
    // Post-transform checks: dimensions must not have changed, decoded bytes
    // must equal the checked RGBA8 size of the header dimensions.
    let expected = checked_rgba_bytes(w, h)?;
    if (w, h) != (hdr_w, hdr_h) || expected != expected_rgba {
        return Err(format!(
            "dds decoded dimensions changed {hdr_w}x{hdr_h} -> {w}x{h}"
        ));
    }
    if rgba8.len() != expected {
        return Err(format!(
            "unusable image {w}x{h} ({} bytes, expected {expected}, {format_desc})",
            rgba8.len()
        ));
    }
    Ok((WorldTexture::rgba8(w, h, rgba8), format_desc))
}

/// Shared 1x1 white fallback for unresolved/missing UI textures.
pub(crate) fn white_texture() -> WorldTexture {
    WorldTexture::rgba8(1, 1, vec![255, 255, 255, 255])
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = r"D:\Games\GlobalWarRust";

    #[test]
    fn probe_and_decode_real_ui_dds() {
        if !Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        let gamedata = normalize_gamedata_root(Path::new(ROOT));
        // Main menu background tile (`ui\gw_menu\canvas`, DXT1 1672x944).
        let size = probe_dds_size(&gamedata, r"ui\gw_menu\canvas").expect("probe canvas header");
        assert!(size[0] >= 1024.0 && size[1] >= 512.0, "canvas size {size:?}");
        let (tex, fmt) = decode_ui_texture(&gamedata, r"ui\gw_menu\canvas").expect("decode canvas");
        assert!(tex.is_valid(), "decoded canvas invalid");
        assert_eq!(tex.width as f32, size[0]);
        assert_eq!(tex.height as f32, size[1]);
        assert!(!fmt.is_empty());
        // A missing texture is a clean error, not a panic.
        assert!(decode_ui_texture(&gamedata, r"ui\__no_such_texture__").is_err());
    }

    #[test]
    fn cancelled_ui_does_not_open_a_screen_or_build_fallbacks() {
        let cancel = Cancel::default();
        cancel.cancel();
        let err = UiScreen::load("", "missing", "rus", 1, 1, &cancel).err();
        assert_eq!(err.as_deref(), Some("load cancelled"));
    }

    #[test]
    fn real_screen_builds_and_validates() {
        if !Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        let screen = UiScreen::load(ROOT, "gw_main_tiles", "rus", 1280, 720, &Cancel::default())
            .expect("load gw_main_tiles");
        let s = screen.stats();
        assert_eq!((s.width, s.height), (1280, 720));
        assert!(s.vertices > 0, "empty vertex buffer");
        assert!(s.texture_batches > 0 || s.text_batches > 0);
        assert!(s.screen_textures > 0, "no screen textures resolved");
        // Every batch range must stay inside the index buffer.
        let pending = screen.pending.as_ref().expect("pending frame");
        assert!(!pending.frame.is_empty());
        assert!(pending.frame.validate(pending.textures.len()).is_ok());
        let total = pending.textures.len();
        assert_eq!(total, s.screen_textures + s.atlas_pages + usize::from(s.missing_textures > 0));
    }

    #[test]
    fn missing_screen_is_an_error() {
        if !Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        let err = UiScreen::load(ROOT, "__no_such_screen__", "rus", 640, 480, &Cancel::default()).err();
        assert!(err.is_some());
        assert!(err.unwrap().contains("not found"));
    }

    /// Synthetic DDS header (magic + 124-byte header size + dimensions).
    fn dds_header(w: u32, h: u32) -> Vec<u8> {
        let mut hdr = vec![0u8; 148];
        hdr[0..4].copy_from_slice(b"DDS ");
        hdr[4..8].copy_from_slice(&124u32.to_le_bytes());
        hdr[8..12].copy_from_slice(&0x1u32.to_le_bytes());
        hdr[12..16].copy_from_slice(&h.to_le_bytes());
        hdr[16..20].copy_from_slice(&w.to_le_bytes());
        hdr
    }

    #[test]
    fn dds_header_is_checked_before_parsing_pixels() {
        // Valid dimensions inside the 4096 limit.
        assert_eq!(
            validate_ui_dds_header(&dds_header(1024, 512)).unwrap(),
            (1024, 512)
        );
        assert_eq!(
            validate_ui_dds_header(&dds_header(4096, 4096)).unwrap(),
            (4096, 4096)
        );
        // Bad magic / short prefix / zero / oversized dimensions.
        let mut bad = dds_header(64, 64);
        bad[0] = b'X';
        assert!(validate_ui_dds_header(&bad).unwrap_err().contains("magic"));
        assert!(validate_ui_dds_header(&dds_header(64, 64)[..8]).is_err());
        assert!(validate_ui_dds_header(&dds_header(0, 64)).is_err());
        let err = validate_ui_dds_header(&dds_header(8192, 8192)).unwrap_err();
        assert!(err.contains("8192x8192") && err.contains("limit 4096"), "{err}");
        // One pixel over the limit is rejected too.
        assert!(validate_ui_dds_header(&dds_header(4097, 1)).is_err());
    }

    #[test]
    fn dds_size_limits_and_checked_rgba_boundaries() {
        assert_eq!(
            checked_rgba_bytes(4096, 4096).unwrap(),
            4096 * 4096 * 4
        );
        assert!(checked_rgba_bytes(4097, 1).is_err());
        assert!(checked_rgba_bytes(u32::MAX, u32::MAX).is_err());
        // The input cap admits a 4096x4096 RGBA8 image plus a mip chain and
        // header slack, and stays well below a 128 MiB doubled buffer.
        assert!(MAX_DDS_INPUT_BYTES >= MAX_TEXTURE_RGBA_BYTES + 128);
        assert!(MAX_DDS_INPUT_BYTES < 100 * 1024 * 1024);
    }

    #[test]
    fn decode_rejects_oversized_dds_from_its_header_without_reading_it() {
        let dir = std::env::temp_dir().join(format!(
            "gwe-ui-app-dds-l4-{}",
            std::process::id()
        ));
        let tex_dir = dir.join("gamedata").join("textures");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&tex_dir).expect("create temp textures");
        // Only the 148-byte header of an 8192x8192 image: a decoder that
        // parsed/allocated before checking would need 256 MiB for the pixels.
        fs::write(tex_dir.join("huge.dds"), dds_header(8192, 8192)).expect("write huge header");
        let gamedata = dir.join("gamedata");
        let err = decode_ui_texture(&gamedata, "huge").unwrap_err();
        assert!(err.contains("8192x8192"), "{err}");
        // Missing files still give a clean error.
        assert!(decode_ui_texture(&gamedata, "__nope__").is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
