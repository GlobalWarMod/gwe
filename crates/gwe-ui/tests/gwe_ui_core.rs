//! Integration tests for the new `gwe-ui` core (UI-1). All tests use the
//! built-in `DroidSans.ttf` fixture; the real GlobalWar data check is a smoke
//! test that skips when `D:\Games\GlobalWarRust` is absent.

use std::path::Path;

use gwe_ui::draw::{emit_nine_slice_quads, MODE_QUAD, MODE_SDF, MODE_SOLID, MODE_TEXT};
use gwe_ui::*;

const FONT_BYTES: &[u8] = include_bytes!("fixtures/DroidSans.ttf");

fn test_theme() -> Theme {
    let mut t = Theme::default();
    t.tokens.font_family = "DroidSans".to_string();
    t
}

fn test_shaper() -> TextShaper {
    let mut book = FontBook::new();
    book.add("DroidSans", FONT_BYTES.to_vec());
    TextShaper::new(book)
}

fn approx(a: f32, b: f32, eps: f32) -> bool {
    (a - b).abs() <= eps
}

#[test]
fn adaptive_layout_four_resolutions() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();

    let menu = tree.view(
        root,
        NodeProps::new()
            .width(Dimension::pct(50.0))
            .height(Dimension::dp(200.0))
            .row()
            .gap(8.0)
            .background(Color::from_rgb8(20, 20, 30)),
    );
    let mut columns = Vec::new();
    for _ in 0..3 {
        let col = tree.view(
            menu,
            NodeProps::new().grow(1.0).height(Dimension::dp(200.0)).background(Color::from_rgb8(30, 30, 40)),
        );
        columns.push(col);
    }

    let hud_left = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::bottom_left().with_offset(16.0, 16.0))
            .size(Dimension::dp(300.0), Dimension::dp(80.0))
            .background(Color::from_rgb8(10, 12, 16)),
    );
    let hud_text = tree.text(
        hud_left,
        "Здоровье: 100 / 100",
        NodeProps::new().font_size(16.0).padding(8.0),
    );

    let fps = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::top_right().with_offset(12.0, 12.0))
            .size(Dimension::dp(120.0), Dimension::dp(32.0))
            .background(Color::from_rgb8(10, 12, 16)),
    );

    let breakpoint_panel = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::bottom_right())
            .size(Dimension::dp(260.0), Dimension::dp(70.0))
            .background(Color::from_rgb8(40, 20, 20))
            .when(When::MinWidth(2560.0))
            .when_style(StyleOverride {
                background: Some(Color::from_rgb8(80, 40, 40)),
                ..Default::default()
            }),
    );

    let center_node = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::center())
            .size(Dimension::dp(100.0), Dimension::dp(50.0))
            .background(Color::from_rgb8(50, 50, 50)),
    );

    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let cases: [([f32; 2], f32); 4] = [
        ([1280.0, 720.0], 2.0 / 3.0),
        ([1920.0, 1080.0], 1.0),
        ([2560.0, 1080.0], 1.0),
        ([3840.0, 2160.0], 2.0),
    ];
    for (viewport, expected_scale) in cases {
        let layout = engine.layout(&tree, &mut shaper, viewport, 1.0);
        let scale = layout.scale.scale;
        assert!(
            approx(scale, expected_scale, 1e-4),
            "viewport {:?}: scale {} != {}",
            viewport,
            scale,
            expected_scale
        );

        // Every visible rect is finite and inside the viewport.
        for node in tree.nodes() {
            if !layout.is_visible(node.id) {
                continue;
            }
            let r = layout.rect(node.id);
            assert!(r.is_finite(), "non-finite rect for node {:?}", node.id);
            assert!(rect_inside(r, viewport, 0.75), "node {:?} rect {:?} outside {:?}", node.id, r, viewport);
        }

        // Bottom-left anchor.
        let r = layout.rect(hud_left);
        assert!(approx(r.x, 16.0 * scale, 0.5), "hud x {} vs {}", r.x, 16.0 * scale);
        assert!(approx(r.bottom(), viewport[1] - 16.0 * scale, 0.5));
        assert!(approx(r.w, 300.0 * scale, 0.5));
        assert!(approx(r.h, 80.0 * scale, 0.5));

        // Top-right anchor.
        let r = layout.rect(fps);
        assert!(approx(r.right(), viewport[0] - 12.0 * scale, 0.5));
        assert!(approx(r.y, 12.0 * scale, 0.5));

        // Center anchor.
        let r = layout.rect(center_node);
        assert!(approx(r.center()[0], viewport[0] * 0.5, 0.5));
        assert!(approx(r.center()[1], viewport[1] * 0.5, 0.5));

        // Percent width and grow columns.
        let mr = layout.rect(menu);
        assert!(approx(mr.w, viewport[0] * 0.5, 0.75), "menu width {} vs {}", mr.w, viewport[0] * 0.5);
        assert!(approx(mr.h, 200.0 * scale, 0.75));
        let expected_col = (mr.w - 2.0 * 8.0 * scale) / 3.0;
        for &col in &columns {
            let cr = layout.rect(col);
            assert!(approx(cr.w, expected_col, 0.75), "col width {} vs {}", cr.w, expected_col);
            assert!(cr.x >= mr.x && cr.right() <= mr.right() + 0.5);
        }

        // Text inside the HUD panel is laid out and visible.
        assert!(layout.rect(hud_text).w > 0.0);

        // Breakpoint node only at >= 2560 px width.
        let bp_visible = layout.is_visible(breakpoint_panel);
        if viewport[0] >= 2560.0 {
            assert!(bp_visible);
            let br = layout.rect(breakpoint_panel);
            assert!(approx(br.right(), viewport[0], 0.5));
            assert!(approx(br.bottom(), viewport[1], 0.5));
            assert!(approx(br.w, 260.0 * scale, 0.5));
        } else {
            assert!(!bp_visible);
        }
    }
}

