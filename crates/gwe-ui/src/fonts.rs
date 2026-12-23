//! Font section book (`configs/fonts.ltx`) and font face file lookup.
//!
//! GW font sizes are resolution-dependent like in X-Ray (`CGameFont::Prepare`):
//! `px = size * (screen_height / 900) * size_scale * aspect_scale * text_scale`,
//! where `text_scale` is the global `g_text_scale` (0.85) unless the section
//! opts out with `use_ui_text_scale = false`, and `aspect_scale` applies
//! `fit_aspect` (dossier/HUD fonts designed for 16:9 canvases).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::ltx::LtxDocument;

pub const DEFAULT_TEXT_SCALE: f32 = 0.85;

#[derive(Clone, Debug)]
pub struct FontDef {
    pub section: String,
    /// Font family (`name = ...` in ltx).
    pub family: String,
    pub size: f32,
    pub size_scale: f32,
    pub letter_spacing: f32,
    pub fit_aspect: f32,
    pub use_ui_text_scale: bool,
    pub line_spacing: f32,
    pub opentype: bool,
    pub shader: String,
}

#[derive(Clone, Debug, Default)]
pub struct FontBook {
    defs: HashMap<String, FontDef>,
    family_files: HashMap<String, PathBuf>,
    /// Family names referenced by sections but without a TTF/OTF file.
    pub missing_families: Vec<String>,
    pub sections: usize,
    pub warnings: Vec<String>,
    pub font_dir: Option<PathBuf>,
}

