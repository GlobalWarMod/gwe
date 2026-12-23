//! Benchmark for the new `gwe-ui` core: builds a ~200-node screen (HUD panels
//! with anchors + menu with columns of buttons/text + list), lays it out at
//! 1280x720 / 1920x1080 / 2560x1080 / 3840x2160, builds the draw list and
//! prints timings, counts and allocations. Allocators are counted with a
//! wrapping global allocator so steady-state rebuilds can be verified to be
//! allocation-free.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use gwe_ui::*;

struct CountingAlloc;

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

const FONT_BYTES: &[u8] = include_bytes!("../../tests/fixtures/DroidSans.ttf");

fn build_screen(theme: Theme) -> UiTree {
    let tokens = theme.tokens.clone();
    let mut tree = UiTree::new(theme);
    let root = tree.root();

    // ---- HUD: bottom-left status panel (20 nodes) ----
    let hud = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::bottom_left().with_offset(16.0, 16.0))
            .size(Dimension::dp(440.0), Dimension::dp(104.0))
            .column()
            .gap(6.0)
            .padding(10.0)
            .background(tokens.surface)
            .border(tokens.border, 1.0)
            .radius(tokens.radius_medium),
    );
    let hud_row = tree.view(hud, NodeProps::new().row().gap(6.0));
    tree.image(
        hud_row,
        "ui\\hud\\bar_frame",
        NodeProps::new()
            .size(Dimension::dp(110.0), Dimension::dp(28.0))
            .texture_size(256.0, 64.0)
            .nine_slice([8.0, 8.0, 8.0, 8.0]),
    );
    tree.text(
        hud_row,
        "????????: 100 / 100",
        NodeProps::new().font_size(14.0).text_color(tokens.text),
    );
    tree.text(
        hud_row,
        "?????: 65%",
        NodeProps::new().font_size(12.0).text_color(tokens.text_muted),
    );
    tree.spacer(hud_row, NodeProps::new().grow(1.0));
    tree.button(
        hud_row,
        "???????",
        NodeProps::new()
            .font_size(13.0)
            .size(Dimension::dp(72.0), Dimension::dp(32.0))
            .padding_xy(8.0, 4.0),
    );
    let hud_cells = tree.view(hud, NodeProps::new().row().gap(6.0));
    for i in 0..4 {
        let cell = tree.view(
            hud_cells,
            NodeProps::new()
                .row()
                .gap(4.0)
                .padding(2.0)
                .size(Dimension::dp(96.0), Dimension::dp(28.0))
                .background(tokens.surface_alt)
                .radius(2.0),
        );
        tree.image(
            cell,
            "ui\\hud\\status_icon",
            NodeProps::new()
                .size(Dimension::dp(16.0), Dimension::dp(16.0))
                .texture_size(32.0, 32.0),
        );
        tree.text(
            cell,
            format!("{}/120", 120 - i * 15),
            NodeProps::new().font_size(11.0).text_color(tokens.text_muted),
        );
    }

    // ---- HUD: top-right FPS ----
    let fps = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::top_right().with_offset(12.0, 12.0))
            .size(Dimension::dp(150.0), Dimension::dp(36.0))
            .row()
            .gap(6.0)
            .padding_xy(8.0, 6.0)
            .background(tokens.surface)
            .radius(tokens.radius_small),
    );
    tree.image(
        fps,
        "ui\\hud\\fps_icon",
        NodeProps::new()
            .size(Dimension::dp(20.0), Dimension::dp(20.0))
            .texture_size(32.0, 32.0),
    );
    tree.text(fps, "FPS 60", NodeProps::new().font_size(14.0).text_color(tokens.text));

    // ---- HUD: bottom-right weapon panel ----
    let weapon = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::bottom_right().with_offset(16.0, 16.0))
            .size(Dimension::dp(420.0), Dimension::dp(96.0))
            .column()
            .gap(6.0)
            .padding(10.0)
            .background(tokens.surface)
            .border(tokens.border, 1.0)
            .radius(tokens.radius_medium),
    );
    tree.text(
        weapon,
        "AK-74M",
        NodeProps::new().font_size(18.0).text_color(tokens.text),
    );
    let weapon_row = tree.view(weapon, NodeProps::new().row().gap(8.0));
    tree.text(
        weapon_row,
        "???????: 30 / 120",
        NodeProps::new().font_size(14.0).text_color(tokens.text_muted),
    );
    tree.spacer(weapon_row, NodeProps::new().grow(1.0));
    tree.text(
        weapon_row,
        "?????????????? ?????",
        NodeProps::new().font_size(14.0).text_color(tokens.text_muted),
    );

    // ---- Breakpoint-only wide info panel (ultrawide) ----
    let wide = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::new(AnchorH::Center, AnchorV::Top).with_offset(0.0, 16.0))
            .size(Dimension::dp(320.0), Dimension::dp(48.0))
            .row()
            .padding_xy(12.0, 8.0)
            .background(tokens.surface_alt)
            .radius(tokens.radius_small)
            .when(When::MinWidth(2560.0)),
    );
    tree.text(
        wide,
        "??????? ????? 21:9",
        NodeProps::new().font_size(14.0).text_color(tokens.text),
    );

    // ---- Main menu: centered percentage panel (80% height, 60% width) ----
    let menu = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::center())
            .size(Dimension::pct(60.0), Dimension::pct(80.0))
            .column()
            .gap(10.0)
            .padding(12.0)
            .background(tokens.surface)
            .border(tokens.border, 1.0)
            .radius(tokens.radius_large),
    );
    tree.text(
        menu,
        "??????? ????",
        NodeProps::new()
            .font_size(tokens.font_size_title)
            .text_color(tokens.text)
            .text_align(TextAlign::Center),
    );

    // Columns of buttons: fixed 152dp tall so the 20dp list rows below fit.
    let columns_row = tree.view(
        menu,
        NodeProps::new().row().gap(12.0).height(Dimension::dp(152.0)),
    );
    for col_idx in 0..3 {
        let col = tree.view(
            columns_row,
            NodeProps::new()
                .grow(1.0)
                .height(Dimension::dp(152.0))
                .column()
                .gap(6.0)
                .padding(6.0)
                .background(tokens.surface_alt)
                .radius(tokens.radius_small),
        );
        let header = match col_idx {
            0 => "????????",
            1 => "?????????",
            _ => "??????",
        };
        tree.text(
            col,
            header,
            NodeProps::new()
                .font_size(16.0)
                .font_weight(700)
                .text_color(tokens.primary),
        );
        for b in 0..3 {
            let label = format!("?????? {:02}", b + 1);
            tree.button(
                col,
                label,
                NodeProps::new()
                    .font_size(14.0)
                    .height(Dimension::dp(36.0))
                    .padding_xy(8.0, 4.0),
            );
        }
    }

    // List with 27 compact rows (20dp each): icon + label + spacer + value.
    let list = tree.view(menu, NodeProps::new().column().gap(1.0));
    for row_idx in 0..27 {
        let row = tree.view(
            list,
            NodeProps::new()
                .row()
                .gap(4.0)
                .padding_xy(6.0, 2.0)
                .height(Dimension::dp(20.0))
                .background(tokens.surface_alt)
                .radius(2.0),
        );
        tree.image(
            row,
            "ui\\menu\\row_icon",
            NodeProps::new()
                .size(Dimension::dp(16.0), Dimension::dp(16.0))
                .texture_size(32.0, 32.0),
        );
        let label = format!("?????? ?????? ?{}", row_idx + 1);
        tree.text(
            row,
            label,
            NodeProps::new()
                .font_size(12.0)
                .text_color(tokens.text)
                .max_width(Dimension::dp(260.0)),
        );
        tree.spacer(row, NodeProps::new().grow(1.0));
        let value = format!("{} HP", 100 - row_idx);
        tree.text(
            row,
            value,
            NodeProps::new().font_size(12.0).text_color(tokens.text_muted),
        );
    }

    let footer = tree.view(menu, NodeProps::new().row().gap(8.0));
    tree.button(footer, "?????????", NodeProps::new().height(Dimension::dp(34.0)));
    tree.spacer(footer, NodeProps::new().grow(1.0));
    tree.button(footer, "?????", NodeProps::new().height(Dimension::dp(34.0)));

    tree
}
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut book = FontBook::new();
    book.add("DroidSans", FONT_BYTES.to_vec());
    let game_root = args.get(1).cloned();
    if let Some(root) = &game_root {
        let dir = std::path::Path::new(root).join("gamedata").join("fonts");
        if dir.is_dir() {
            match book.load_dir(&dir) {
                Ok(n) => println!("loaded {} extra GW font files from {}", n, dir.display()),
                Err(e) => println!("warning: font dir {}: {}", dir.display(), e),
            }
        } else {
            println!("font dir {} not found, using fixture only", dir.display());
        }
    }
    println!("fonts registered: {}", book.len());

    let mut theme = Theme::default();
    theme.tokens.font_family = "DroidSans".to_string();
    let mut tree = build_screen(theme);
    let mut shaper = TextShaper::new(book);
    let mut engine = LayoutEngine::new();
    let mut list = UiDrawList::new();

    let node_count = tree.len();
    let viewports: [[f32; 2]; 4] = [
        [1280.0, 720.0],
        [1920.0, 1080.0],
        [2560.0, 1080.0],
        [3840.0, 2160.0],
    ];
    let mut records: Vec<String> = Vec::new();

    println!(
        "screen: {} nodes (root included); cached layout/draw engine",
        node_count
    );

    for viewport in viewports {
        // Cold layout (first computation at this resolution; includes text shaping).
        engine.invalidate();
        let t0 = Instant::now();
        {
            let _ = engine.layout(&tree, &mut shaper, viewport, 1.0);
        }
        let cold_layout_us = t0.elapsed().as_secs_f64() * 1e6;

        // Cache hit timing (100 calls).
        let hit_iters = 100u32;
        let t1 = Instant::now();
        for _ in 0..hit_iters {
            let _ = engine.layout(&tree, &mut shaper, viewport, 1.0);
        }
        let hit_us = t1.elapsed().as_secs_f64() * 1e6 / hit_iters as f64;

        let layout = engine.layout(&tree, &mut shaper, viewport, 1.0);

        // Invariants.
        let mut visible_nodes = 0usize;
        for node in tree.nodes() {
            if !layout.is_visible(node.id) {
                continue;
            }
            visible_nodes += 1;
            let r = layout.rect(node.id);
            assert!(r.is_finite(), "non-finite rect at {:?} for node {:?}", viewport, node.id);
            assert!(
                rect_inside(r, viewport, 1.0),
                "rect {:?} outside viewport {:?} (node {:?})",
                r,
                viewport,
                node.id
            );
        }
        assert!(visible_nodes > 0);
        // Check anchored HUD corners are flush to the viewport with 16dp inset.
        let scale = layout.scale.scale;
        let root_children = tree.node(tree.root()).children.clone();
        let mut right_anchored = 0usize;
        let mut bottom_anchored = 0usize;
        for &id in &root_children {
            if !layout.is_visible(id) || tree.node(id).anchor.is_none() {
                continue;
            }
            let r = layout.rect(id);
            if approx(r.bottom(), viewport[1] - 16.0 * scale, 1.0) {
                bottom_anchored += 1;
            }
            if approx(r.right(), viewport[0] - 16.0 * scale, 1.0) {
                right_anchored += 1;
            }
        }
        assert!(bottom_anchored >= 1, "no bottom-anchored panel flush at {:?}", viewport);
        assert!(right_anchored >= 1, "no right-anchored panel flush at {:?}", viewport);
        // Breakpoint panel only visible at >= 2560 width.
        let wide_visible = root_children
            .iter()
            .any(|&id| tree.node(id).when == Some(When::MinWidth(2560.0)) && layout.is_visible(id));
        assert_eq!(wide_visible, viewport[0] >= 2560.0, "breakpoint visibility at {:?}", viewport);

        // Menu is 60% wide, 80% high of the viewport (percentage units).
        let menu = tree
            .nodes()
            .iter()
            .position(|n| n.flex.width == Dimension::Percent(60.0))
            .map(|i| NodeId(i as u32))
            .expect("menu node");
        let mr = layout.rect(menu);
        assert!(approx(mr.w, viewport[0] * 0.6, 1.0), "menu width {} vs {}", mr.w, viewport[0] * 0.6);
        assert!(approx(mr.h, viewport[1] * 0.8, 1.0), "menu height {} vs {}", mr.h, viewport[1] * 0.8);

        // Cold draw list build.
        let allocs0 = ALLOCS.load(Ordering::Relaxed);
        let t2 = Instant::now();
        list.build_into(&tree, &layout, &mut shaper);
        let cold_draw_us = t2.elapsed().as_secs_f64() * 1e6;
        let cold_allocs = ALLOCS.load(Ordering::Relaxed) - allocs0;
        let verts = list.vertex_count();
        let indices = list.index_count();
        let tex_batches = list.texture_batch_count();
        let text_batches = list.text_batch_count();
        let quads = list.quad_count;
        let glyphs = list.glyph_quads;

        // Warm draw list rebuilds: timing and allocation count.
        let warm_iters = 50u32;
        let t3 = Instant::now();
        let allocs1 = ALLOCS.load(Ordering::Relaxed);
        for _ in 0..warm_iters {
            list.build_into(&tree, &layout, &mut shaper);
        }
        let warm_draw_us = t3.elapsed().as_secs_f64() * 1e6 / warm_iters as f64;
        let warm_allocs = ALLOCS.load(Ordering::Relaxed) - allocs1;
        assert_eq!(
            (list.vertex_count(), list.index_count()),
            (verts, indices),
            "warm rebuild changed geometry"
        );

        // Layout recompute with warm shaper caches (dirty flag set explicitly).
        engine.invalidate();
        let t4 = Instant::now();
        {
            let _ = engine.layout(&tree, &mut shaper, viewport, 1.0);
        }
        let warm_layout_us = t4.elapsed().as_secs_f64() * 1e6;

        let atlas_pages = shaper.page_count();
        let atlas_bytes = shaper.atlas_bytes();
        let glyph_cache = shaper.glyph_cache_len();
        let shapes = shaper.shaped_count();
        let shape_passes = shaper.shape_passes;

        println!(
            "{}x{} scale={:.3} visible={} | layout cold={:.3}ms warm={:.3}ms hit={:.3}us ({:.3}us/node) | draw cold={:.3}ms warm={:.3}ms ({:.3}us/node) allocs cold={} warm={} | verts={} idx={} tex_batches={} text_batches={} quads={} glyphs={} | atlas pages={} bytes={} glyphs_cached={} shapes={} passes={}",
            viewport[0] as u32,
            viewport[1] as u32,
            scale,
            visible_nodes,
            cold_layout_us / 1000.0,
            warm_layout_us / 1000.0,
            hit_us,
            warm_layout_us / node_count as f64,
            cold_draw_us / 1000.0,
            warm_draw_us / 1000.0,
            warm_draw_us / node_count as f64,
            cold_allocs,
            warm_allocs,
            verts,
            indices,
            tex_batches,
            text_batches,
            quads,
            glyphs,
            atlas_pages,
            atlas_bytes,
            glyph_cache,
            shapes,
            shape_passes,
        );
        println!(
            "    targets: layout_warm {:.3}ms <= 0.300ms: {} | draw_warm {:.3}ms <= 0.500ms: {} | warm allocs per rebuild: {}",
            warm_layout_us / 1000.0,
            warm_layout_us <= 300.0,
            warm_draw_us / 1000.0,
            warm_draw_us <= 500.0,
            warm_allocs / warm_iters as usize
        );

        records.push(format!(
            "  {{\"width\": {}, \"height\": {}, \"scale\": {:.5}, \"nodes\": {}, \"visible\": {}, \"layout_cold_us\": {:.2}, \"layout_warm_us\": {:.2}, \"layout_hit_us\": {:.4}, \"draw_cold_us\": {:.2}, \"draw_warm_us\": {:.2}, \"allocs_cold\": {}, \"allocs_warm\": {}, \"vertices\": {}, \"indices\": {}, \"texture_batches\": {}, \"text_batches\": {}, \"quads\": {}, \"glyph_quads\": {}, \"atlas_pages\": {}, \"atlas_bytes\": {}, \"glyph_cache\": {}, \"shaped\": {}, \"shape_passes\": {}}}",
            viewport[0] as u32,
            viewport[1] as u32,
            scale,
            node_count,
            visible_nodes,
            cold_layout_us,
            warm_layout_us,
            hit_us,
            cold_draw_us,
            warm_draw_us,
            cold_allocs,
            warm_allocs / warm_iters as usize,
            verts,
            indices,
            tex_batches,
            text_batches,
            quads,
            glyphs,
            atlas_pages,
            atlas_bytes,
            glyph_cache,
            shapes,
            shape_passes
        ));
    }

    let total_allocs = ALLOCS.load(Ordering::Relaxed);
    let total_bytes = ALLOC_BYTES.load(Ordering::Relaxed);
    println!(
        "total allocations during run: {} ({} bytes)",
        total_allocs, total_bytes
    );

    if let Ok(dir) = std::env::var("PI_SCRATCH_DIR") {
        let path = std::path::Path::new(&dir).join("w7_ui_core.json");
        let json = format!(
            "{{\n  \"crate\": \"gwe-ui\",\n  \"nodes\": {},\n  \"results\": [\n{}\n  ]\n}}\n",
            node_count,
            records.join(",\n")
        );
        match std::fs::write(&path, json) {
            Ok(_) => println!("dump written: {}", path.display()),
            Err(e) => println!("warning: cannot write {}: {}", path.display(), e),
        }
    }
    let _ = &mut tree;
    let _ = &mut engine;
}

fn approx(a: f32, b: f32, eps: f32) -> bool {
    (a - b).abs() <= eps
}