#[test]
fn dpi_and_user_scale() {
    let s = UiScale::from_viewport([1920.0, 1080.0], 1.0);
    assert!(approx(s.dp(100.0), 100.0, 1e-4));
    let s = UiScale::from_viewport([1920.0, 1080.0], 1.5);
    assert!(approx(s.dp(100.0), 150.0, 1e-3));
    let s = UiScale::from_viewport([3840.0, 2160.0], 1.0);
    assert!(approx(s.dp(100.0), 200.0, 1e-3));
    let s = UiScale::from_viewport([2560.0, 1080.0], 1.0);
    assert!(approx(s.dp(100.0), 100.0, 1e-3));
    // User scale clamps to 0.75..=2.0.
    let s = UiScale::from_viewport([1920.0, 1080.0], 9.0);
    assert!(approx(s.dp(100.0), 200.0, 1e-3));
    let s = UiScale::from_viewport([1920.0, 1080.0], 0.1);
    assert!(approx(s.dp(100.0), 75.0, 1e-3));

    // Layout respects user scale.
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let panel = tree.view(root, NodeProps::new().size(Dimension::dp(200.0), Dimension::dp(100.0)));
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.0);
    assert!(approx(layout.rect(panel).w, 200.0, 0.5));
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.5);
    assert!(approx(layout.rect(panel).w, 300.0, 0.5));
    let layout = engine.layout(&tree, &mut shaper, [3840.0, 2160.0], 1.0);
    assert!(approx(layout.rect(panel).w, 400.0, 0.5));
}

