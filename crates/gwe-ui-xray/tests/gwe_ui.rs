//! Unit-style tests on built-in mini fixtures plus integration tests against
//! the real GlobalWar data copy (skipped when `D:\Games\GlobalWarRust` is absent).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use gwe_ui_xray::atlas::TextShaper;
use gwe_ui_xray::draw::UiDrawList;
use gwe_ui_xray::encoding::{decode_bytes, Encoding};
use gwe_ui_xray::fonts::FontBook;
use gwe_ui_xray::layout::{parse_color_runs, UiResources};
use gwe_ui_xray::ltx::LtxDocument;
use gwe_ui_xray::strings::StringTable;
use gwe_ui_xray::textures::{ColorDefs, TextureCatalog};
use gwe_ui_xray::xml::UiDocument;

const FONT_BYTES: &[u8] = include_bytes!("fixtures/DroidSans.ttf");

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("gwe_ui_test_{}_{}_{}", std::process::id(), tag, n));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn build_mini_game(tag: &str) -> PathBuf {
    let root = temp_dir(tag);
    let configs = root.join("configs");
    let ui = configs.join("ui");
    write_file(
        &configs.join("fonts.ltx"),
        br#"
; mini fixture
#include "extra_fonts.ltx"

[font_default]
shader = hud\font
size = 14
name = DroidSans
opentype = true

[hud_font_menu]:font_condensed
size = 28
letter_spacing = 0.3

[font_condensed]:font_default
name = DroidSans
opentype = true

[letterica16]:font_default
size = 16
letter_spacing = 0.3
letter_spacing = 0.5

[dossier_style]:font_default
name = DroidSans
size = 10
size_scale = 1.5
fit_aspect = 1.7777778
use_ui_text_scale = false
"#,
    );
    write_file(
        &configs.join("extra_fonts.ltx"),
        br#"
[extra_font]:font_default
size = 20
"#,
    );
    let font = root.join("fonts").join("rus").join("droidsans.ttf");
    write_file(&font, FONT_BYTES);

    write_file(
        &ui.join("color_defs.xml"),
        br#"<colors>
  <color name="ui_6" r="240" g="217" b="182"/>
  <color name="accent" r="10" g="20" b="30" a="200"/>
</colors>"#,
    );
    write_file(
        &ui.join("textures_descr").join("mini.xml"),
        br#"<w>
  <file name="ui\mini\atlas">
    <texture id="panel_ok" x="10" y="20" width="30" height="40"/>
    <texture id="panel_full" x="0" y="0" width="64" height="64"/>
    <texture id="panel_ok" x="10" y="20" width="30" height="40"/>
  </file>
</w>"#,
    );
    // CP1251 string table file (one file) + UTF-8 file; duplicates resolved last-wins.
    let rus_text = configs.join("text").join("rus");
    let mut cp1251 = Vec::new();
    cp1251.extend_from_slice(b"<string_table><string id=\"privet\"><text>");
    cp1251.extend_from_slice(&[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]); // Привет
    cp1251.extend_from_slice(b"</text></string></string_table>");
    write_file(&rus_text.join("a_cp1251.xml"), &cp1251);
    write_file(
        &rus_text.join("b_utf8.xml"),
        "<string_table>\n\
           <string id=\"hello\"><text>Привет, мир!</text></string>\n\
           <string id=\"title\"><text>%c[default]Заголовок %c[0,255,0,0]красный</text></string>\n\
           <string id=\"named\"><text>%c[ui_6]Цвет</text></string>\n\
           <string id=\"dup\"><text>first</text></string>\n\
           <string id=\"dup\"><text>second</text></string>\n\
           <string id=\"long\"><text>alpha beta gamma delta epsilon</text></string>\n\
         </string_table>"
            .as_bytes(),
    );
    let eng_text = configs.join("text").join("eng");
    write_file(
        &eng_text.join("a.xml"),
        br#"<string_table><string id="only_eng"><text>Only English</text></string></string_table>"#,
    );
    root
}

// ---------------------------------------------------------------- encoding

#[test]
fn encoding_utf8_and_cp1251() {
    let (s, e) = decode_bytes("Привет".as_bytes());
    assert_eq!((s.as_str(), e), ("Привет", Encoding::Utf8));
    let bytes = [0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2];
    let (s, e) = decode_bytes(&bytes);
    assert_eq!(s, "Привет");
    assert_eq!(e, Encoding::Cp1251);
}