impl FontBook {
    /// Load `configs/fonts.ltx` and map font families to files in
    /// `fonts/<lang>/` (with `fonts/eng/` and `fonts/` fallbacks).
    pub fn load(root: &Path, lang: &str) -> Self {
        let gamedata = crate::normalize_gamedata_root(root);
        let mut book = FontBook::default();
        let ltx_path = gamedata.join("configs").join("fonts.ltx");
        let ltx = LtxDocument::load_file(&ltx_path);
        book.warnings.extend(ltx.warnings.iter().cloned());
        book.sections = ltx.order.len();

        // Files first.
        let mut font_dirs: Vec<PathBuf> = Vec::new();
        let lang_dir = gamedata.join("fonts").join(lang);
        font_dirs.push(lang_dir.clone());
        book.font_dir = if lang_dir.is_dir() {
            Some(lang_dir)
        } else if gamedata.join("fonts").is_dir() {
            Some(gamedata.join("fonts"))
        } else {
            None
        };
        if lang != "eng" {
            font_dirs.push(gamedata.join("fonts").join("eng"));
        }
        font_dirs.push(gamedata.join("fonts"));
        for dir in font_dirs {
            scan_font_dir(&dir, &mut book.family_files);
        }

        // Built-in aliases from CUIXmlInitBase::ResolveFont that are not
        // present as sections in the current fonts.ltx.
        let mut alias_lookup: HashMap<String, String> = HashMap::new();
        for (alias, target) in [
            ("menu", "hud_font_menu"),
            ("arial_12", "ui_font_arial_12"),
            ("stat", "stat_font"),
            ("small", "stat_font"),
            ("medium", "hud_font_medium"),
        ] {
            if ltx.section(alias).is_none() && ltx.section(target).is_some() {
                alias_lookup.insert(alias.to_string(), target.to_string());
            }
        }

        let mut names: Vec<String> = ltx.order.clone();
        for alias in alias_lookup.keys() {
            names.push(alias.clone());
        }
        for name in names {
            let lookup_name = alias_lookup.get(&name).map(String::as_str).unwrap_or(name.as_str());
            let values = ltx.resolve(lookup_name);
            if values.is_empty() {
                continue;
            }
            let family = values
                .get("name")
                .cloned()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| name.clone());
            let size = values
                .get("size")
                .and_then(|v| v.trim().parse::<f32>().ok())
                .map(|v| v.trunc().max(1.0))
                .unwrap_or(14.0);
            let size_scale = parse_f32(&values, "size_scale", 1.0);
            let size_scale = if size_scale <= 0.0 { 1.0 } else { size_scale };
            let letter_spacing = parse_f32(&values, "letter_spacing", 0.0);
            let fit_aspect = parse_f32(&values, "fit_aspect", 0.0);
            let line_spacing = parse_f32(&values, "line_spacing", 1.0);
            let use_ui_text_scale = values
                .get("use_ui_text_scale")
                .map(|v| parse_bool(v, true))
                .unwrap_or(true);
            let opentype = values
                .get("opentype")
                .map(|v| parse_bool(v, false))
                .unwrap_or(false);
            let shader = values.get("shader").cloned().unwrap_or_default();
            let def = FontDef {
                section: name.clone(),
                family,
                size,
                size_scale,
                letter_spacing,
                fit_aspect,
                use_ui_text_scale,
                line_spacing: if line_spacing > 0.0 { line_spacing } else { 1.0 },
                opentype,
                shader,
            };
            let key = name.to_ascii_lowercase();
            if book.lookup_file(&def.family).is_none() {
                let missing = def.family.to_ascii_lowercase();
                if !book.missing_families.contains(&missing) {
                    book.missing_families.push(missing);
                }
            }
            book.defs.insert(key, def);
        }
        book
    }

    pub fn get(&self, name: &str) -> Option<&FontDef> {
        self.defs
            .get(name)
            .or_else(|| self.defs.get(&name.to_ascii_lowercase()))
    }

    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &FontDef)> {
        self.defs.iter().map(|(k, v)| (k.as_str(), v))
    }

    fn lookup_file(&self, family: &str) -> Option<&PathBuf> {
        let key = family.to_ascii_lowercase();
        self.family_files.get(&key)
    }

    pub fn file_for(&self, family: &str) -> Option<&Path> {
        self.lookup_file(family).map(|p| p.as_path())
    }

    /// Global text scale factor (`g_text_scale` in X-Ray).
    pub fn text_scale(def: &FontDef) -> f32 {
        if def.use_ui_text_scale {
            DEFAULT_TEXT_SCALE
        } else {
            1.0
        }
    }

    /// Rasterized glyph height in target screen pixels for a target
    /// resolution `width x height`.
    pub fn px_size(&self, def: &FontDef, width: u32, height: u32) -> f32 {
        let h = height as f32;
        let res_scale = if height > 0 { h / 900.0 } else { 1.0 };
        let aspect_scale = if def.fit_aspect > 0.0 && width > 0 && height > 0 {
            let aspect = width as f32 / h;
            (aspect / def.fit_aspect).min(1.0)
        } else {
            1.0
        };
        let px = def.size * res_scale * def.size_scale * aspect_scale * Self::text_scale(def);
        if !px.is_finite() || px < 1.0 {
            def.size.max(1.0)
        } else {
            px
        }
    }

    /// Letter spacing in rasterized pixels.
    pub fn letter_spacing_px(&self, def: &FontDef) -> f32 {
        def.letter_spacing * Self::text_scale(def)
    }
}

fn parse_f32(values: &HashMap<String, String>, key: &str, default: f32) -> f32 {
    values
        .get(key)
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(default)
}

fn parse_bool(value: &str, default: bool) -> bool {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => true,
        "0" | "false" | "no" => false,
        "" => default,
        _ => default,
    }
}

fn scan_font_dir(dir: &Path, out: &mut HashMap<String, PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for path in entries {
        if !path.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        if !matches!(ext.as_deref(), Some("ttf") | Some("otf")) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let key = stem.to_ascii_lowercase();
        // Earlier directories have priority (language dir before eng before root).
        out.entry(key).or_insert(path);
    }
}

/// Families referenced by sections but without font files (for diagnostics).
pub fn missing_family_list(book: &FontBook) -> Vec<String> {
    let mut set: HashSet<String> = book.missing_families.iter().cloned().collect();
    let mut v: Vec<String> = set.drain().collect();
    v.sort();
    v
}