#[test]
fn nine_slice_quads_and_uv() {
    let scale = UiScale::from_viewport([1920.0, 1080.0], 1.0);
    let mut quads = Vec::new();
    emit_nine_slice_quads(
        Rect::new(0.0, 0.0, 100.0, 60.0),
        [200.0, 120.0],
        [10.0, 10.0, 10.0, 10.0],
        &scale,
        &mut quads,
    );
    assert_eq!(quads.len(), 9);
    // Top-left corner quad: 10x10 dst, UV 0..10/200 x 0..10/120.
    let (pos, size, uv0, uv1) = quads[0];
    assert!(approx(pos[0], 0.0, 1e-4) && approx(pos[1], 0.0, 1e-4));
    assert!(approx(size[0], 10.0, 1e-4) && approx(size[1], 10.0, 1e-4));
    assert!(approx(uv0[0], 0.0, 1e-4) && approx(uv1[0], 0.05, 1e-4));
    assert!(approx(uv0[1], 0.0, 1e-4) && approx(uv1[1], 10.0 / 120.0, 1e-4));
    // Center quad spans the stretched middle.
    let center = quads[4];
    assert!(approx(center.0[0], 10.0, 1e-3) && approx(center.1[0], 80.0, 1e-3));
    assert!(approx(center.2[0], 0.05, 1e-4) && approx(center.3[0], 0.95, 1e-4));
    assert!(approx(center.2[1], 10.0 / 120.0, 1e-4) && approx(center.3[1], 110.0 / 120.0, 1e-4));

    // Draw list integration: an image node with 9-slice margins emits 9 quads.
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let img = tree.image(
        root,
        "ui\\test\\frame",
        NodeProps::new()
            .size(Dimension::dp(100.0), Dimension::dp(60.0))
            .texture_size(200.0, 120.0)
            .nine_slice([10.0, 10.0, 10.0, 10.0]),
    );
    let plain = tree.image(
        root,
        "ui\\test\\icon",
        NodeProps::new()
            .size(Dimension::dp(32.0), Dimension::dp(32.0))
            .texture_size(32.0, 32.0),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.0);
    assert!(layout.is_visible(img) && layout.is_visible(plain));
    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_eq!(list.quad_count, 10, "9 sliced + 1 plain");
    assert_eq!(list.vertex_count(), 40);
    assert_eq!(list.index_count(), 60);
    assert_eq!(list.texture_batch_count(), 2);
    assert_eq!(list.texture_batches[0].texture, "ui\\test\\frame");
    assert_eq!(list.texture_batches[0].index_range, 0..54);
    assert_eq!(list.texture_batches[1].texture, "ui\\test\\icon");
    assert_eq!(list.texture_batches[1].index_range, 54..60);
    for v in &list.vertices {
        assert_eq!(v.mode, MODE_QUAD);
        assert!(v.uv[0] >= 0.0 && v.uv[0] <= 1.0 && v.uv[1] >= 0.0 && v.uv[1] <= 1.0);
        assert!(v.radius == 0.0);
    }
}