// ---------------------------------------------------------------- XML parser

#[test]
fn xml_attributes_nesting_entities_and_fragments() {
    let src = r#"<?xml version='1.0' encoding='utf-8'?>
      <!-- comment -->
      <w>
        <panel x="10" y="20" width="100" height="50" stretch="1" custom_attr="v">
          <texture a="200">ui\mini\back</texture>
          <caption x="1" y="2" width="30" height="40">
            <text font="letterica16" align="c">hello</text>
          </caption>
        </panel>
        <static text="a &amp; b &#1055;"/>
      </w>
      <second x="1"/> "#;
    let doc = UiDocument::parse_str(src);
    assert!(doc.errors.is_empty(), "{:?}", doc.errors);
    assert_eq!(doc.roots.len(), 2, "fragment with two roots");
    assert!(doc.is_fragment());
    let w = &doc.roots[0];
    assert_eq!(w.tag, "w");
    assert_eq!(w.children.len(), 2);
    let panel = &w.children[0];
    assert_eq!(panel.tag, "panel");
    assert_eq!(panel.attr("x"), Some("10"));
    assert_eq!(panel.attr_f32("width"), Some(100.0));
    assert_eq!(panel.attr_flag("stretch"), Some(true));
    assert_eq!(panel.children.len(), 2);
    assert_eq!(panel.children[0].tag, "texture");
    assert_eq!(panel.children[0].text, r"ui\mini\back");
    assert_eq!(panel.children[0].attr("a"), Some("200"));
    let text = &panel.children[1].children[0];
    assert_eq!(text.tag, "text");
    assert_eq!(text.text, "hello");
    assert_eq!(text.attr("font"), Some("letterica16"));
    let static_node = &w.children[1];
    assert_eq!(static_node.attr("text"), Some("a & b П"));
    // unknown attributes are preserved and reported
    assert!(doc.unknown_attributes.contains_key("custom_attr"));
    assert!(doc.warnings.iter().any(|w| w.contains("custom_attr")));
}

#[test]
fn xml_cp1251_bytes_and_fragment_recovery() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"<w><node x=\"5\" label=\"");
    bytes.extend_from_slice(&[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]);
    bytes.extend_from_slice(b"\"/><empty/></w>");
    let doc = UiDocument::parse_bytes(&bytes, "cp1251.xml");
    assert_eq!(doc.encoding, Some(Encoding::Cp1251));
    assert!(doc.errors.is_empty(), "{:?}", doc.errors);
    assert_eq!(doc.roots[0].children[0].attr("label"), Some("Привет"));
    assert_eq!(doc.node_count, 3);
    assert!(doc.warnings.iter().any(|w| w.contains("windows-1251")));

    // malformed XML does not panic, records an error
    let broken = UiDocument::parse_str("<w><panel></w>");
    assert!(!broken.ok());
    assert!(!broken.errors.is_empty());
}

