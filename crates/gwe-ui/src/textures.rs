//! UI texture descriptor catalog and named color definitions.
//!
//! * `configs/ui/textures_descr/*.xml`: `<file name="ui\..."><texture id="..."
//!   x y width height /></file>`. An id maps to a texture file plus a pixel
//!   sub-rectangle (atlas cell). A second id with the same name overrides the
//!   first (X-Ray `ParseShTexInfo(..., override = true)`).
//! * `configs/ui/color_defs.xml`: `<colors><color name="..." r g b a? />`.
//!
//! UI texture DDS files are not present in the trimmed test copy, so actual
//! texture dimensions are probed from DDS headers when available and otherwise
//! inferred from the largest used rectangle of each file (documented in the
//! crate README/report).

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::xml::{UiDocument, UiNode};

#[derive(Clone, Debug, Default)]
pub struct TexInfo {
    pub file: String,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl TexInfo {
    pub fn rect(&self) -> [f32; 4] {
        [self.x, self.y, self.width, self.height]
    }
}

#[derive(Clone, Debug, Default)]
pub struct TextureCatalog {
    entries: HashMap<String, TexInfo>,
    /// Largest used extent per texture file (fallback texture size).
    pub extents: HashMap<String, [f32; 2]>,
    /// Real DDS dimensions when the texture file exists on disk.
    pub dds_sizes: HashMap<String, [f32; 2]>,
    pub files_loaded: usize,
    pub entries_loaded: usize,
    pub duplicates: usize,
    pub warnings: Vec<String>,
    probe_cache: RefCell<HashMap<String, Option<[f32; 2]>>>,
}

impl TextureCatalog {
    pub fn load(root: &Path) -> Self {
        let gamedata = crate::normalize_gamedata_root(root);
        let mut catalog = TextureCatalog::default();
        let dir = gamedata.join("configs").join("ui").join("textures_descr");
        let mut files: Vec<PathBuf> = match fs::read_dir(&dir) {
            Ok(rd) => rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.eq_ignore_ascii_case("xml"))
                            .unwrap_or(false)
                })
                .collect(),
            Err(e) => {
                catalog
                    .warnings
                    .push(format!("cannot read textures_descr: {e}"));
                return catalog;
            }
        };
        files.sort();
        for path in files {
            let doc = UiDocument::parse_file(&path);
            catalog.files_loaded += 1;
            for err in &doc.errors {
                catalog.warnings.push(format!("textures_descr: {err}"));
            }
            for root in &doc.roots {
                collect_descr(root, &mut catalog);
            }
        }
        catalog
    }

    pub fn lookup(&self, id: &str) -> Option<&TexInfo> {
        self.entries.get(id)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Pixel dimensions of a texture file: real DDS header if present on disk,
    /// otherwise the inferred maximum extent of its descriptor rectangles.
    pub fn texture_size(&self, gamedata: &Path, texture_file: &str) -> Option<[f32; 2]> {
        if let Some(size) = self.dds_sizes.get(texture_file) {
            return Some(*size);
        }
        if let Some(size) = self.extents.get(texture_file) {
            return Some(*size);
        }
        if let Some(size) = self.probe_dds(gamedata, texture_file) {
            return Some(size);
        }
        None
    }

    fn probe_dds(&self, gamedata: &Path, texture_file: &str) -> Option<[f32; 2]> {
        if let Some(cached) = self.probe_cache.borrow().get(texture_file) {
            return *cached;
        }
        let result = probe_dds_file(gamedata, texture_file);
        self.probe_cache
            .borrow_mut()
            .insert(texture_file.to_string(), result);
        result
    }
}

fn collect_descr(node: &UiNode, catalog: &mut TextureCatalog) {
    if node.tag == "file" {
        if let Some(name) = node.attr("name") {
            let file = normalize_tex_name(name);
            for tex in node.children_named("texture") {
                let Some(id) = tex.attr("id") else { continue };
                let info = TexInfo {
                    file: file.clone(),
                    x: tex.attr_f32("x").unwrap_or(0.0),
                    y: tex.attr_f32("y").unwrap_or(0.0),
                    width: tex.attr_f32("width").unwrap_or(0.0),
                    height: tex.attr_f32("height").unwrap_or(0.0),
                };
                let mx = info.x + info.width;
                let my = info.y + info.height;
                let extent = catalog.extents.entry(file.clone()).or_insert([0.0, 0.0]);
                extent[0] = extent[0].max(mx);
                extent[1] = extent[1].max(my);
                if catalog.entries.insert(id.to_string(), info).is_some() {
                    catalog.duplicates += 1;
                } else {
                    catalog.entries_loaded += 1;
                }
            }
        }
    }
    for child in &node.children {
        collect_descr(child, catalog);
    }
}

pub fn normalize_tex_name(name: &str) -> String {
    name.trim().replace('/', "\\")
}

fn probe_dds_file(gamedata: &Path, texture_file: &str) -> Option<[f32; 2]> {
    let rel = texture_file.replace('\\', "/");
    let rel = rel.trim_start_matches('/');
    let path = gamedata.join("textures").join(format!("{rel}.dds"));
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

/// Named colors from `configs/ui/color_defs.xml`.
#[derive(Clone, Debug, Default)]
pub struct ColorDefs {
    colors: HashMap<String, [u8; 4]>,
    pub count: usize,
    pub warnings: Vec<String>,
}

impl ColorDefs {
    pub fn load(root: &Path) -> Self {
        let gamedata = crate::normalize_gamedata_root(root);
        let mut defs = ColorDefs::default();
        let path = gamedata.join("configs").join("ui").join("color_defs.xml");
        if !path.is_file() {
            return defs;
        }
        let doc = UiDocument::parse_file(&path);
        for err in &doc.errors {
            defs.warnings.push(format!("color_defs: {err}"));
        }
        for root in &doc.roots {
            collect_colors(root, &mut defs);
        }
        defs
    }

    pub fn get(&self, name: &str) -> Option<[u8; 4]> {
        self.colors.get(name).copied()
    }

    pub fn is_empty(&self) -> bool {
        self.colors.is_empty()
    }
}

fn collect_colors(node: &UiNode, defs: &mut ColorDefs) {
    if node.tag == "color" {
        if let Some(name) = node.attr("name") {
            let r = node.attr_f32("r").unwrap_or(0.0).clamp(0.0, 255.0) as u8;
            let g = node.attr_f32("g").unwrap_or(0.0).clamp(0.0, 255.0) as u8;
            let b = node.attr_f32("b").unwrap_or(0.0).clamp(0.0, 255.0) as u8;
            let a = node.attr_f32("a").unwrap_or(255.0).clamp(0.0, 255.0) as u8;
            if defs.colors.insert(name.to_string(), [r, g, b, a]).is_none() {
                defs.count += 1;
            }
        }
    }
    for child in &node.children {
        collect_colors(child, defs);
    }
}