#[test]
fn text_shaping_cyrillic_wrap_ellipsis_atlas() {
    let mut shaper = test_shaper();
    // Cyrillic + Latin shaping.
    let id = shaper.shape(&ShapeRequest {
        text: "Привет, мир! Hello, world!",
        family: "DroidSans",
        px: 20.0,
        weight: 400,
        wrap: false,
        max_width: None,
        ellipsis: false,
        max_lines: 0,
    });
    let shaped = shaper.shaped(id).clone();
    assert!(shaped.width > 100.0, "width {}", shaped.width);
    assert!(shaped.height > 10.0);
    assert!(shaped.glyphs.len() >= 20, "glyphs {}", shaped.glyphs.len());
    assert!(!shaped.truncated);

    // Cache hit: same request, no new shaping pass.
    let passes = shaper.shape_passes;
    let id2 = shaper.shape(&ShapeRequest {
        text: "Привет, мир! Hello, world!",
        family: "DroidSans",
        px: 20.0,
        weight: 400,
        wrap: false,
        max_width: None,
        ellipsis: false,
        max_lines: 0,
    });
    assert_eq!(id, id2);
    assert_eq!(shaper.shape_passes, passes);
    assert!(shaper.shape_cache_hits >= 1);

    // Word wrap.
    let wrap_id = shaper.shape(&ShapeRequest {
        text: "The quick brown fox jumps over the lazy dog and keeps running far away",
        family: "DroidSans",
        px: 16.0,
        weight: 400,
        wrap: true,
        max_width: Some(120.0),
        ellipsis: false,
        max_lines: 0,
    });
    let wrapped = shaper.shaped(wrap_id).clone();
    assert!(wrapped.lines.len() > 1, "lines {}", wrapped.lines.len());
    assert!(wrapped.width <= 120.5, "wrapped width {}", wrapped.width);
    assert!(wrapped.height >= wrapped.lines.len() as f32 * 10.0);
    for line in &wrapped.lines {
        assert!(line.width <= 120.5, "line width {}", line.width);
    }

    // Ellipsis with no wrap.
    let ell_id = shaper.shape(&ShapeRequest {
        text: "Очень длинный текст для проверки многоточия в узком поле",
        family: "DroidSans",
        px: 16.0,
        weight: 400,
        wrap: false,
        max_width: Some(80.0),
        ellipsis: true,
        max_lines: 0,
    });
    let ell = shaper.shaped(ell_id);
    assert!(ell.truncated);
    assert!(ell.width <= 80.01, "ellipsis width {}", ell.width);
    assert!(ell.width > 10.0);
    assert!(!ell.glyphs.is_empty());

    // Ellipsis with wrap + max_lines.
    let ell2_id = shaper.shape(&ShapeRequest {
        text: "Очень длинный текст для проверки многоточия в узком поле с переносами строк",
        family: "DroidSans",
        px: 16.0,
        weight: 400,
        wrap: true,
        max_width: Some(90.0),
        ellipsis: true,
        max_lines: 2,
    });
    let ell2 = shaper.shaped(ell2_id);
    assert!(ell2.truncated);
    assert!(ell2.lines.len() <= 2, "lines {}", ell2.lines.len());

    // Draw list + glyph atlas. Three different font sizes live in separate
    // size buckets (page per size).
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let t1 = tree.text(
        root,
        "Привет, мир! Hello, UI!",
        NodeProps::new().font_size(12.0).width(Dimension::dp(400.0)),
    );
    let t2 = tree.text(
        root,
        "Кириллица и Latin 12345",
        NodeProps::new().font_size(24.0).width(Dimension::dp(400.0)),
    );
    let t3 = tree.text(
        root,
        "Заголовок HUD",
        NodeProps::new().font_size(32.0).width(Dimension::dp(400.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut list = UiDrawList::new();
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.0);
    let atlas_rev_before = shaper.atlas_revision();
    assert!(layout.is_visible(t1) && layout.is_visible(t2) && layout.is_visible(t3));
    list.build_into(&tree, &layout, &mut shaper);
    assert!(list.glyph_quads > 10, "glyph quads {}", list.glyph_quads);
    assert_eq!(
        atlas_rev_before, 0,
        "layout must not rasterize glyphs into the atlas"
    );
    let atlas_rev_after = shaper.atlas_revision();
    assert!(atlas_rev_after > 0, "draw list build rasterized glyphs");
    assert_eq!(atlas_rev_after, shaper.rasterized_glyphs as u64);
    assert!(!list.text_batches.is_empty());
    for b in &list.text_batches {
        assert!(b.index_range.end > b.index_range.start);
    }
    for v in &list.vertices {
        if v.mode == MODE_TEXT {
            assert!(v.uv[0] >= 0.0 && v.uv[0] <= 1.0 && v.uv[1] >= 0.0 && v.uv[1] <= 1.0);
        }
    }
    // Atlas pages: at least one per font size bucket, each within limits.
    let pages = shaper.pages().to_vec();
    assert!(pages.len() >= 3, "pages {}", pages.len());
    let mut buckets: Vec<u32> = pages.iter().map(|p| p.px_q).collect();
    buckets.sort_unstable();
    buckets.dedup();
    assert!(buckets.len() >= 3, "size buckets {:?}", buckets);
    for p in &pages {
        assert!(p.width <= 2048 && p.height <= 2048);
        assert_eq!(p.pixels.len(), (p.width * p.height * 4) as usize);
    }
    assert!(shaper.rasterized_glyphs > 10);

    // Rebuild: all glyphs cached, no new shaping/rasterization.
    let raster_before = shaper.rasterized_glyphs;
    let passes_before = shaper.shape_passes;
    let (v_before, i_before) = (list.vertex_count(), list.index_count());
    list.build_into(&tree, &layout, &mut shaper);
    assert_eq!(list.vertex_count(), v_before);
    assert_eq!(list.index_count(), i_before);
    assert_eq!(shaper.rasterized_glyphs, raster_before);
    assert_eq!(
        shaper.atlas_revision(),
        atlas_rev_after,
        "cached rebuild must not touch the atlas"
    );
    assert_eq!(shaper.shape_passes, passes_before);

    // Missing family falls back to a registered font.
    let fb_id = shaper.shape(&ShapeRequest {
        text: "Fallback текст",
        family: "NoSuchFamily",
        px: 16.0,
        weight: 400,
        wrap: false,
        max_width: None,
        ellipsis: false,
        max_lines: 0,
    });
    let fb = shaper.shaped(fb_id);
    assert!(!fb.glyphs.is_empty());
    assert!(fb.width > 0.0);
}

#[test]
fn theme_and_states_change_colors() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let btn = tree.button(root, "Играть", NodeProps::new());
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let mut list = UiDrawList::new();

    let bg_color = |list: &UiDrawList| -> Option<[f32; 4]> {
        list.vertices
            .iter()
            .find(|v| v.mode == MODE_SOLID || v.mode == MODE_SDF)
            .map(|v| v.color)
    };
    let text_color = |list: &UiDrawList| -> Option<[f32; 4]> {
        list.vertices
            .iter()
            .find(|v| v.mode == MODE_TEXT)
            .map(|v| v.color)
    };

    let tokens = tree.theme().tokens.clone();
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.0);
    list.build_into(&tree, &layout, &mut shaper);
    let normal_bg = bg_color(&list).unwrap();
    assert!(approx(normal_bg[0], tokens.surface_alt.r, 1e-4));
    let normal_text = text_color(&list).unwrap();

    tree.set_state(btn, State::Hover);
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.0);
    list.build_into(&tree, &layout, &mut shaper);
    let hover_bg = bg_color(&list).unwrap();
    assert!(approx(hover_bg[0], tokens.primary_hover.r, 1e-4));
    assert_ne!(hover_bg, normal_bg);
    let hover_text = text_color(&list).unwrap();
    assert_ne!(hover_text, normal_text);

    tree.set_state(btn, State::Pressed);
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.0);
    list.build_into(&tree, &layout, &mut shaper);
    let pressed_bg = bg_color(&list).unwrap();
    assert!(approx(pressed_bg[0], tokens.primary_pressed.r, 1e-4));

    tree.set_state(btn, State::Disabled);
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.0);
    list.build_into(&tree, &layout, &mut shaper);
    let disabled_bg = bg_color(&list).unwrap();
    assert!(approx(disabled_bg[0], tokens.disabled_bg.r, 1e-4));

    // Per-node state override.
    tree.set_state(btn, State::Hover);
    let custom = Color::from_rgb8(255, 0, 128);
    tree.set_state_style(
        btn,
        State::Hover,
        StyleOverride {
            background: Some(custom),
            ..Default::default()
        },
    );
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.0);
    list.build_into(&tree, &layout, &mut shaper);
    let custom_bg = bg_color(&list).unwrap();
    assert!(approx(custom_bg[0], custom.r, 1e-4));
    assert!(approx(custom_bg[1], custom.g, 1e-4));

    // Theme token change is picked up after set_theme.
    let mut new_theme = test_theme();
    new_theme.tokens.surface_alt = Color::from_rgb8(1, 2, 3);
    tree.set_theme(new_theme);
    tree.set_state(btn, State::Normal);
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.0);
    list.build_into(&tree, &layout, &mut shaper);
    let themed_bg = bg_color(&list).unwrap();
    assert!(approx(themed_bg[0], 1.0 / 255.0, 1e-4));
}

