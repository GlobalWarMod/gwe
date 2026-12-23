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
fn build_widgets_screen(theme: Theme) -> (UiTree, NodeId, NodeId, u64) {
    let tokens = theme.tokens.clone();
    let mut tree = UiTree::new(theme);
    let root = tree.root();

    let panel = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::center())
            .size(Dimension::pct(75.0), Dimension::pct(85.0))
            .column()
            .gap(8.0)
            .padding(12.0)
            .background(tokens.surface)
            .border(tokens.border, 1.0)
            .radius(tokens.radius_large),
    );
    let tabs = tree.tabs(
        panel,
        TabsData::new(
            vec![
                "General".into(),
                "Video".into(),
                "Audio".into(),
                "Controls".into(),
                "Addons".into(),
            ],
            1,
        ),
        NodeProps::new().width(Dimension::pct(100.0)),
    );
    let _ = tabs;
    // Toolbar row: checkboxes + slider + buttons.
    let toolbar = tree.view(
        panel,
        NodeProps::new().row().gap(10.0).height(Dimension::dp(32.0)),
    );
    for i in 0..3 {
        tree.checkbox(
            toolbar,
            CheckboxData::new(format!("Option {}", i + 1), i % 2 == 0),
            NodeProps::new().height(Dimension::dp(24.0)),
        );
    }
    let slider = tree.slider(
        toolbar,
        SliderData::new(0.0, 100.0, 65.0).step(5.0),
        NodeProps::new()
            .height(Dimension::dp(28.0))
            .width(Dimension::dp(220.0)),
    );
    tree.spacer(toolbar, NodeProps::new().grow(1.0));
    let action_btn = tree.button(
        toolbar,
        "Apply",
        NodeProps::new()
            .font_size(14.0)
            .size(Dimension::dp(110.0), Dimension::dp(30.0)),
    );
    // Wide slider.
    tree.slider(
        panel,
        SliderData::new(0.0, 1.0, 0.35),
        NodeProps::new().height(Dimension::dp(26.0)),
    );
    // Virtual list with 1000 rows, 400dp tall viewport, 24dp rows (17 visible).
    let items: Vec<String> = (0..1000).map(|i| format!("List item {}", i + 1)).collect();
    let list = tree.virtual_list(
        panel,
        VirtualListData::new(items, 24.0).font_size(13.0),
        NodeProps::new()
            .width(Dimension::pct(100.0))
            .height(Dimension::dp(400.0)),
    );
    // Settings grid: 8 columns x 12 rows of small cells (icon + label).
    let grid = tree.view(
        panel,
        NodeProps::new()
            .grow(1.0)
            .grid(
                (0..8).map(|_| Dimension::pct(12.5)).collect(),
                (0..12).map(|_| Dimension::dp(22.0)).collect(),
            )
            .gap(4.0),
    );
    let mut cells = 0u64;
    for i in 0..96 {
        let cell = tree.view(
            grid,
            NodeProps::new()
                .row()
                .gap(4.0)
                .padding_xy(4.0, 2.0)
                .size(Dimension::pct(100.0), Dimension::dp(22.0))
                .background(tokens.surface_alt)
                .radius(2.0),
        );
        tree.text(
            cell,
            format!("S{}", i + 1),
            NodeProps::new()
                .font_size(11.0)
                .text_color(tokens.text_muted),
        );
        cells += 1;
    }
    let footer = tree.view(panel, NodeProps::new().row().gap(8.0));
    tree.button(
        footer,
        "Reset",
        NodeProps::new().height(Dimension::dp(32.0)),
    );
    tree.spacer(footer, NodeProps::new().grow(1.0));
    tree.button(
        footer,
        "Close",
        NodeProps::new().height(Dimension::dp(32.0)),
    );
    tree.tooltip(
        action_btn,
        TooltipData::new("Apply settings").visible(true),
        NodeProps::new()
            .anchor(Anchor::bottom_left().with_offset(0.0, 4.0))
            .width(Dimension::dp(140.0)),
    );
    (tree, list, slider, cells)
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

    // ---- Wave 9 (UI-3) widgets screen: tabs + sliders + checkboxes +
    // virtual list (1000 rows) + 96-cell grid + tooltip ----
    let mut theme_w = Theme::default();
    theme_w.tokens.font_family = "DroidSans".to_string();
    let (mut wtree, wlist, wslider, wcells) = build_widgets_screen(theme_w);
    let mut wengine = LayoutEngine::new();
    let mut wshaper = TextShaper::new({
        let mut b = FontBook::new();
        b.add("DroidSans", FONT_BYTES.to_vec());
        b
    });
    let mut wlist_draw = UiDrawList::new();
    let wnodes = wtree.len();
    println!(
        "widgets screen: {} nodes ({} grid cells, virtual list 1000 rows, 2 sliders, 3 checkboxes, tabs, tooltip)",
        wnodes, wcells
    );
    let mut wrecords: Vec<String> = Vec::new();
    for viewport in viewports {
        wengine.invalidate();
        let t0 = Instant::now();
        {
            let _ = wengine.layout(&wtree, &mut wshaper, viewport, 1.0);
        }
        let cold_layout_us = t0.elapsed().as_secs_f64() * 1e6;
        let hit_iters = 100u32;
        let t1 = Instant::now();
        for _ in 0..hit_iters {
            let _ = wengine.layout(&wtree, &mut wshaper, viewport, 1.0);
        }
        let hit_us = t1.elapsed().as_secs_f64() * 1e6 / hit_iters as f64;
        let layout = wengine.layout(&wtree, &mut wshaper, viewport, 1.0).clone();

        let mut visible_nodes = 0usize;
        for node in wtree.nodes() {
            if layout.is_visible(node.id) {
                visible_nodes += 1;
                let r = layout.rect(node.id);
                assert!(r.is_finite(), "non-finite rect for {:?}", node.id);
            }
        }
        let list_rect = layout.rect(wlist);
        let m = wtree
            .node(wlist)
            .virtual_list()
            .unwrap()
            .metrics(list_rect, layout.scale.scale);
        let rows_visible = m.last_row - m.first_row;

        // Cold draw list build (first at this viewport: shapes visible rows).
        let allocs0 = ALLOCS.load(Ordering::Relaxed);
        let t2 = Instant::now();
        wlist_draw.build_into(&wtree, &layout, &mut wshaper);
        let cold_draw_us = t2.elapsed().as_secs_f64() * 1e6;
        let cold_allocs = ALLOCS.load(Ordering::Relaxed) - allocs0;
        let verts = wlist_draw.vertex_count();
        let indices = wlist_draw.index_count();
        let tex_batches = wlist_draw.texture_batch_count();
        let text_batches = wlist_draw.text_batch_count();
        let quads = wlist_draw.quad_count;
        let glyphs = wlist_draw.glyph_quads;
        let clips = wlist_draw.clip_count();

        // Warm rebuilds: timing + allocations (must be 0).
        let warm_iters = 50u32;
        let allocs1 = ALLOCS.load(Ordering::Relaxed);
        let t3 = Instant::now();
        for _ in 0..warm_iters {
            wlist_draw.build_into(&wtree, &layout, &mut wshaper);
        }
        let warm_draw_us = t3.elapsed().as_secs_f64() * 1e6 / warm_iters as f64;
        let warm_allocs = ALLOCS.load(Ordering::Relaxed) - allocs1;
        assert_eq!(
            (wlist_draw.vertex_count(), wlist_draw.index_count()),
            (verts, indices)
        );

        // Cached rebuild: second call must be a no-op (~0 us).
        assert!(wlist_draw.build_cached(&wtree, &layout, &mut wshaper));
        let cache_iters = 100u32;
        let t4 = Instant::now();
        for _ in 0..cache_iters {
            let _ = wlist_draw.build_cached(&wtree, &layout, &mut wshaper);
        }
        let cache_hit_us = t4.elapsed().as_secs_f64() * 1e6 / cache_iters as f64;

        // Warm layout recompute (taffy rebuild with warm text shape cache),
        // averaged over 20 invalidate+layout rounds to smooth scheduling noise.
        let warm_layout_iters = 20u32;
        let t5 = Instant::now();
        for _ in 0..warm_layout_iters {
            wengine.invalidate();
            let _ = wengine.layout(&wtree, &mut wshaper, viewport, 1.0);
        }
        let warm_layout_us = t5.elapsed().as_secs_f64() * 1e6 / warm_layout_iters as f64;

        println!(
            "    widgets {}x{} scale={:.3} visible={} rows={}/1000 | layout cold={:.3}ms warm={:.3}ms hit={:.3}us | draw cold={:.3}ms warm={:.3}ms cached_hit={:.3}us allocs cold={} warm={} | verts={} idx={} tex_batches={} text_batches={} clips={} quads={} glyphs={}",
            viewport[0] as u32,
            viewport[1] as u32,
            layout.scale.scale,
            visible_nodes,
            rows_visible,
            cold_layout_us / 1000.0,
            warm_layout_us / 1000.0,
            hit_us,
            cold_draw_us / 1000.0,
            warm_draw_us / 1000.0,
            cache_hit_us,
            cold_allocs,
            warm_allocs,
            verts,
            indices,
            tex_batches,
            text_batches,
            clips,
            quads,
            glyphs
        );
        println!(
            "    widgets targets: layout_warm {:.3}ms <= 0.300ms: {} | draw_warm {:.3}ms <= 0.500ms: {} | warm allocs/rebuild: {} | rows drawn {} of 1000",
            warm_layout_us / 1000.0,
            warm_layout_us <= 300.0,
            warm_draw_us / 1000.0,
            warm_draw_us <= 500.0,
            warm_allocs / warm_iters as usize,
            rows_visible
        );
        wrecords.push(format!(
            "  {{\"width\": {}, \"height\": {}, \"scale\": {:.5}, \"nodes\": {}, \"visible\": {}, \"layout_cold_us\": {:.2}, \"layout_warm_us\": {:.2}, \"layout_hit_us\": {:.4}, \"draw_cold_us\": {:.2}, \"draw_warm_us\": {:.2}, \"draw_cached_hit_us\": {:.4}, \"allocs_cold\": {}, \"allocs_warm\": {}, \"vertices\": {}, \"indices\": {}, \"texture_batches\": {}, \"text_batches\": {}, \"clips\": {}, \"quads\": {}, \"glyph_quads\": {}, \"vlist_rows_drawn\": {}}}",
            viewport[0] as u32,
            viewport[1] as u32,
            layout.scale.scale,
            wnodes,
            visible_nodes,
            cold_layout_us,
            warm_layout_us,
            hit_us,
            cold_draw_us,
            warm_draw_us,
            cache_hit_us,
            cold_allocs,
            warm_allocs / warm_iters as usize,
            verts,
            indices,
            tex_batches,
            text_batches,
            clips,
            quads,
            glyphs,
            rows_visible
        ));
    }

    // Virtual list scrolling: wheel to middle and to the end at 1920x1080.
    {
        let viewport = [1920.0f32, 1080.0];
        let layout = wengine.layout(&wtree, &mut wshaper, viewport, 1.0).clone();
        let lr = layout.rect(wlist);
        let cx = lr.center()[0];
        let cy = lr.center()[1];
        wtree.handle_event(UiEvent::PointerMove { x: cx, y: cy }, &layout);
        let layout = wengine.layout(&wtree, &mut wshaper, viewport, 1.0).clone();
        let layout_count_before = wengine.layout_count;
        let t = Instant::now();
        wtree.handle_event(UiEvent::Wheel { delta_y: 12000.0 }, &layout);
        let wheel_mid_us = t.elapsed().as_secs_f64() * 1e6;
        let list_a = UiDrawList::build(&wtree, &layout, &mut wshaper);
        let mid_off = wtree.scroll_offset(wlist).unwrap();
        let mid_rows = {
            let m = wtree
                .node(wlist)
                .virtual_list()
                .unwrap()
                .metrics(lr, 1.0);
            (m.first_row, m.last_row)
        };
        let t = Instant::now();
        wtree.handle_event(UiEvent::Wheel { delta_y: 1.0e6 }, &layout);
        let wheel_end_us = t.elapsed().as_secs_f64() * 1e6;
        let list_b = UiDrawList::build(&wtree, &layout, &mut wshaper);
        let end_rows = {
            let m = wtree
                .node(wlist)
                .virtual_list()
                .unwrap()
                .metrics(lr, 1.0);
            (m.first_row, m.last_row)
        };
        // Layout cache must not be invalidated by virtual-list scrolling.
        let _ = wengine.layout(&wtree, &mut wshaper, viewport, 1.0);
        let layout_after = wengine.layout_count;
        println!(
            "    vlist scroll @1920x1080: mid offset={:.0}dp rows={:?} quads={} glyphs={} wheel={:.2}us | end rows={:?} quads={} glyphs={} wheel={:.2}us | layout_recomputes_from_scrolling={}",
            mid_off,
            mid_rows,
            list_a.quad_count,
            list_a.glyph_quads,
            wheel_mid_us,
            end_rows,
            list_b.quad_count,
            list_b.glyph_quads,
            wheel_end_us,
            layout_after - layout_count_before
        );
        // Slider drag check (no panic, updates value + emits action).
        let sr = layout.rect(wslider);
        wtree.handle_event(
            UiEvent::PointerMove {
                x: sr.x + sr.w * 0.5,
                y: sr.center()[1],
            },
            &layout,
        );
        wtree.handle_event(
            UiEvent::PointerDown {
                button: PointerButton::Left,
            },
            &layout,
        );
        wtree.handle_event(
            UiEvent::PointerUp {
                button: PointerButton::Left,
            },
            &layout,
        );
        let actions = wtree.take_actions().len();
        println!(
            "    slider interaction: value={:.2} actions_emitted={}",
            wtree.slider_value(wslider).unwrap_or(-1.0),
            actions
        );
    }

    let total_allocs_b = ALLOCS.load(Ordering::Relaxed);
    let total_bytes_b = ALLOC_BYTES.load(Ordering::Relaxed);
    println!(
        "total allocations during run (incl. widgets screen): {} ({} bytes)",
        total_allocs_b, total_bytes_b
    );

    if let Ok(dir) = std::env::var("PI_SCRATCH_DIR") {
        let path = std::path::Path::new(&dir).join("w9_ui_widgets.json");
        let json = format!(
            "{{\n  \"crate\": \"gwe-ui\",\n  \"nodes\": {},\n  \"results\": [\n{}\n  ]\n}}\n",
            wnodes,
            wrecords.join(",\n")
        );
        if let Err(e) = std::fs::write(&path, json) {
            println!("warning: cannot write {}: {}", path.display(), e);
        } else {
            println!("widgets dump written: {}", path.display());
        }
    }
    let _ = (&mut wtree, &mut wengine);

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
