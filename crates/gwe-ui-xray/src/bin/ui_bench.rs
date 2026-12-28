//! Benchmark / demo binary for `gwe-ui`.
//!
//! Reads the real GlobalWar data tree (default `D:\Games\GlobalWarRust`),
//! parses every UI XML, builds the font atlas and lays out several real
//! screens at 1280x720 and 1920x1080. Optionally writes `w6_ui_atlas.png` and
//! `w6_ui_layout.json` into `$env:PI_SCRATCH_DIR`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use gwe_ui_xray::{
    normalize_gamedata_root, StringTable, UiDocument, UiDrawList, UiLayout,
    UiResources,
};

const DEFAULT_ROOT: &str = r"D:\Games\GlobalWarRust";

fn main() {
    let root = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_ROOT));
    println!("=== gwe-ui bench: root = {} ===", root.display());
    if !root.exists() {
        eprintln!("root does not exist: {}", root.display());
        std::process::exit(1);
    }
    let gamedata = normalize_gamedata_root(&root);
    if std::env::args().skip(2).any(|s| s == "--strings") {
        // Count own keys before fallback. Only the diagnostic tool reads
        // multiple languages, never the app's input or rendering path.
        let english = StringTable::load(&root, "eng");
        let eng_keys = english.ids();
        println!("language files own empty duplicates missing_english_ids extra_ids warnings");
        for lang in ["rus", "eng", "ger", "pol"] {
            let other;
            let table = if lang == "eng" {
                &english
            } else {
                other = StringTable::load(&root, lang);
                &other
            };
            let ids = table.ids();
            let missing = eng_keys.iter().filter(|id| table.resolve(id).is_none()).count();
            let extra = ids.iter().filter(|id| english.resolve(id).is_none()).count();
            let empty = ids.iter().filter(|id| table.resolve(id) == Some("")).count();
            println!("{lang} {} {} {empty} {} {missing} {extra} {}", table.files_loaded,
                ids.len(), table.duplicates, table.warnings.len());
        }
        if eng_keys.is_empty() {
            eprintln!("no English string keys for comparison");
            std::process::exit(1);
        }
        return;
    }

    // ---- resources ----
    let t0 = Instant::now();
    let resources = UiResources::load(&root);
    let resources_ms = elapsed_ms(t0);

    let t1 = Instant::now();
    let eng_table = StringTable::load(&root, "eng");
    let eng_ms = elapsed_ms(t1);

    println!("\n=== resources ({:.2} ms) ===", resources_ms);
    println!(
        "strings: lang={} files={} strings={} duplicates={} fallback_added={} warnings={}",
        resources.strings.language,
        resources.strings.files_loaded,
        resources.strings.strings_loaded,
        resources.strings.duplicates,
        resources.strings.fallback_added,
        resources.strings.warnings.len()
    );
    println!(
        "strings eng: files={} strings={} duplicates={} warnings={} ({:.2} ms)",
        eng_table.files_loaded,
        eng_table.strings_loaded,
        eng_table.duplicates,
        eng_table.warnings.len(),
        eng_ms
    );
    println!(
        "fonts: ltx_sections={} defs={} missing_families={:?} font_dir={:?}",
        resources.fonts.sections,
        resources.fonts.iter().count(),
        resources.fonts.missing_families,
        resources.fonts.font_dir
    );
    println!(
        "textures_descr: files={} entries={} duplicates={} atlas_files={} dds_probed={}",
        resources.textures.files_loaded,
        resources.textures.entries_loaded,
        resources.textures.duplicates,
        resources.textures.extents.len(),
        resources.textures.dds_sizes.len()
    );
    println!("color_defs: named_colors={}", resources.colors.count);
    println!("resource warnings: {}", resources.warnings.len());
    for w in resources.warnings.iter().take(5) {
        println!("  ! {w}");
    }

    // ---- parse all UI XML ----
    let ui_dir = gamedata.join("configs").join("ui");
    let mut files = Vec::new();
    collect_xml_files(&ui_dir, &mut files);
    files.sort();

    let t_parse = Instant::now();
    let mut docs: Vec<(PathBuf, UiDocument)> = Vec::with_capacity(files.len());
    let mut total_nodes = 0usize;
    let mut total_errors = 0usize;
    let mut total_warnings = 0usize;
    let mut total_fragments = 0usize;
    let mut ui_doc_files = 0usize;
    let mut ui_doc_nodes = 0usize;
    let mut ui_doc_errors = 0usize;
    let mut ui_doc_warnings = 0usize;
    let mut ui_doc_fragments = 0usize;
    let mut descr_files = 0usize;
    let mut descr_nodes = 0usize;
    let mut max_depth = 0usize;
    let mut encodings: BTreeMap<String, usize> = BTreeMap::new();
    let mut unknown_attrs: BTreeMap<String, usize> = BTreeMap::new();
    let mut error_samples = Vec::new();
    let mut warning_samples = Vec::new();
    for path in &files {
        let doc = UiDocument::parse_file(path);
        total_nodes += doc.node_count;
        total_errors += doc.errors.len();
        total_warnings += doc.warnings.len();
        max_depth = max_depth.max(doc.max_depth);
        if doc.is_fragment() {
            total_fragments += 1;
        }
        let enc = doc.encoding.map(|e| e.as_str()).unwrap_or("?");
        *encodings.entry(enc.to_string()).or_insert(0) += 1;
        for (k, v) in &doc.unknown_attributes {
            *unknown_attrs.entry(k.clone()).or_insert(0) += v;
        }
        if error_samples.len() < 5 {
            error_samples.extend(doc.errors.iter().cloned());
        }
        if warning_samples.len() < 5 {
            warning_samples.extend(doc.warnings.iter().cloned());
        }
        let is_descr = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(|n| n.eq_ignore_ascii_case("textures_descr"))
            .unwrap_or(false)
            || path.to_string_lossy().contains("textures_descr");
        if is_descr {
            descr_files += 1;
            descr_nodes += doc.node_count;
        } else {
            ui_doc_files += 1;
            ui_doc_nodes += doc.node_count;
            ui_doc_errors += doc.errors.len();
            ui_doc_warnings += doc.warnings.len();
            if doc.is_fragment() {
                ui_doc_fragments += 1;
            }
        }
        docs.push((path.clone(), doc));
    }
    let parse_ms = elapsed_ms(t_parse);
    println!("\n=== UI XML parse ({:.2} ms) ===", parse_ms);
    println!(
        "all XML files: {} (nodes={}, errors={}, warnings={}, fragments={}, max_depth={})",
        files.len(),
        total_nodes,
        total_errors,
        total_warnings,
        total_fragments,
        max_depth
    );
    println!(
        "layout docs: {} (nodes={}, errors={}, warnings={}, fragments={})",
        ui_doc_files, ui_doc_nodes, ui_doc_errors, ui_doc_warnings, ui_doc_fragments
    );
    println!(
        "textures_descr docs: {} (nodes={})",
        descr_files, descr_nodes
    );
    println!("encodings: {:?}", encodings);
    println!("unrecognized attribute names: {}", unknown_attrs.len());
    let top_unknown: Vec<String> = {
        let mut v: Vec<(&String, &usize)> = unknown_attrs.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        v.into_iter()
            .take(10)
            .map(|(k, v)| format!("{k} x{v}"))
            .collect()
    };
    println!("top unrecognized attrs: {}", top_unknown.join(", "));
    for e in &error_samples {
        println!("  ERROR {e}");
    }
    for w in &warning_samples {
        println!("  warn {w}");
    }

    // ---- font atlas prewarm for every font referenced by UI XML at 1080p ----
    let mut shaper = resources.text_shaper();
    let mut xml_font_names: BTreeSet<String> = BTreeSet::new();
    for (path, doc) in &docs {
        if path.to_string_lossy().contains("textures_descr") {
            continue;
        }
        collect_font_names(doc, &mut xml_font_names);
    }

    let charset = prewarm_charset();
    let t_atlas = Instant::now();
    let mut combos: BTreeSet<(String, u32)> = BTreeSet::new();
    let mut missing_xml_fonts: Vec<String> = Vec::new();
    for name in &xml_font_names {
        let Some(def) = resources.fonts.get(name) else {
            missing_xml_fonts.push(name.clone());
            continue;
        };
        let px = resources.fonts.px_size(def, 1920, 1080);
        let key = (def.family.to_ascii_lowercase(), (px * 16.0).round() as u32);
        if combos.insert(key) {
            shaper.prewarm(&def.family, px, &charset);
        }
    }
    let atlas_ms = elapsed_ms(t_atlas);
    println!("\n=== font atlas prewarm at 1920x1080 ({:.2} ms) ===", atlas_ms);
    println!(
        "xml font names: {} (missing definitions: {} {:?})",
        xml_font_names.len(),
        missing_xml_fonts.len(),
        missing_xml_fonts
    );
    println!(
        "unique (family, px) combos: {}; charset chars: {}",
        combos.len(),
        charset.len()
    );
    println!(
        "glyphs rasterized: {}; glyph cache entries: {}; pages: {}; page size: {}x{}; atlas bytes: {} ({:.2} MiB); missing outlines: {}",
        shaper.rasterized_glyphs,
        shaper.glyph_cache_len(),
        shaper.page_count(),
        gwe_ui_xray::atlas::ATLAS_PAGE_SIZE,
        gwe_ui_xray::atlas::ATLAS_PAGE_SIZE,
        shaper.atlas_bytes(),
        shaper.atlas_bytes() as f64 / (1024.0 * 1024.0),
        shaper.missing_outlines
    );
    if !shaper.missing_fonts.is_empty() {
        println!("missing font families: {:?}", shaper.missing_fonts);
    }

    // ---- layout selected real screens at both resolutions ----
    let screens = [
        ("main menu (tiles)", "gw_main_tiles.xml"),
        ("main menu (shmiaga)", "ui_mm_main.xml"),
        ("new game", "gw_new_game.xml"),
        ("HUD (maingame/include)", "maingame.xml"),
        ("HUD (aurelius)", "gw_aurelius_hud.xml"),
        ("PDA", "pda.xml"),
        ("message box", "message_box.xml"),
        ("actor menu", "actor_menu.xml"),
        ("options", "ui_mm_opt.xml"),
    ];
    let doc_by_name: HashMap<String, usize> = docs
        .iter()
        .enumerate()
        .map(|(i, (p, _))| (p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string(), i))
        .collect();

    println!("\n=== screen layouts ===");
    let mut saved_main_menu: Option<(UiLayout, UiDrawList)> = None;
    let mut screen_warnings: Vec<(String, Vec<String>)> = Vec::new();
    for (width, height) in [(1280u32, 720u32), (1920u32, 1080u32)] {
        println!(
            "-- {}x{} (scale {:.4} x {:.4}) --",
            width,
            height,
            width as f32 / 1024.0,
            height as f32 / 768.0
        );
        println!("screen                         quads texts  verts indices tex_b text_b glyphs   layout_ms draw_ms  warnings");
        let mut sum_verts = 0usize;
        let mut sum_indices = 0usize;
        let mut sum_tex_batches = 0usize;
        let mut sum_text_batches = 0usize;
        let mut sum_quads = 0usize;
        let mut sum_texts = 0usize;
        let mut sum_layout_ms = 0.0f64;
        let mut sum_draw_ms = 0.0f64;
        for (label, file) in &screens {
            let Some(&idx) = doc_by_name.get(*file) else {
                println!("{label:30} MISSING FILE {file}");
                continue;
            };
            let doc = &docs[idx].1;
            let tl = Instant::now();
            let layout = doc.layout(&resources, width, height);
            let layout_ms = elapsed_ms(tl);
            let td = Instant::now();
            let draw = layout.draw_list(&mut shaper);
            let draw_ms = elapsed_ms(td);
            println!(
                "{:30} {:5} {:5} {:6} {:7} {:6} {:6} {:6} {:9.2} {:6.2} {}",
                label,
                layout.quad_count(),
                layout.text_count(),
                draw.vertex_count(),
                draw.index_count(),
                draw.batch_count(),
                draw.text_batch_count(),
                draw.glyph_quads,
                layout_ms,
                draw_ms,
                layout.warnings.len() + draw.warnings.len()
            );
            sum_verts += draw.vertex_count();
            sum_indices += draw.index_count();
            sum_tex_batches += draw.batch_count();
            sum_text_batches += draw.text_batch_count();
            sum_quads += layout.quad_count();
            sum_texts += layout.text_count();
            sum_layout_ms += layout_ms;
            sum_draw_ms += draw_ms;
            if width == 1280 {
                let mut ws = layout.warnings.clone();
                ws.extend(draw.warnings.iter().cloned());
                if !ws.is_empty() {
                    screen_warnings.push((format!("{label} ({file})"), ws));
                }
            }
            if width == 1920 && *file == "gw_main_tiles.xml" {
                saved_main_menu = Some((layout, draw));
            }
        }
        println!(
            "{:30} {:5} {:5} {:6} {:7} {:6} {:6}  ({:.2} ms layout, {:.2} ms draw)",
            "TOTAL",
            sum_quads,
            sum_texts,
            sum_verts,
            sum_indices,
            sum_tex_batches,
            sum_text_batches,
            sum_layout_ms,
            sum_draw_ms
        );
    }

    if !screen_warnings.is_empty() {
        println!("\n=== layout warnings (selected screens, 1280x720) ===");
        for (label, ws) in &screen_warnings {
            println!("{label}: {}", ws.len());
            for w in ws.iter().take(5) {
                println!("  - {w}");
            }
        }
    }

    let t_all = Instant::now();
    let mut all_quads = 0usize;
    let mut all_texts = 0usize;
    let mut all_warn = 0usize;
    let mut all_docs = 0usize;
    let mut non_empty = 0usize;
    for (path, doc) in &docs {
        if path.to_string_lossy().contains("textures_descr") {
            continue;
        }
        let layout = doc.layout(&resources, 1280, 720);
        all_docs += 1;
        all_quads += layout.quad_count();
        all_texts += layout.text_count();
        all_warn += layout.warnings.len();
        if layout.quad_count() > 0 || layout.text_count() > 0 {
            non_empty += 1;
        }
    }
    println!(
        "\n=== all layout docs @1280x720 ({:.2} ms) ===",
        elapsed_ms(t_all)
    );
    println!(
        "docs={} non_empty={} quads={} texts={} warnings={}",
        all_docs, non_empty, all_quads, all_texts, all_warn
    );

    // ---- final atlas stats (both resolutions shaped) ----
    println!("\n=== font atlas final ===");
    println!(
        "glyphs rasterized: {}; glyph cache entries: {}; pages: {}; atlas bytes: {} ({:.2} MiB); warnings: {}",
        shaper.rasterized_glyphs,
        shaper.glyph_cache_len(),
        shaper.page_count(),
        shaper.atlas_bytes(),
        shaper.atlas_bytes() as f64 / (1024.0 * 1024.0),
        shaper.warnings.len()
    );
    for w in shaper.warnings.iter().take(5) {
        println!("  ! {w}");
    }

    // ---- per font family stats ----
    let glyph_counts = shaper.glyph_counts_by_family();
    let mut families: BTreeMap<String, String> = BTreeMap::new();
    for name in &xml_font_names {
        if let Some(def) = resources.fonts.get(name) {
            families
                .entry(def.family.to_ascii_lowercase())
                .or_insert_with(|| def.family.clone());
        }
    }
    println!("\n=== font families used by UI XML ===");
    println!("family                                   file                          fmt   file_bytes glyphs");
    for (family_key, family) in &families {
        let path = resources.fonts.file_for(family_key);
        let (file_name, ext, bytes) = match path {
            Some(p) => (
                p.file_name().and_then(|n| n.to_str()).unwrap_or("?").to_string(),
                p.extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("?")
                    .to_ascii_uppercase(),
                fs::metadata(p).map(|m| m.len()).unwrap_or(0),
            ),
            None => ("<missing>".to_string(), "?".to_string(), 0),
        };
        println!(
            "{:40} {:29} {:5} {:10} {:6}",
            family,
            file_name,
            ext,
            bytes,
            glyph_counts.get(family_key).copied().unwrap_or(0)
        );
    }

    // ---- optional dumps into scratch ----
    if let Ok(scratch) = std::env::var("PI_SCRATCH_DIR") {
        let scratch = PathBuf::from(scratch);
        if !scratch.is_dir() {
            let _ = fs::create_dir_all(&scratch);
        }
        if let Some(page) = shaper.pages().first() {
            let png_path = scratch.join("w6_ui_atlas.png");
            match write_png(&png_path, page.width, page.height, &page.pixels) {
                Ok(()) => println!("wrote {}", png_path.display()),
                Err(e) => println!("failed to write png: {e}"),
            }
        }
        if let Some((layout, draw)) = &saved_main_menu {
            let json_path = scratch.join("w6_ui_layout.json");
            match fs::write(&json_path, layout_json(layout, draw)) {
                Ok(()) => println!("wrote {}", json_path.display()),
                Err(e) => println!("failed to write json: {e}"),
            }
        }
    }
}