#[test]
fn hit_test_and_focus_traversal() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let panel = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(100.0, 100.0))
            .size(Dimension::dp(400.0), Dimension::dp(300.0))
            .background(Color::from_rgb8(20, 24, 30)),
    );
    let b1 = tree.button(
        panel,
        "Один",
        NodeProps::new()
            .size(Dimension::dp(120.0), Dimension::dp(40.0)),
    );
    let b2 = tree.button(
        panel,
        "Два",
        NodeProps::new().size(Dimension::dp(120.0), Dimension::dp(40.0)),
    );
    let b_hidden = tree.button(
        panel,
        "Скрытая",
        NodeProps::new()
            .size(Dimension::dp(120.0), Dimension::dp(40.0))
            .when(When::MinWidth(5000.0)),
    );
    let b_outside = tree.button(
        root,
        "Снаружи",
        NodeProps::new()
            .anchor(Anchor::bottom_right().with_offset(20.0, 20.0))
            .size(Dimension::dp(100.0), Dimension::dp(40.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.0);

    let r1 = layout.rect(b1);
    let r2 = layout.rect(b2);
    let ro = layout.rect(b_outside);
    let rp = layout.rect(panel);
    assert!(layout.is_visible(b1) && layout.is_visible(b2) && layout.is_visible(b_outside));
    assert!(!layout.is_visible(b_hidden));

    // Hit inside buttons returns the button.
    let hit = tree.hit_test(&layout, r1.center());
    assert_eq!(hit, Some(b1));
    let hit = tree.hit_test(&layout, r2.center());
    assert_eq!(hit, Some(b2));
    let hit = tree.hit_test(&layout, ro.center());
    assert_eq!(hit, Some(b_outside));
    // Hit inside panel but outside children returns the panel.
    let hit = tree.hit_test(&layout, [rp.x + rp.w - 5.0, rp.y + rp.h - 5.0]);
    assert_eq!(hit, Some(panel));
    // Hit outside everything returns None (root has pointer_events=false).
    let hit = tree.hit_test(&layout, [5.0, 5.0]);
    assert_eq!(hit, None);
    // NaN point is ignored.
    assert_eq!(tree.hit_test(&layout, [f32::NAN, 0.0]), None);

    // Disabled button is skipped for hit-testing and focus.
    tree.set_state(b2, State::Disabled);
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.0);
    assert_eq!(tree.hit_test(&layout, r2.center()), Some(panel));

    // Focus order: b1 -> b_outside; b2 disabled, b_hidden invisible.
    let order = tree.focus_order(&layout);
    assert_eq!(order, vec![b1, b_outside]);
    assert_eq!(tree.focus_first(&layout), Some(b1));
    assert_eq!(tree.focus_next(&layout, None, true), Some(b1));
    assert_eq!(tree.focus_next(&layout, Some(b1), true), Some(b_outside));
    assert_eq!(tree.focus_next(&layout, Some(b_outside), true), Some(b1));
    assert_eq!(tree.focus_next(&layout, Some(b1), false), Some(b_outside));
    assert_eq!(tree.focus_next(&layout, None, false), Some(b_outside));
}

