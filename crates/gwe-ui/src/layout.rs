//! UI resource bundle and X-Ray UI layout engine.
//!
//! Layout coordinates are kept in the X-Ray base canvas (1024x768), then
//! converted to target screen pixels (`scale_x = width / 1024`,
//! `scale_y = height / 768`).  Text is not rasterized here: the layout stores
//! text runs and boxes, and [`draw::UiDrawList`] shaping happens in
//! [`UiLayout::draw_list`](crate::draw).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::atlas::TextShaper;
use crate::fonts::FontBook;
use crate::strings::StringTable;
use crate::textures::{ColorDefs, TexInfo, TextureCatalog};
use crate::xml::{UiDocument, UiNode};

pub const UI_BASE_WIDTH: f32 = 1024.0;
pub const UI_BASE_HEIGHT: f32 = 768.0;

#[derive(Clone, Debug)]
pub struct UiResources {
    /// Normalized `gamedata` directory.
    pub gamedata: PathBuf,
    pub lang: String,
    pub strings: StringTable,
    pub fonts: FontBook,
    pub textures: TextureCatalog,
    pub colors: ColorDefs,
    pub warnings: Vec<String>,
}

impl UiResources {
    pub fn load(root: &Path) -> Self {
        Self::load_with_lang(root, "rus")
    }

    pub fn load_with_lang(root: &Path, lang: &str) -> Self {
        let gamedata = crate::normalize_gamedata_root(root);
        let strings = if lang == "eng" {
            StringTable::load(&gamedata, lang)
        } else {
            StringTable::load_with_fallback(&gamedata, lang, "eng")
        };
        let fonts = FontBook::load(&gamedata, lang);
        let textures = TextureCatalog::load(&gamedata);
        let colors = ColorDefs::load(&gamedata);
        let mut warnings = Vec::new();
        warnings.extend(strings.warnings.iter().cloned());
        warnings.extend(fonts.warnings.iter().cloned());
        warnings.extend(textures.warnings.iter().cloned());
        warnings.extend(colors.warnings.iter().cloned());
        Self {
            gamedata,
            lang: lang.to_string(),
            strings,
            fonts,
            textures,
            colors,
            warnings,
        }
    }