#[test]
fn xml_include_is_resolved_relative_to_configs() {
    let root = build_mini_game("include");
    let ui = root.join("configs").join("ui");
    write_file(&ui.join("part.xml"), br#"<w><part x="1"/></w>"#);
    let maingame = ui.join("maingame.xml");
    write_file(&maingame, b"#include \"ui\\part.xml\"\r\n");
    let doc = UiDocument::parse_file(&maingame);
    assert!(doc.errors.is_empty(), "{:?}", doc.errors);
    assert_eq!(doc.roots.len(), 1);
    assert_eq!(doc.roots[0].children[0].tag, "part");
}

// ---------------------------------------------------------------- string table

#[test]
fn string_table_load_resolve_fallback_duplicates() {
    let root = build_mini_game("strings");
    let table = StringTable::load(&root, "rus");
    assert_eq!(table.files_loaded, 2);
    assert_eq!(table.resolve("hello"), Some("Привет, мир!"));
    assert_eq!(table.resolve("privet"), Some("Привет"));
    assert_eq!(table.resolve("dup"), Some("second"));
    assert_eq!(table.duplicates, 1);
    assert_eq!(table.resolve("missing"), None);
    assert_eq!(table.translate("missing"), "missing");
    assert_eq!(table.translate("hello"), "Привет, мир!");

    let merged = StringTable::load_with_fallback(&root, "rus", "eng");
    assert_eq!(merged.resolve("only_eng"), Some("Only English"));
    assert_eq!(merged.fallback_added, 1);
}

// ---------------------------------------------------------------- textures/colors

#[test]
fn texture_catalog_and_color_defs() {
    let root = build_mini_game("textures");
    let catalog = TextureCatalog::load(&root);
    assert_eq!(catalog.files_loaded, 1);
    assert_eq!(catalog.files_loaded, 1);
    let info = catalog.lookup("panel_ok").expect("panel_ok");
    assert_eq!(info.file, r"ui\mini\atlas");
    assert_eq!((info.x, info.y, info.width, info.height), (10.0, 20.0, 30.0, 40.0));
    assert_eq!(catalog.lookup("panel_full").unwrap().width, 64.0);
    let ext = catalog.extents.get(r"ui\mini\atlas").copied().unwrap();
    assert_eq!(ext, [64.0, 64.0]);
    assert!(catalog.lookup("no_such").is_none());

    let colors = ColorDefs::load(&root);
    assert_eq!(colors.count, 2);
    assert_eq!(colors.get("ui_6"), Some([240, 217, 182, 255]));
    assert_eq!(colors.get("accent"), Some([10, 20, 30, 200]));
}

// ---------------------------------------------------------------- ltx/fonts

#[test]
fn ltx_inheritance_and_fontbook() {
    let root = build_mini_game("fonts");
    let ltx = LtxDocument::load_file(&root.join("configs").join("fonts.ltx"));
    assert!(ltx.files.len() >= 2);
    assert!(ltx.section("extra_font").is_some());
    let vals = ltx.resolve("font_condensed");
    assert_eq!(vals.get("name").map(String::as_str), Some("DroidSans"));
    assert_eq!(vals.get("size").map(String::as_str), Some("14"));

    let book = FontBook::load(&root, "rus");
    let def = book.get("letterica16").expect("letterica16");
    assert_eq!(def.family, "DroidSans");
    assert_eq!(def.size, 16.0);
    assert_eq!(def.letter_spacing, 0.5, "last duplicate key wins");
    assert!(book.missing_families.is_empty(), "{:?}", book.missing_families);
    assert!(book.file_for("DroidSans").is_some());
    // built-in alias
    let menu = book.get("menu").expect("menu alias -> hud_font_menu");
    assert_eq!(menu.size, 28.0);
    // px scaling: size * (H/900) * size_scale * aspect * text_scale
    let px = book.px_size(def, 1024, 768);
    let expected = 16.0 * (768.0 / 900.0) * 0.85;
    assert!((px - expected).abs() < 1e-4, "px={px} expected={expected}");
    let dossier = book.get("dossier_style").unwrap();
    let px_d = book.px_size(dossier, 1920, 1080);
    // 10 * 1.2 * 1.5 * (1.0 / 1.7777778) * 1.0 (no ui text scale)
    let expected_d = 10.0 * 1.2 * 1.5 * (16.0 / 9.0 / 1.7777778) * 1.0;
    assert!((px_d - expected_d).abs() < 1e-3, "px={px_d} expected={expected_d}");
}

// ---------------------------------------------------------------- color runs

#[test]
fn color_tag_runs() {
    let root = build_mini_game("colors");
    let colors = ColorDefs::load(&root);
    let base = [1.0, 1.0, 1.0, 0.8];
    let mut warnings = Vec::new();
    let runs = parse_color_runs(
        "%c[default]Заголовок %c[0,255,0,0]красный %c[ui_6]цвет %c[unknown]x",
        base,
        &colors,
        &mut warnings,
    );
    assert_eq!(runs.len(), 4);
    assert_eq!(runs[0].text, "Заголовок ");
    assert_eq!(runs[0].color, base);
    assert_eq!(runs[1].text, "красный ");
    assert_eq!(runs[1].color, [1.0, 0.0, 0.0, 0.8], "X-Ray order is a,r,g,b");
    assert_eq!(runs[2].text, "цвет ");
    assert_eq!(runs[2].color[0], 240.0 / 255.0);
    assert_eq!(runs[2].color[3], 0.8);
    assert_eq!(runs[3].text, "x");
    assert_eq!(runs[3].color, base);
    assert_eq!(warnings.len(), 1);
}

// ---------------------------------------------------------------- atlas

#[test]
fn atlas_glyph_rasterization_and_cache() {
    let root = build_mini_game("atlas");
    let book = FontBook::load(&root, "rus");
    let mut shaper = TextShaper::new(&book);

    let a1 = shaper.glyph("DroidSans", 24.0, 'A').expect("glyph A");
    assert!(a1.bitmap_size[0] > 0.0 && a1.bitmap_size[1] > 0.0);
    assert!(a1.advance > 0.0);
    assert_eq!(a1.page, 0);
    assert!(a1.uv_min[0] >= 0.0 && a1.uv_max[0] <= 1.0);
    assert!(a1.uv_max[0] > a1.uv_min[0] && a1.uv_max[1] > a1.uv_min[1]);
    let a2 = shaper.glyph("DroidSans", 24.0, 'A').unwrap();
    assert_eq!(a1.advance, a2.advance);
    assert_eq!(a1.uv_min, a2.uv_min);
    assert_eq!(shaper.rasterized_glyphs, 1);

    // Cyrillic string renders non-empty glyphs
    for ch in ['П', 'р', 'и', 'в', 'е', 'т', 'Ё', 'ё', '№'] {
        let g = shaper.glyph("DroidSans", 24.0, ch).expect("glyph");
        assert!(g.bitmap_size[0] > 0.0 && g.bitmap_size[1] > 0.0, "char {ch}");
    }
    let space = shaper.glyph("DroidSans", 24.0, ' ').unwrap();
    assert!(space.advance > 0.0);
    assert_eq!(space.bitmap_size, [0.0, 0.0]);

    // atlas pixel coverage: at least one opaque pixel inside glyph A region
    let page = &shaper.pages()[0];
    let mut opaque = 0;
    for y in 0..page.height {
        for x in 0..page.width {
            if page.texel(x, y)[3] > 0 {
                opaque += 1;
            }
        }
    }
    assert!(opaque > 50, "atlas should contain rasterized ink");
    let _ = &mut shaper;

    // missing family does not panic
    let none = shaper.glyph("NoSuchFamily", 16.0, 'A');
    assert!(none.is_none());
    assert_eq!(shaper.missing_fonts, vec!["nosuchfamily".to_string()]);
    assert!(shaper.metrics("NoSuchFamily", 16.0).is_none());
}

// ---------------------------------------------------------------- layout + draw

fn mini_screen_xml() -> &'static str {
    r#"<w>
  <background x="0" y="0" width="1024" height="768" stretch="1">
    <texture>ui\mini\back</texture>
  </background>
  <panel x="100" y="100" width="200" height="50" stretch="1">
    <texture>panel_ok</texture>
    <caption x="10" y="5" width="180" height="40">
      <text font="letterica16" align="c" vert_align="c" r="224" g="219" b="205" complex_mode="0">hello</text>
    </caption>
  </panel>
  <wrapped x="0" y="300" width="40" height="100">
    <text font="letterica16" align="l" vert_align="t" complex_mode="1">long</text>
  </wrapped>
  <state_button x="10" y="10" width="100" height="20" stretch="1">
    <texture_e>ui\mini\back</texture_e>
    <texture_h>ui\mini\back</texture_h>
  </state_button>
</w>"#
}