#[test]
fn layout_and_draw_cache_with_dirty_flags() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let panel = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::bottom_left().with_offset(8.0, 8.0))
            .size(Dimension::dp(220.0), Dimension::dp(60.0))
            .background(Color::from_rgb8(20, 20, 20)),
    );
    let label = tree.text(panel, "Cache test", NodeProps::new().font_size(16.0));
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let viewport = [1920.0, 1080.0];

    let rect1 = engine.layout(&tree, &mut shaper, viewport, 1.0).rect(panel);
    assert_eq!(engine.layout_count, 1);
    assert_eq!(engine.cache_hits, 0);

    // Same inputs → cache hit.
    let _ = engine.layout(&tree, &mut shaper, viewport, 1.0);
    let _ = engine.layout(&tree, &mut shaper, viewport, 1.0);
    assert_eq!(engine.layout_count, 1);
    assert_eq!(engine.cache_hits, 2);

    // Viewport change invalidates.
    let _ = engine.layout(&tree, &mut shaper, [1280.0, 720.0], 1.0);
    assert_eq!(engine.layout_count, 2);
    // User scale change invalidates.
    let _ = engine.layout(&tree, &mut shaper, [1280.0, 720.0], 1.5);
    assert_eq!(engine.layout_count, 3);
    // Back to original inputs: still invalidated because cache key is single-slot.
    let back_rect = engine.layout(&tree, &mut shaper, viewport, 1.0).rect(panel);
    assert_eq!(engine.layout_count, 4);
    assert_eq!(back_rect, rect1);

    // Node state change marks dirty.
    tree.set_state(label, State::Hover);
    let _ = engine.layout(&tree, &mut shaper, viewport, 1.0);
    assert_eq!(engine.layout_count, 5);
    // Explicit mark_dirty.
    tree.mark_dirty();
    let _ = engine.layout(&tree, &mut shaper, viewport, 1.0);
    assert_eq!(engine.layout_count, 6);
    // Text change marks dirty and changes layout width.
    let w_before = engine.layout_cache().rect(label).w;
    tree.set_text(label, "Cache test with a much longer label");
    let w_after = engine.layout(&tree, &mut shaper, viewport, 1.0).rect(label).w;
    assert_eq!(engine.layout_count, 7);
    assert!(w_after >= w_before);

    // Draw list rebuild produces identical output and uses the caches.
    let layout = engine.layout(&tree, &mut shaper, viewport, 1.0);
    let mut list = UiDrawList::new();
    list.build_into(&tree, &layout, &mut shaper);
    let v1 = list.vertex_count();
    let i1 = list.index_count();
    let q1 = list.quad_count;
    let g1 = list.glyph_quads;
    let passes = shaper.shape_passes;
    let raster = shaper.rasterized_glyphs;
    assert!(v1 > 0 && i1 == v1 / 4 * 6);
    assert!(g1 > 0 && q1 > 0);
    // Rebuild 5 times: identical output, no new shaping/rasterization.
    for _ in 0..5 {
        list.build_into(&tree, &layout, &mut shaper);
    }
    assert_eq!(list.vertex_count(), v1);
    assert_eq!(list.index_count(), i1);
    assert_eq!(list.quad_count, q1);
    assert_eq!(list.glyph_quads, g1);
    assert_eq!(shaper.shape_passes, passes);
    assert_eq!(shaper.rasterized_glyphs, raster);
}