fn elapsed_ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn collect_xml_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_xml_files(&path, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("xml"))
            .unwrap_or(false)
        {
            out.push(path);
        }
    }
}

fn collect_font_names(doc: &UiDocument, out: &mut BTreeSet<String>) {
    fn walk(node: &gwe_ui_xray::UiNode, out: &mut BTreeSet<String>) {
        if let Some(font) = node.attr("font") {
            let f = font.trim();
            if !f.is_empty() {
                out.insert(f.to_string());
            }
        }
        for ch in &node.children {
            walk(ch, out);
        }
    }
    for root in &doc.roots {
        walk(root, out);
    }
}

fn prewarm_charset() -> Vec<char> {
    let mut chars: Vec<char> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |c: char| {
        if seen.insert(c) {
            chars.push(c);
        }
    };
    for c in 0x20u32..=0x7Eu32 {
        if let Some(ch) = char::from_u32(c) {
            push(ch);
        }
    }
    for c in 0x0410u32..=0x044Fu32 {
        if let Some(ch) = char::from_u32(c) {
            push(ch);
        }
    }
    for ch in "Ёё№«»—–…•°±©®™".chars() {
        push(ch);
    }
    chars
}

fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let file = fs::File::create(path).map_err(|e| e.to_string())?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer
        .write_image_data(rgba)
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn layout_json(layout: &UiLayout, draw: &UiDrawList) -> String {
    let mut s = String::new();
    s.push_str("{\n");
    s.push_str(&format!("  \"width\": {},\n", layout.width));
    s.push_str(&format!("  \"height\": {},\n", layout.height));
    s.push_str(&format!("  \"scale_x\": {:.6},\n", layout.scale_x));
    s.push_str(&format!("  \"scale_y\": {:.6},\n", layout.scale_y));
    s.push_str(&format!("  \"quads\": {},\n", layout.quad_count()));
    s.push_str(&format!("  \"texts\": {},\n", layout.text_count()));
    s.push_str(&format!("  \"vertices\": {},\n", draw.vertex_count()));
    s.push_str(&format!("  \"indices\": {},\n", draw.index_count()));
    s.push_str(&format!("  \"glyph_quads\": {},\n", draw.glyph_quads));
    s.push_str("  \"batches\": [\n");
    for (i, b) in draw.batches.iter().enumerate() {
        let comma = if i + 1 == draw.batches.len() { "" } else { "," };
        s.push_str(&format!(
            "    {{\"texture\": \"{}\", \"first_index\": {}, \"index_count\": {}}}{}\n",
            json_escape(&b.texture),
            b.index_range.start,
            b.index_range.end.saturating_sub(b.index_range.start),
            comma
        ));
    }
    s.push_str("  ],\n");
    s.push_str("  \"text_batches\": [\n");
    for (i, b) in draw.text_batches.iter().enumerate() {
        let comma = if i + 1 == draw.text_batches.len() { "" } else { "," };
        s.push_str(&format!(
            "    {{\"atlas_page\": {}, \"first_index\": {}, \"index_count\": {}}}{}\n",
            b.atlas_page,
            b.index_range.start,
            b.index_range.end.saturating_sub(b.index_range.start),
            comma
        ));
    }
    s.push_str("  ],\n");
    s.push_str("  \"quads_detail\": [\n");
    for (i, q) in layout.quads.iter().enumerate() {
        let comma = if i + 1 == layout.quads.len() { "" } else { "," };
        s.push_str(&format!(
            "    {{\"texture\": \"{}\", \"pos\": [{:.2}, {:.2}], \"size\": [{:.2}, {:.2}], \"uv\": [{:.4}, {:.4}, {:.4}, {:.4}], \"color\": [{:.3}, {:.3}, {:.3}, {:.3}]}}{}\n",
            json_escape(&q.texture), q.pos[0], q.pos[1], q.size[0], q.size[1],
            q.uv_min[0], q.uv_min[1], q.uv_max[0], q.uv_max[1],
            q.color[0], q.color[1], q.color[2], q.color[3], comma
        ));
    }
    s.push_str("  ],\n");
    s.push_str("  \"texts_detail\": [\n");
    for (i, t) in layout.texts.iter().enumerate() {
        let comma = if i + 1 == layout.texts.len() { "" } else { "," };
        s.push_str(&format!(
            "    {{\"text\": \"{}\", \"pos\": [{:.2}, {:.2}], \"box\": [{:.2}, {:.2}], \"font\": \"{}\", \"px\": {:.2}, \"runs\": {}}}{}\n",
            json_escape(&t.plain_text()), t.pos[0], t.pos[1], t.box_size[0], t.box_size[1],
            json_escape(&t.font_section), t.px, t.runs.len(), comma
        ));
    }
    s.push_str("  ],\n");
    s.push_str(&format!(
        "  \"layout_warnings\": {},\n  \"draw_warnings\": {}\n",
        layout.warnings.len(),
        draw.warnings.len()
    ));
    s.push_str("}\n");
    s
}