#[test]
fn layout_and_draw_list_mini_screen() {
    let root = build_mini_game("layout");
    let resources = UiResources::load(&root);
    assert!(resources.fonts.contains("letterica16"));
    let doc = UiDocument::parse_str(mini_screen_xml());
    assert!(doc.errors.is_empty(), "{:?}", doc.errors);
    let layout = doc.layout(&resources, 1280, 720);
    assert!((layout.scale_x - 1.25).abs() < 1e-6);
    assert!((layout.scale_y - 0.9375).abs() < 1e-6);

    // texture quads: background + panel + state_button(enable) = 3
    assert_eq!(layout.quad_count(), 3, "warnings: {:?}", layout.warnings);
    let bg = &layout.quads[0];
    assert_eq!(bg.texture, r"ui\mini\back");
    assert_eq!(bg.pos, [0.0, 0.0]);
    assert_eq!(bg.size, [1280.0, 720.0]);
    assert_eq!(bg.uv_min, [0.0, 0.0]);
    assert_eq!(bg.uv_max, [1.0, 1.0]);
    assert_eq!(bg.color, [1.0, 1.0, 1.0, 1.0]);

    let panel = &layout.quads[1];
    assert_eq!(panel.texture, r"ui\mini\atlas");
    assert_eq!(panel.pos, [125.0, 93.75]);
    assert_eq!(panel.size, [250.0, 46.875]);
    assert!((panel.uv_min[0] - 10.0 / 64.0).abs() < 1e-6);
    assert!((panel.uv_min[1] - 20.0 / 64.0).abs() < 1e-6);
    assert!((panel.uv_max[0] - 40.0 / 64.0).abs() < 1e-6);
    assert!((panel.uv_max[1] - 60.0 / 64.0).abs() < 1e-6);

    // text: hello + wrapped "long" (empty wrapped text? "long" is text id -> unresolved literal "long")
    assert_eq!(layout.text_count(), 2, "warnings: {:?}", layout.warnings);
    let t = &layout.texts[0];
    assert_eq!(t.plain_text(), "Привет, мир!");
    assert_eq!(t.pos, [137.5, 98.4375]);
    assert_eq!(t.box_size, [225.0, 37.5]);
    assert!((t.px - 16.0 * 0.8 * 0.85).abs() < 1e-4);
    assert_eq!(t.font_family, "DroidSans");
    assert!((t.runs[0].color[0] - 224.0 / 255.0).abs() < 1e-5);

    let mut shaper = TextShaper::new(&resources.fonts);
    let draw = layout.draw_list(&mut shaper);
    assert_eq!(draw.batch_count(), 3, "back, atlas, back (state button reuses back)");
    assert_eq!(draw.text_batch_count(), 1);
    assert!(draw.vertices.len() >= 3 * 4 + 10 * 4, "verts {}", draw.vertices.len());
    assert_eq!(draw.indices.len(), draw.vertices.len() / 4 * 6);
    assert!(draw.glyph_quads >= 10, "glyphs {}", draw.glyph_quads);
    for batch in &draw.batches {
        assert!(batch.index_range.end > batch.index_range.start);
        assert!((batch.index_range.end as usize) <= draw.indices.len());
    }
    for tb in &draw.text_batches {
        assert_eq!(tb.atlas_page, 0);
        assert!(tb.index_range.end > tb.index_range.start);
    }
    assert!(shaper.pages().len() >= 1);
}