#[test]
fn grid_layout_tracks() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let grid = tree.view(
        root,
        NodeProps::new()
            .size(Dimension::dp(300.0), Dimension::dp(100.0))
            .grid(
                vec![Dimension::dp(100.0), Dimension::dp(100.0), Dimension::dp(100.0)],
                vec![Dimension::dp(50.0), Dimension::dp(50.0)],
            ),
    );
    let mut cells = Vec::new();
    for _ in 0..6 {
        cells.push(tree.view(
            grid,
            NodeProps::new().size(Dimension::dp(100.0), Dimension::dp(50.0)),
        ));
    }
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine.layout(&tree, &mut shaper, [1920.0, 1080.0], 1.0);
    let origin = layout.rect(grid);
    assert!(approx(origin.x, 0.0, 0.5) && approx(origin.y, 0.0, 0.5));
    assert!(approx(origin.w, 300.0, 0.5) && approx(origin.h, 100.0, 0.5));
    for (i, &cell) in cells.iter().enumerate() {
        let col = i % 3;
        let row = i / 3;
        let r = layout.rect(cell);
        assert!(
            approx(r.x, origin.x + col as f32 * 100.0, 0.5),
            "cell {} x {}",
            i,
            r.x
        );
        assert!(
            approx(r.y, origin.y + row as f32 * 50.0, 0.5),
            "cell {} y {}",
            i,
            r.y
        );
        assert!(approx(r.w, 100.0, 0.5) && approx(r.h, 50.0, 0.5));
    }
}

#[test]
fn real_gw_font_smoke() {
    let dir = Path::new(r"D:\Games\GlobalWarRust\gamedata\fonts");
    if !dir.is_dir() {
        println!("skip: {} not found", dir.display());
        return;
    }
    let candidates = ["eng\\arial.ttf", "DroidSans.ttf", "gw_surv_menu_arial.ttf", "Roboto.ttf"];
    let mut book = FontBook::new();
    let mut loaded = Vec::new();
    for rel in candidates {
        let path = dir.join(rel);
        if path.is_file() {
            if let Ok(family) = book.load_file(&path) {
                loaded.push(family);
            }
        }
    }
    assert!(!loaded.is_empty(), "no GW fonts loaded");
    let family = loaded[0].clone();
    let mut shaper = TextShaper::new(book);
    let id = shaper.shape(&ShapeRequest {
        text: "Привет, Сталкер! Global War UI — 1920x1080",
        family: &family,
        px: 24.0,
        weight: 400,
        wrap: false,
        max_width: None,
        ellipsis: false,
        max_lines: 0,
    });
    let (width, height, glyph_len, glyph1) = {
        let shaped = shaper.shaped(id);
        (
            shaped.width,
            shaped.height,
            shaped.glyphs.len(),
            shaped.glyphs[1],
        )
    };
    assert!(width > 100.0, "family {} width {}", family, width);
    assert!(height > 10.0);
    assert!(glyph_len >= 20);
    let info = shaper.glyph_info(glyph1.font_id, glyph1.px_q, glyph1.glyph_id);
    assert!(shaper.page_count() >= 1);
    let page = &shaper.pages()[info.page as usize];
    assert!(info.uv_max[0] <= 1.0 && info.uv_max[1] <= 1.0);
    // Sample the glyph bitmap: at least one opaque texel exists in the rect.
    let x0 = (info.uv_min[0] * page.width as f32).ceil() as u32;
    let y0 = (info.uv_min[1] * page.height as f32).ceil() as u32;
    let x1 = (info.uv_max[0] * page.width as f32).floor() as u32;
    let y1 = (info.uv_max[1] * page.height as f32).floor() as u32;
    let mut opaque = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            if page.texel(x, y)[3] > 0 {
                opaque += 1;
            }
        }
    }
    assert!(opaque > 0, "glyph bitmap is empty in atlas");
    println!(
        "real GW font smoke: family={} glyphs={} width={:.1} pages={}",
        family,
        glyph_len,
        width,
        shaper.page_count()
    );
}