    pub fn text_shaper(&self) -> TextShaper {
        TextShaper::new(&self.fonts)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HAlign {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VAlign {
    Top,
    Center,
    Bottom,
}

#[derive(Clone, Debug)]
pub struct TextRun {
    pub text: String,
    /// Normalized straight RGBA, 0..=1.
    pub color: [f32; 4],
}

/// One textured quad in the texture layer (screen pixels, UV 0..1).
#[derive(Clone, Debug)]
pub struct TextureQuad {
    pub texture: String,
    pub pos: [f32; 2],
    pub size: [f32; 2],
    pub uv_min: [f32; 2],
    pub uv_max: [f32; 2],
    pub color: [f32; 4],
}

/// One text block waiting for shaping in the text layer.
#[derive(Clone, Debug)]
pub struct TextItem {
    /// Top-left of the text box in screen pixels (already includes x/y offset).
    pub pos: [f32; 2],
    pub box_size: [f32; 2],
    pub runs: Vec<TextRun>,
    pub font_family: String,
    pub font_section: String,
    pub px: f32,
    pub letter_spacing: f32,
    pub align: HAlign,
    pub valign: VAlign,
    /// `complex_mode=1`: newline handling + word wrap by box width.
    pub wrap: bool,
}

impl TextItem {
    pub fn plain_text(&self) -> String {
        self.runs.iter().map(|r| r.text.as_str()).collect()
    }
}

#[derive(Clone, Debug)]
pub struct UiLayout {
    pub width: u32,
    pub height: u32,
    pub scale_x: f32,
    pub scale_y: f32,
    pub quads: Vec<TextureQuad>,
    pub texts: Vec<TextItem>,
    pub warnings: Vec<String>,
}

impl UiLayout {
    pub fn quad_count(&self) -> usize {
        self.quads.len()
    }

    pub fn text_count(&self) -> usize {
        self.texts.len()
    }
}

impl UiDocument {
    /// Layout all top-level roots over the full 1024x768 base canvas, scaled
    /// to `width x height` screen pixels.
    pub fn layout(&self, resources: &UiResources, width: u32, height: u32) -> UiLayout {
        let mut state = LayoutState::new(resources, width, height);
        for root in &self.roots {
            collect_texture_extents(root, &mut state.inferred);
        }
        for root in &self.roots {
            state.walk_node(root, [0.0, 0.0], [UI_BASE_WIDTH, UI_BASE_HEIGHT]);
        }
        state.layout
    }

    /// Layout one top-level root only (useful for multi-root fragments).
    pub fn layout_root(
        &self,
        resources: &UiResources,
        root_index: usize,
        width: u32,
        height: u32,
    ) -> UiLayout {
        let mut state = LayoutState::new(resources, width, height);
        if let Some(root) = self.roots.get(root_index) {
            collect_texture_extents(root, &mut state.inferred);
            state.walk_node(root, [0.0, 0.0], [UI_BASE_WIDTH, UI_BASE_HEIGHT]);
        }
        state.layout
    }
}

#[derive(Clone, Copy, Debug)]
struct BoxB {
    pos: [f32; 2],
    size: [f32; 2],
}

struct LayoutState<'a> {
    res: &'a UiResources,
    layout: UiLayout,
    inferred: HashMap<String, [f32; 2]>,
    warned: HashSet<String>,
}

impl<'a> LayoutState<'a> {
    fn new(res: &'a UiResources, width: u32, height: u32) -> Self {
        Self {
            res,
            layout: UiLayout {
                width,
                height,
                scale_x: width as f32 / UI_BASE_WIDTH,
                scale_y: height as f32 / UI_BASE_HEIGHT,
                quads: Vec::new(),
                texts: Vec::new(),
                warnings: Vec::new(),
            },
            inferred: HashMap::new(),
            warned: HashSet::new(),
        }
    }

    fn warn_once(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        if self.warned.insert(msg.clone()) {
            self.layout.warnings.push(msg);
        }
    }

    fn screen_pos(&self, p: [f32; 2]) -> [f32; 2] {
        [p[0] * self.layout.scale_x, p[1] * self.layout.scale_y]
    }

    fn screen_size(&self, s: [f32; 2]) -> [f32; 2] {
        [s[0] * self.layout.scale_x, s[1] * self.layout.scale_y]
    }

    fn walk_node(&mut self, node: &UiNode, parent_origin: [f32; 2], parent_size: [f32; 2]) {
        let is_transparent_container = (node.tag == "w" || node.tag == "window")
            && !node.has_attr("x")
            && !node.has_attr("y")
            && !node.has_attr("width")
            && !node.has_attr("height");
        if is_transparent_container {
            self.walk_children(node, parent_origin, parent_size);
            return;
        }

        let x = node.attr_f32("x").unwrap_or(0.0);
        let y = node.attr_f32("y").unwrap_or(0.0);
        let w = node.attr_f32("width").unwrap_or(0.0);
        let h = node.attr_f32("height").unwrap_or(0.0);
        let alignment = node.attr("alignment").map(str::trim).unwrap_or("");
        let local = match alignment {
            "c" => [x - w * 0.5, y - h * 0.5],
            "r" => [UI_BASE_WIDTH - w, y],
            "t" => [x, 0.0],
            "b" => [x, UI_BASE_HEIGHT - h],
            _ => [x, y],
        };
        let abs_pos = [parent_origin[0] + local[0], parent_origin[1] + local[1]];
        let box_b = BoxB {
            pos: abs_pos,
            size: [w, h],
        };

        self.draw_node(node, box_b);
        self.walk_children(node, abs_pos, [w, h]);
    }

    fn walk_children(&mut self, node: &UiNode, origin: [f32; 2], size: [f32; 2]) {
        for child in &node.children {
            if is_special_child(child) {
                continue;
            }
            self.walk_node(child, origin, size);
        }
    }

    fn draw_node(&mut self, node: &UiNode, box_b: BoxB) {
        // Texture: <texture> first, otherwise the enabled state texture of a
        // button-like window (<texture_e>, then t/h/d).
        let mut tex_child: Option<&UiNode> = node
            .children
            .iter()
            .find(|c| c.tag == "texture" && !c.text.trim().is_empty());
        if tex_child.is_none() {
            for tag in ["texture_e", "texture_t", "texture_h", "texture_d", "texture_b"] {
                if let Some(c) = node
                    .children
                    .iter()
                    .find(|c| c.tag == tag && !c.text.trim().is_empty())
                {
                    tex_child = Some(c);
                    break;
                }
            }
        }
        if let Some(tex) = tex_child {
            self.push_texture_quad(node, tex, box_b);
        }

        for style in node
            .children
            .iter()
            .filter(|c| c.tag == "text" && c.children.is_empty())
        {
            self.push_text_item(node, style, box_b);
        }

        if is_unsupported_container(node) && (box_b.size[0] > 0.0 || box_b.size[1] > 0.0) {
            let tag = node.tag.clone();
            self.warn_once(format!(
                "unsupported node <{tag}>: only background texture and text style are rendered"
            ));
        }
    }

    fn push_texture_quad(&mut self, node: &UiNode, tex: &UiNode, box_b: BoxB) {
        let raw_name = tex.text.trim();
        if raw_name.is_empty() {
            return;
        }
        let color = self.color_from_node(tex, [1.0, 1.0, 1.0, 1.0]);
        let stretch = node.attr_flag("stretch").unwrap_or(false)
            || (node.attr("stretch").is_none() && tex.attr_flag("stretch").unwrap_or(false));

        let Some(resolved) = self.resolve_texture(tex, box_b.size) else {
            return;
        };
        let size_base = if stretch {
            if box_b.size[0] > 0.0 && box_b.size[1] > 0.0 {
                box_b.size
            } else {
                resolved.natural
            }
        } else if resolved.natural[0] > 0.0 && resolved.natural[1] > 0.0 {
            resolved.natural
        } else {
            box_b.size
        };
        if size_base[0] <= 0.0 || size_base[1] <= 0.0 {
            return;
        }
        let pos = self.screen_pos(box_b.pos);
        let size = self.screen_size(size_base);
        self.layout.quads.push(TextureQuad {
            texture: resolved.texture,
            pos,
            size,
            uv_min: resolved.uv_min,
            uv_max: resolved.uv_max,
            color,
        });
    }

    fn resolve_texture(
        &mut self,
        tex: &UiNode,
        node_size_b: [f32; 2],
    ) -> Option<ResolvedTexture> {
        let raw = tex.text.trim();
        if let Some(info) = self.res.textures.lookup(raw) {
            let file = info.file.clone();
            let rect = info.clone();
            let size = self
                .res
                .textures
                .texture_size(&self.res.gamedata, &file)
                .or_else(|| self.inferred.get(&file).copied())
                .unwrap_or([rect.x + rect.width, rect.y + rect.height]);
            let (uv_min, uv_max) = rect_to_uv(&rect, size);
            return Some(ResolvedTexture {
                texture: file,
                uv_min,
                uv_max,
                natural: [rect.width, rect.height],
            });
        }

        // Direct texture path (`ui\gw_menu\canvas`).
        let name = crate::textures::normalize_tex_name(raw);
        let rx = tex.attr_f32("x").unwrap_or(0.0);
        let ry = tex.attr_f32("y").unwrap_or(0.0);
        let rw = tex.attr_f32("width");
        let rh = tex.attr_f32("height");
        let has_rect = matches!((rw, rh), (Some(w), Some(h)) if w > 0.0 && h > 0.0);
        let size_hint = self
            .res
            .textures
            .texture_size(&self.res.gamedata, &name)
            .or_else(|| self.inferred.get(&name).copied());

        if has_rect {
            let w = rw.unwrap_or(0.0);
            let h = rh.unwrap_or(0.0);
            let rect = TexInfo {
                file: name.clone(),
                x: rx,
                y: ry,
                width: w,
                height: h,
            };
            let full = size_hint.unwrap_or([rx + w, ry + h]);
            let full = [full[0].max(1.0), full[1].max(1.0)];
            let (mut uv_min, mut uv_max) = rect_to_uv(&rect, full);
            clamp_uv(&mut uv_min, &mut uv_max);
            Some(ResolvedTexture {
                texture: name,
                uv_min,
                uv_max,
                natural: [w, h],
            })
        } else {
            let natural = size_hint.unwrap_or_else(|| {
                if node_size_b[0] > 0.0 && node_size_b[1] > 0.0 {
                    node_size_b
                } else {
                    [0.0, 0.0]
                }
            });
            Some(ResolvedTexture {
                texture: name,
                uv_min: [0.0, 0.0],
                uv_max: [1.0, 1.0],
                natural,
            })
        }
    }

    fn color_from_node(&mut self, node: &UiNode, default: [f32; 4]) -> [f32; 4] {
        let alpha = node
            .attr_f32("a")
            .map(|v| (v / 255.0).clamp(0.0, 1.0))
            .unwrap_or(default[3]);
        if let Some(name) = node.attr("color") {
            let name = name.trim();
            if let Some(c) = self.res.colors.get(name) {
                return [
                    c[0] as f32 / 255.0,
                    c[1] as f32 / 255.0,
                    c[2] as f32 / 255.0,
                    alpha,
                ];
            }
            if !name.is_empty() {
                self.warn_once(format!("unknown named color '{name}'"));
            }
        }
        let has_rgb = node.has_attr("r") || node.has_attr("g") || node.has_attr("b");
        if has_rgb {
            let r = node.attr_f32("r").unwrap_or(255.0);
            let g = node.attr_f32("g").unwrap_or(255.0);
            let b = node.attr_f32("b").unwrap_or(255.0);
            return [
                (r / 255.0).clamp(0.0, 1.0),
                (g / 255.0).clamp(0.0, 1.0),
                (b / 255.0).clamp(0.0, 1.0),
                alpha,
            ];
        }
        [default[0], default[1], default[2], alpha]
    }

    fn push_text_item(&mut self, parent: &UiNode, style: &UiNode, box_b: BoxB) {
        let raw = style.text.trim();
        if raw.is_empty() {
            return;
        }
        let resolved: String = match self.res.strings.resolve(raw) {
            Some(s) => s.to_string(),
            None => {
                if looks_like_loc_id(raw) {
                    self.warn_once(format!("unresolved text id '{raw}'"));
                }
                raw.to_string()
            }
        };

        let font_name = style.attr("font").unwrap_or("").trim();
        let def = if font_name.is_empty() {
            self.warn_once(format!(
                "<text> without font attribute in <{}>, falling back to letterica16",
                parent.tag
            ));
            self.res
                .fonts
                .get("letterica16")
                .or_else(|| self.res.fonts.get("font_default"))
                .or_else(|| self.res.fonts.iter().next().map(|(_, d)| d))
        } else {
            let d = self.res.fonts.get(font_name);
            if d.is_none() {
                self.warn_once(format!("unknown font '{font_name}'"));
                return;
            }
            d
        };
        let Some(def) = def else { return };
        let def = def.clone();

        let base_color = self.color_from_node(style, [1.0, 1.0, 1.0, 1.0]);
        let mut color_warnings = Vec::new();
        let runs = parse_color_runs(&resolved, base_color, &self.res.colors, &mut color_warnings);
        for w in color_warnings {
            self.warn_once(w);
        }
        if runs.is_empty() {
            return;
        }

        let align = match style.attr("align").map(str::trim).unwrap_or("l") {
            "c" => HAlign::Center,
            "r" => HAlign::Right,
            "" | "l" => HAlign::Left,
            other => {
                self.warn_once(format!("unknown text align '{other}', using left"));
                HAlign::Left
            }
        };
        let valign = match style.attr("vert_align").map(str::trim).unwrap_or("t") {
            "c" => VAlign::Center,
            "b" => VAlign::Bottom,
            "" | "t" => VAlign::Top,
            other => {
                self.warn_once(format!("unknown vert_align '{other}', using top"));
                VAlign::Top
            }
        };
        let wrap = parent.attr_flag("complex_mode").unwrap_or(false)
            || style.attr_flag("complex_mode").unwrap_or(false);
        let ox = style.attr_f32("x").unwrap_or(0.0);
        let oy = style.attr_f32("y").unwrap_or(0.0);
        let pos_base = [box_b.pos[0] + ox, box_b.pos[1] + oy];
        let mut box_size_b = box_b.size;
        if wrap && box_size_b[0] <= 0.0 {
            box_size_b[0] = (UI_BASE_WIDTH - pos_base[0]).max(1.0);
        }
        if box_size_b[1] <= 0.0 && valign != VAlign::Top {
            box_size_b[1] = (UI_BASE_HEIGHT - pos_base[1]).max(1.0);
        }
        let px = self.res.fonts.px_size(&def, self.layout.width, self.layout.height);
        let letter_spacing = self.res.fonts.letter_spacing_px(&def);
        let pos = self.screen_pos(pos_base);
        let box_size = self.screen_size(box_size_b);
        self.layout.texts.push(TextItem {
            pos,
            box_size,
            runs,
            font_family: def.family.clone(),
            font_section: def.section.clone(),
            px,
            letter_spacing,
            align,
            valign,
            wrap,
        });
    }
}

struct ResolvedTexture {
    texture: String,
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    natural: [f32; 2],
}

fn rect_to_uv(rect: &TexInfo, size: [f32; 2]) -> ([f32; 2], [f32; 2]) {
    let sx = if size[0] > 0.0 { size[0] } else { 1.0 };
    let sy = if size[1] > 0.0 { size[1] } else { 1.0 };
    (
        [rect.x / sx, rect.y / sy],
        [(rect.x + rect.width) / sx, (rect.y + rect.height) / sy],
    )
}

fn clamp_uv(min: &mut [f32; 2], max: &mut [f32; 2]) {
    for i in 0..2 {
        min[i] = min[i].clamp(0.0, 1.0);
        max[i] = max[i].clamp(0.0, 1.0);
    }
}

fn is_special_child(node: &UiNode) -> bool {
    let tag = node.tag.as_str();
    tag == "texture"
        || tag.starts_with("texture_")
        || (tag == "text" && node.children.is_empty())
        || matches!(
            tag,
            "window_name"
                | "text_color"
                | "font"
                | "list_font"
                | "hint_text"
                | "texture_offset"
                | "y_offset"
                | "x_offset"
        )
}

fn is_unsupported_container(node: &UiNode) -> bool {
    matches!(
        node.tag.as_str(),
        "list"
            | "listbox"
            | "list_box"
            | "scroll"
            | "scroll_view"
            | "scroll_bar"
            | "track_bar"
            | "edit"
            | "editbox"
            | "edit_box"
            | "combo_box"
            | "tab"
            | "table"
            | "dragdrop_list"
    )
}

fn collect_texture_extents(node: &UiNode, out: &mut HashMap<String, [f32; 2]>) {
    if node.tag == "texture" {
        let name = crate::textures::normalize_tex_name(&node.text);
        if !name.is_empty() {
            if let (Some(w), Some(h)) = (node.attr_f32("width"), node.attr_f32("height")) {
                if w > 0.0 && h > 0.0 {
                    let x = node.attr_f32("x").unwrap_or(0.0);
                    let y = node.attr_f32("y").unwrap_or(0.0);
                    let entry = out.entry(name).or_insert([0.0, 0.0]);
                    entry[0] = entry[0].max(x + w);
                    entry[1] = entry[1].max(y + h);
                }
            }
        }
    }
    for child in &node.children {
        collect_texture_extents(child, out);
    }
}

/// Should an unresolved string produce a warning? X-Ray always falls back to
/// rendering the raw string; we warn for identifiers (contain `_`, no spaces).
pub fn looks_like_loc_id(text: &str) -> bool {
    text.len() >= 3
        && !text.chars().any(char::is_whitespace)
        && text.contains('_')
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

/// Parse X-Ray `%c[...]` color tags into colored text runs (tags stripped).
///
/// `%c[default]` resets to the text color, `%c[color_name]` uses
/// `color_defs.xml`, `%c[a,r,g,b]` uses literal values.  As in X-Ray the tag's
/// alpha is ignored and the text item's alpha is substituted.
pub fn parse_color_runs(
    text: &str,
    base: [f32; 4],
    colors: &ColorDefs,
    warnings: &mut Vec<String>,
) -> Vec<TextRun> {
    let mut runs = Vec::new();
    let mut current = String::new();
    let mut color = base;
    let mut i = 0usize;
    while i < text.len() {
        if text[i..].starts_with("%c[") {
            if let Some(rel) = text[i + 3..].find(']') {
                let tag = &text[i + 3..i + 3 + rel];
                if !current.is_empty() {
                    runs.push(TextRun {
                        text: std::mem::take(&mut current),
                        color,
                    });
                }
                color = resolve_color_tag(tag, base, colors, warnings);
                i += 3 + rel + 1;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        current.push(ch);
        i += ch.len_utf8();
    }
    if !current.is_empty() {
        runs.push(TextRun {
            text: current,
            color,
        });
    }
    runs
}

fn resolve_color_tag(
    tag: &str,
    base: [f32; 4],
    colors: &ColorDefs,
    warnings: &mut Vec<String>,
) -> [f32; 4] {
    let tag = tag.trim();
    if tag == "default" {
        return base;
    }
    if let Some(c) = colors.get(tag) {
        return [
            c[0] as f32 / 255.0,
            c[1] as f32 / 255.0,
            c[2] as f32 / 255.0,
            base[3],
        ];
    }
    let parts: Vec<&str> = tag.split(',').collect();
    if parts.len() == 4 {
        if let (Ok(_a), Ok(r), Ok(g), Ok(b)) = (
            parts[0].trim().parse::<f32>(),
            parts[1].trim().parse::<f32>(),
            parts[2].trim().parse::<f32>(),
            parts[3].trim().parse::<f32>(),
        ) {
            return [
                (r / 255.0).clamp(0.0, 1.0),
                (g / 255.0).clamp(0.0, 1.0),
                (b / 255.0).clamp(0.0, 1.0),
                base[3],
            ];
        }
    }
    warnings.push(format!("unknown text color tag '%c[{tag}]'"));
    base
}