#[test]
fn complex_mode_word_wrap_creates_multiple_lines() {
    let root = build_mini_game("wrap");
    let resources = UiResources::load(&root);
    let xml = r#"<w>
      <box x="0" y="0" width="60" height="100">
        <text font="letterica16" align="l" vert_align="t" complex_mode="1">long</text>
      </box>
    </w>"#;
    let doc = UiDocument::parse_str(xml);
    let layout = doc.layout(&resources, 1024, 768);
    assert_eq!(layout.text_count(), 1);
    let mut shaper = TextShaper::new(&resources.fonts);
    let draw = layout.draw_list(&mut shaper);
    assert!(draw.glyph_quads > 0);
    // texture layer is empty, all vertices are text glyphs
    let mut ys: Vec<f32> = draw.vertices.iter().map(|v| v.pos[1]).collect();
    ys.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let min_y = ys.first().copied().unwrap();
    let max_y = ys.last().copied().unwrap();
    assert!(max_y - min_y > 10.0, "expected multiple wrapped lines, span {min_y}..{max_y}");
}

#[test]
fn unresolved_loc_id_warns_and_literal_is_kept() {
    let root = build_mini_game("unresolved");
    let resources = UiResources::load(&root);
    let doc = UiDocument::parse_str(
        r#"<w><box x="1" y="2" width="100" height="20"><text font="letterica16">missing_loc_key</text></box></w>"#,
    );
    let layout = doc.layout(&resources, 1024, 768);
    assert_eq!(layout.text_count(), 1);
    assert_eq!(layout.texts[0].plain_text(), "missing_loc_key");
    assert!(layout.warnings.iter().any(|w| w.contains("missing_loc_key")));
    assert!(layout.quads.is_empty());
}

#[test]
fn missing_font_and_unknown_node_produce_warnings_not_panics() {
    let root = build_mini_game("warn");
    let resources = UiResources::load(&root);
    let doc = UiDocument::parse_str(
        r#"<w>
          <box x="0" y="0" width="10" height="10"><text font="no_such_font">hello</text></box>
          <list x="0" y="0" width="100" height="100"><texture>ui\mini\back</texture></list>
        </w>"#,
    );
    let layout = doc.layout(&resources, 1280, 720);
    assert!(layout.warnings.iter().any(|w| w.contains("unknown font 'no_such_font'")));
    assert!(layout.warnings.iter().any(|w| w.contains("unsupported node <list>")));
    assert_eq!(layout.quad_count(), 1, "list background is still drawn");
}

// ---------------------------------------------------------------- real data

fn real_root() -> Option<PathBuf> {
    let path = PathBuf::from(r"D:\Games\GlobalWarRust");
    if path.exists() {
        Some(path)
    } else {
        None
    }
}

fn collect_xml(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_xml(&p, out);
        } else if p
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.eq_ignore_ascii_case("xml"))
            .unwrap_or(false)
        {
            out.push(p);
        }
    }
}

#[test]
fn real_gw_all_ui_xml_parse_and_layout() {
    let Some(root) = real_root() else {
        eprintln!("skipping real GW test: D:\\Games\\GlobalWarRust not present");
        return;
    };
    let resources = UiResources::load(&root);
    assert!(resources.strings.len() > 20_000, "strings={}", resources.strings.len());
    assert!(resources.fonts.iter().count() > 100);
    assert!(resources.textures.len() > 1_000);
    assert!(resources.colors.count > 20);

    let ui_dir = root.join("gamedata").join("configs").join("ui");
    let mut files = Vec::new();
    collect_xml(&ui_dir, &mut files);
    files.sort();
    assert!(files.len() > 200, "files={}", files.len());
    let mut total_nodes = 0usize;
    let mut total_errors = 0usize;
    let mut total_quads = 0usize;
    let mut total_texts = 0usize;
    let mut layouts_done = 0usize;
    for path in &files {
        let doc = UiDocument::parse_file(path);
        assert!(
            doc.errors.is_empty(),
            "parse errors in {}: {:?}",
            path.display(),
            doc.errors
        );
        total_nodes += doc.node_count;
        total_errors += doc.errors.len();
        if !path.to_string_lossy().contains("textures_descr") {
            let layout = doc.layout(&resources, 1280, 720);
            total_quads += layout.quad_count();
            total_texts += layout.text_count();
            layouts_done += 1;
        }
    }
    assert_eq!(total_errors, 0);
    assert!(total_nodes > 20_000, "nodes={total_nodes}");
    assert!(total_quads > 0 && total_texts > 0, "quads={total_quads} texts={total_texts}");
    assert!(layouts_done > 100);
}

#[test]
fn real_gw_main_menu_and_hud_layout_draw() {
    let Some(root) = real_root() else {
        eprintln!("skipping real GW test: D:\\Games\\GlobalWarRust not present");
        return;
    };
    let resources = UiResources::load(&root);
    let ui = root.join("gamedata").join("configs").join("ui");

    for file in ["gw_main_tiles.xml", "ui_mm_main.xml", "maingame.xml", "gw_aurelius_hud.xml"] {
        let doc = UiDocument::parse_file(&ui.join(file));
        assert!(doc.errors.is_empty(), "{file}: {:?}", doc.errors);
        assert!(!doc.roots.is_empty(), "{file}: no roots");
        let mut shaper = resources.text_shaper();
        for (w, h) in [(1280u32, 720u32), (1920u32, 1080u32)] {
            let layout = doc.layout(&resources, w, h);
            let draw: UiDrawList = layout.draw_list(&mut shaper);
            assert!(layout.quad_count() > 0, "{file} {w}x{h}: no quads");
            assert!(draw.vertex_count() > 0, "{file} {w}x{h}: no vertices");
            assert!(draw.batch_count() > 0, "{file} {w}x{h}: no texture batches");
            assert_eq!(
                draw.index_count(),
                draw.vertex_count() / 4 * 6,
                "{file} {w}x{h}: quad index layout"
            );
            // fonts must have been found (no missing font families)
            assert!(shaper.missing_fonts.is_empty(), "missing fonts: {:?}", shaper.missing_fonts);
        }
        // glyphs must actually be rasterized for texts with non-empty strings
        if layout_has_text(&doc, &resources, 1280, 720) {
            let layout = doc.layout(&resources, 1280, 720);
            let draw = layout.draw_list(&mut shaper);
            assert!(draw.glyph_quads > 0, "{file}: no glyph quads");
            assert!(draw.text_batch_count() > 0, "{file}: no text batches");
        }
    }
}

fn layout_has_text(doc: &UiDocument, resources: &UiResources, w: u32, h: u32) -> bool {
    doc.layout(resources, w, h).texts.iter().any(|t| !t.runs.is_empty())
}
