//! Integration tests for UI-3: clips/scissor, scroll, virtual list, widgets,
//! events/actions, runtime updates, animations, draw cache and bench helpers.
//! Uses the built-in `DroidSans.ttf` fixture only.

use gwe_ui::draw::{ClipRange, UiDrawList, MODE_SDF, MODE_SOLID, MODE_TEXT};
use gwe_ui::*;

const FONT_BYTES: &[u8] = include_bytes!("fixtures/DroidSans.ttf");
const VIEWPORT: [f32; 2] = [1920.0, 1080.0];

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

fn move_to(tree: &mut UiTree, layout: &UiLayout, x: f32, y: f32) {
    tree.handle_event(UiEvent::PointerMove { x, y }, layout);
}

fn lay(engine: &mut LayoutEngine, tree: &UiTree, shaper: &mut TextShaper) -> UiLayout {
    engine.layout(tree, shaper, VIEWPORT, 1.0).clone()
}

fn click(tree: &mut UiTree, layout: &UiLayout, x: f32, y: f32) {
    tree.handle_event(UiEvent::PointerMove { x, y }, layout);
    tree.handle_event(
        UiEvent::PointerDown {
            button: PointerButton::Left,
        },
        layout,
    );
    tree.handle_event(
        UiEvent::PointerUp {
            button: PointerButton::Left,
        },
        layout,
    );
}

fn key(tree: &mut UiTree, layout: &UiLayout, key: UiKey) {
    tree.handle_event(UiEvent::Key { key, pressed: true }, layout);
}

/// Clip ranges must be ascending, non-overlapping, triangle aligned and cover
/// valid index ranges.
fn assert_clips_valid(list: &UiDrawList) {
    let mut prev_end = 0u32;
    for c in &list.clips {
        assert!(c.index_range.start < c.index_range.end, "empty clip range");
        assert!(
            c.index_range.start >= prev_end,
            "clip ranges not ascending/non-overlapping: {:?} after {}",
            c.index_range,
            prev_end
        );
        assert_eq!(c.index_range.start % 3, 0, "clip start not triangle aligned");
        assert_eq!(c.index_range.end % 3, 0, "clip end not triangle aligned");
        assert!(c.index_range.end <= list.indices.len() as u32);
        assert!(c.rect.is_finite() && c.rect.w > 0.0 && c.rect.h > 0.0);
        prev_end = c.index_range.end;
    }
}

fn build_clip_tree(clip: bool) -> (UiTree, LayoutEngine, TextShaper, NodeId, NodeId) {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let view = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(10.0, 10.0))
            .size(Dimension::dp(200.0), Dimension::dp(100.0))
            .clip_children(clip)
            .background(Color::rgb(0.1, 0.1, 0.1)),
    );
    // Child partially overflows the view (rect 150..250 x 50..150).
    let child = tree.button(
        view,
        "A",
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(140.0, 40.0))
            .size(Dimension::dp(100.0), Dimension::dp(100.0)),
    );
    let engine = LayoutEngine::new();
    let shaper = test_shaper();
    (tree, engine, shaper, view, child)
}

#[test]
fn clip_ranges_and_clipped_hit_test() {
    let (mut tree, mut engine, mut shaper, view, child) = build_clip_tree(true);
    let layout = lay(&mut engine, &tree, &mut shaper);
    let vr = layout.rect(view);
    let cr = layout.rect(child);
    assert!(approx(vr.x, 10.0, 0.01) && approx(vr.w, 200.0, 0.01));
    assert!(approx(cr.x, 150.0, 0.01) && approx(cr.w, 100.0, 0.01));
    // Child overflows the view to the right/bottom.
    assert!(cr.right() > vr.right());

    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(!list.clips.is_empty(), "clipped child must emit clip ranges");
    assert_clips_valid(&list);
    for c in &list.clips {
        assert_eq!(c.rect, vr, "clip rect must be the clipping view rect");
    }
    // Indices inside the clip range are the child's quads (4 bg + 4 border = 8 quads).
    let clipped_quads: u32 = list
        .clips
        .iter()
        .map(|c| (c.index_range.end - c.index_range.start) / 6)
        .sum();
    assert!(clipped_quads >= 4, "clipped quads {}", clipped_quads);
    // View background is emitted unclipped (index before the first clip range).
    let first_clip_start = list.clips[0].index_range.start;
    assert!(first_clip_start >= 6, "view bg quad emitted unclipped");

    // Hit test inside the intersect of child and clip rect hits the child.
    assert_eq!(tree.hit_test(&layout, [180.0, 70.0]), Some(child));
    // Hit test on the overflowing part (inside child, outside clip) is blocked.
    assert_eq!(tree.hit_test(&layout, [230.0, 70.0]), None);
    // Hit on the view background away from the child hits the view.
    assert_eq!(tree.hit_test(&layout, [20.0, 20.0]), Some(view));
    // Hit on clipped-away area of the view itself hits the view only inside it.
    assert_eq!(tree.hit_test(&layout, [300.0, 300.0]), None);

    // A fully clipped-out sibling produces no geometry at all (culled).
    let child2 = tree.button(
        view,
        "B",
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(500.0, 0.0))
            .size(Dimension::dp(50.0), Dimension::dp(50.0)),
    );
    let layout = lay(&mut engine, &tree, &mut shaper);
    let list2 = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_eq!(tree.hit_test(&layout, layout.rect(child2).center()), None);
    assert_eq!(list2.vertex_count(), list.vertex_count());
    assert_eq!(list2.index_count(), list.index_count());
    assert_clips_valid(&list2);
}

#[test]
fn nested_clips_intersect_rects() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let outer = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::top_left())
            .size(Dimension::dp(200.0), Dimension::dp(200.0))
            .clip_children(true)
            .background(Color::rgb(0.1, 0.1, 0.1)),
    );
    let inner = tree.view(
        outer,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(100.0, 100.0))
            .size(Dimension::dp(200.0), Dimension::dp(200.0))
            .clip_children(true)
            .background(Color::rgb(0.2, 0.2, 0.2)),
    );
    let btn = tree.button(
        inner,
        "x",
        NodeProps::new()
            .anchor(Anchor::top_left())
            .size(Dimension::dp(100.0), Dimension::dp(100.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let br = layout.rect(btn);
    // Button global rect is 100..200 inside both clips.
    assert!(approx(br.x, 100.0, 0.01) && approx(br.y, 100.0, 0.01));
    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_clips_valid(&list);
    let expected = Rect::new(100.0, 100.0, 100.0, 100.0);
    assert!(
        list.clips.iter().any(|c| c.rect == expected),
        "expected intersection clip {:?}, got {:?}",
        expected,
        list.clips.iter().map(|c: &ClipRange| c.rect).collect::<Vec<_>>()
    );
    // Every clip rect is contained in the outer rect.
    let outer_rect = layout.rect(outer);
    for c in &list.clips {
        assert!(
            c.rect.x >= outer_rect.x - 0.01
                && c.rect.y >= outer_rect.y - 0.01
                && c.rect.right() <= outer_rect.right() + 0.01
                && c.rect.bottom() <= outer_rect.bottom() + 0.01
        );
    }
    // Hit inside the intersection hits the button; outside either clip misses.
    assert_eq!(tree.hit_test(&layout, [150.0, 150.0]), Some(btn));
    // Move the inner clip's child outside the outer clip: hidden.
    let inner2 = tree.view(
        outer,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(150.0, 0.0))
            .size(Dimension::dp(50.0), Dimension::dp(50.0))
            .clip_children(true),
    );
    let hidden_btn = tree.button(
        inner2,
        "h",
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(20.0, 20.0))
            .size(Dimension::dp(40.0), Dimension::dp(40.0)),
    );
    let layout = lay(&mut engine, &tree, &mut shaper);
    let hr = layout.rect(hidden_btn);
    // Global rect 170..210: part inside outer rect, but outside inner2 (150..200)?
    // inner2 spans 150..200 => intersection with outer (0..200) is 150..200;
    // the button spans 170..210 so 30px are visible and 10px clipped.
    assert!(hr.right() > 200.0);
    assert_eq!(tree.hit_test(&layout, [190.0, 30.0]), Some(hidden_btn));
    assert_eq!(tree.hit_test(&layout, [205.0, 30.0]), None);
}

#[test]
fn scroll_container_wheel_clip_and_clamped_offset() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let scroll = tree.scroll(
        root,
        ScrollData::new(),
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(20.0, 20.0))
            .size(Dimension::dp(200.0), Dimension::dp(100.0)),
    );
    let mut rows = Vec::new();
    for i in 0..10 {
        let row = tree.view(
            scroll,
            NodeProps::new()
                .height(Dimension::dp(24.0))
                .background(Color::rgb(0.2, 0.2 + 0.03 * i as f32, 0.3)),
        );
        rows.push(row);
    }
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let sr = layout.rect(scroll);
    assert!(approx(sr.x, 20.0, 0.01) && approx(sr.h, 100.0, 0.01));
    // Content: 10 rows * 24dp = 240px starting below the 1dp top border, so
    // content height = 241 and max offset = 141 (viewport 100px).
    assert!(approx(layout.scroll_content(scroll), 241.0, 0.5), "content {}", layout.scroll_content(scroll));
    assert!(approx(layout.scroll_max(scroll), 141.0, 0.5));
    assert!(approx(layout.scroll_offset(scroll), 0.0, 0.01));
    let row0 = layout.rect(rows[0]);
    assert!(approx(row0.y, 21.0, 0.01), "row0 y {}", row0.y);
    let row9 = layout.rect(rows[9]);
    assert!(approx(row9.y, 21.0 + 9.0 * 24.0, 0.01));

    // Draw list: scrollbar present, children clipped to the scroll rect.
    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_clips_valid(&list);
    let clip_rects: Vec<Rect> = list.clips.iter().map(|c| c.rect).collect();
    assert!(
        clip_rects.iter().any(|r| *r == sr),
        "children clip rect must equal scroll rect {:?}, got {:?}",
        sr,
        clip_rects
    );
    // (top quads asserted below)

    // Wheel over the scroll area scrolls it (offset 50, action emitted).
    move_to(&mut tree, &layout, sr.center()[0], sr.center()[1]);
    tree.handle_event(UiEvent::Wheel { delta_y: 50.0 }, &layout);
    let actions = tree.take_actions();
    assert!(actions.iter().any(|a| matches!(a, UiAction::Scrolled(id) if *id == scroll)));
    assert!(approx(tree.scroll_offset(scroll).unwrap(), 50.0, 0.01));

    // Large wheel clamps to the content bottom (141dp).
    let layout = lay(&mut engine, &tree, &mut shaper);
    tree.handle_event(UiEvent::Wheel { delta_y: 1000.0 }, &layout);
    assert!(approx(tree.scroll_offset(scroll).unwrap(), 141.0, 0.01));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(approx(layout.scroll_offset(scroll), 141.0, 0.01));
    // Children shifted up by 141px: row0 is now above the viewport.
    let row0 = layout.rect(rows[0]);
    assert!(approx(row0.y, 21.0 - 141.0, 0.01));
    // Row 0 is clipped out: hit inside scroll viewport does not reach it.
    assert_ne!(tree.hit_test(&layout, [sr.x + 100.0, sr.y + 2.0]), Some(rows[0]));
    // Row 6 (y = 21 + 144 - 141 = 24..48) is hit inside the viewport.
    let row6 = layout.rect(rows[6]);
    assert!(approx(row6.y, 24.0, 0.01));
    assert_eq!(
        tree.hit_test(&layout, [sr.x + 100.0, sr.y + 5.0]),
        Some(rows[6])
    );

    // Draw list after scroll: clipped scrollbar and culled offscreen rows
    // (rows 0..5 are fully above the viewport, so their quads are dropped).
    let list_bottom = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_clips_valid(&list_bottom);
    let row_color_visible = |list: &UiDrawList, row: usize| -> bool {
        let c = [0.2f32, 0.2 + 0.03 * row as f32, 0.3f32, 1.0f32];
        list.vertices.iter().any(|v| {
            v.mode == MODE_SOLID
                && approx(v.color[0], c[0], 1e-4)
                && approx(v.color[1], c[1], 1e-4)
                && approx(v.color[2], c[2], 1e-4)
        })
    };
    assert!(row_color_visible(&list, 0), "row0 drawn at top");
    assert!(!row_color_visible(&list_bottom, 0), "row0 culled at bottom");
    assert!(!row_color_visible(&list_bottom, 3), "row3 culled at bottom");
    assert!(row_color_visible(&list_bottom, 9), "row9 visible at bottom");
    // 5 visible rows + box (5) + scrollbar (2) << 10 rows + box.
    assert!(list_bottom.quad_count < 15, "bottom quads {}", list_bottom.quad_count);
    assert!(list.quad_count < 15, "top quads {}", list.quad_count);
    // set_offset programmatic + clamp in layout.
    assert!(tree.set_offset(scroll, 30.0));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(approx(layout.scroll_offset(scroll), 30.0, 0.01));
}

#[test]
fn virtual_list_1000_rows_draws_only_visible() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let items: Vec<String> = (0..1000).map(|i| format!("Row {}", i)).collect();
    let list_id = tree.virtual_list(
        root,
        VirtualListData::new(items, 24.0),
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(10.0, 10.0))
            .size(Dimension::dp(400.0), Dimension::dp(400.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let lr = layout.rect(list_id);
    assert!(approx(lr.h, 400.0, 0.01));
    let m = tree.node(list_id).virtual_list().unwrap().metrics(lr, 1.0);
    assert_eq!(m.total_rows, 1000);
    assert_eq!(m.first_row, 0);
    // 400 / 24 = 16.67 => 17 rows visible (0..17), far fewer than 1000.
    assert_eq!(m.last_row, 17, "visible rows {}", m.last_row);

    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_clips_valid(&list);
    // Box (bg + 4 border) + alternating row bg (~9) => < 30 quads.
    assert!(list.quad_count < 30, "quads {}", list.quad_count);
    assert!(list.clips.len() >= 1, "list rows must be clipped");
    // 17 rows * ~6 glyphs ("Row N") = ~100 glyph quads, not ~5000.
    assert!(list.glyph_quads > 20, "glyphs {}", list.glyph_quads);
    assert!(list.glyph_quads < 300, "glyphs {}", list.glyph_quads);
    // Every glyph vertex lies around the list viewport (culled rows absent).
    for v in &list.vertices {
        if v.mode == MODE_TEXT {
            assert!(
                v.pos[1] >= lr.y - 2.0 && v.pos[1] <= lr.bottom() + 2.0,
                "glyph outside list rect: {:?} vs {:?}",
                v.pos,
                lr
            );
        }
    }
    assert!(list.vertex_count() < 2000, "verts {}", list.vertex_count());

    // Scroll to the middle via wheel (delta 12000 => row ~500).
    move_to(&mut tree, &layout, lr.center()[0], lr.center()[1]);
    let layout = lay(&mut engine, &tree, &mut shaper);
    tree.handle_event(UiEvent::Wheel { delta_y: 12000.0 }, &layout);
    tree.take_actions();
    // Scrolling a virtual list does not invalidate the layout cache.
    let layout_count = engine.layout_count;
    tree.handle_event(UiEvent::Wheel { delta_y: 1.0 }, &layout);
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(engine.layout_count, layout_count, "vlist scroll must not re-layout");
    tree.take_actions();
    let off_mid = tree.scroll_offset(list_id).unwrap();
    let m_mid = tree.node(list_id).virtual_list().unwrap().metrics(lr, 1.0);
    assert!(m_mid.first_row > 400 && m_mid.last_row > m_mid.first_row);
    assert!(m_mid.last_row - m_mid.first_row <= 19);
    let list_mid = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(list_mid.quad_count < 35, "mid quads {}", list_mid.quad_count);
    assert!(list_mid.glyph_quads < 300, "mid glyphs {}", list_mid.glyph_quads);
    assert!(off_mid > 0.0);

    // Scroll to the end (clamped to max offset).
    tree.handle_event(UiEvent::Wheel { delta_y: 1.0e6 }, &layout);
    let off_end = tree.scroll_offset(list_id).unwrap();
    let m_end = tree.node(list_id).virtual_list().unwrap().metrics(lr, 1.0);
    assert!(m_end.last_row == 1000, "last row {}", m_end.last_row);
    assert!(m_end.first_row >= 980, "first row {}", m_end.first_row);
    let max_dp = m_end.max_offset_px;
    assert!(approx(off_end, max_dp, 0.5), "offset {} vs max {}", off_end, max_dp);
    let list_end = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(list_end.glyph_quads < 300, "end glyphs {}", list_end.glyph_quads);

    // Row selection via pointer click at row 3 (offset reset to 0).
    tree.set_offset(list_id, 0.0);
    tree.take_actions();
    let click_y = lr.y + 3.0 * 24.0 + 10.0;
    click(&mut tree, &layout, lr.x + 50.0, click_y);
    let actions = tree.take_actions();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, UiAction::RowClicked(id, 3) if *id == list_id)),
        "actions {:?}",
        actions
    );
    assert_eq!(tree.list_selected(list_id), Some(3));
    // Keyboard: focus the list, Down moves selection to 4.
    tree.set_focus(Some(list_id));
    key(&mut tree, &layout, UiKey::Down);
    assert_eq!(tree.list_selected(list_id), Some(4));
    let actions = tree.take_actions();
    assert!(actions
        .iter()
        .any(|a| matches!(a, UiAction::RowClicked(id, 4) if *id == list_id)));
    // set_list_len invalidates layout and clamps selection.
    tree.set_focus(Some(list_id));
    tree.set_list_len(list_id, 3);
    assert_eq!(tree.list_selected(list_id), None);
    let layout = lay(&mut engine, &tree, &mut shaper);
    let m3 = tree.node(list_id).virtual_list().unwrap().metrics(lr, 1.0);
    assert_eq!(m3.total_rows, 3);
    let list3 = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(list3.glyph_quads < 40, "3-row glyphs {}", list3.glyph_quads);
}

#[test]
fn slider_checkbox_tabs_events_and_actions() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let panel = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(50.0, 50.0))
            .size(Dimension::dp(400.0), Dimension::dp(300.0))
            .column()
            .gap(10.0)
            .padding(10.0),
    );
    let slider = tree.slider(
        panel,
        SliderData::new(0.0, 100.0, 20.0).step(10.0),
        NodeProps::new().height(Dimension::dp(28.0)),
    );
    let checkbox = tree.checkbox(
        panel,
        CheckboxData::new("Enable", false),
        NodeProps::new().height(Dimension::dp(24.0)),
    );
    let tabs = tree.tabs(
        panel,
        TabsData::new(
            vec!["One".into(), "Two".into(), "Three".into()],
            0,
        ),
        NodeProps::new().width(Dimension::dp(300.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let sr = layout.rect(slider);
    let cr = layout.rect(checkbox);
    let tr = layout.rect(tabs);
    assert!(sr.w > 100.0 && sr.h >= 28.0, "slider rect {:?}", sr);
    assert!(cr.h >= 24.0 && cr.w > 40.0, "checkbox rect {:?}", cr);
    assert!(approx(tr.h, 32.0, 0.01), "tabs height {}", tr.h);
    assert!(layout.is_visible(tabs));

    // --- Slider: press at 50% of the track, drag to 100%, arrows with step 10.
    let mid_x = sr.x + sr.w * 0.5;
    tree.handle_event(UiEvent::PointerMove { x: mid_x, y: sr.center()[1] }, &layout);
    tree.handle_event(UiEvent::PointerDown { button: PointerButton::Left }, &layout);
    let actions = tree.take_actions();
    assert!(
        actions.iter().any(|a| matches!(a, UiAction::ValueChanged(id, _) if *id == slider)),
        "slider down actions {:?}",
        actions
    );
    let v_mid = tree.slider_value(slider).unwrap();
    assert!(v_mid > 40.0 && v_mid < 60.0, "slider value at mid {}", v_mid);
    // Drag to the right edge => clamps to max (100).
    tree.handle_event(UiEvent::PointerMove { x: sr.right() + 50.0, y: sr.center()[1] }, &layout);
    let actions = tree.take_actions();
    assert!(actions
        .iter()
        .any(|a| matches!(a, UiAction::ValueChanged(id, v) if *id == slider && approx(*v, 100.0, 0.01))));
    assert!(approx(tree.slider_value(slider).unwrap(), 100.0, 0.01));
    tree.handle_event(UiEvent::PointerUp { button: PointerButton::Left }, &layout);
    assert!(!tree.node(slider).slider().unwrap().dragging);
    assert_eq!(tree.focused(), Some(slider));
    // Arrow Left decreases by step (10), emits ValueChanged.
    tree.take_actions();
    key(&mut tree, &layout, UiKey::Left);
    assert!(approx(tree.slider_value(slider).unwrap(), 90.0, 0.01));
    let actions = tree.take_actions();
    assert!(actions
        .iter()
        .any(|a| matches!(a, UiAction::ValueChanged(id, v) if *id == slider && approx(*v, 90.0, 0.01))));
    // set_value updates and clamps/quantises.
    assert!(tree.set_value(slider, 33.0));
    assert!(approx(tree.slider_value(slider).unwrap(), 30.0, 0.01));
    assert!(!tree.set_value(slider, 30.0), "unchanged value must not invalidate");

    // --- Checkbox: click toggles and emits Checked; label "Enable".
    click(&mut tree, &layout, cr.x + 20.0, cr.center()[1]);
    let actions = tree.take_actions();
    assert!(
        actions.iter().any(|a| matches!(a, UiAction::Checked(id, true) if *id == checkbox)),
        "checkbox actions {:?}",
        actions
    );
    assert_eq!(tree.is_checked(checkbox), Some(true));
    assert_eq!(tree.focused(), Some(checkbox));
    // Space toggles the focused checkbox back.
    key(&mut tree, &layout, UiKey::Space);
    assert_eq!(tree.is_checked(checkbox), Some(false));
    let actions = tree.take_actions();
    assert!(actions.iter().any(|a| matches!(a, UiAction::Checked(id, false) if *id == checkbox)));
    // set_checked runtime setter.
    assert!(tree.set_checked(checkbox, true));
    assert_eq!(tree.is_checked(checkbox), Some(true));

    // --- Tabs: click the 3rd tab (index 2), then arrows.
    let tab_w = tr.w / 3.0;
    let tx = tr.x + tab_w * 2.5;
    tree.handle_event(UiEvent::PointerMove { x: tx, y: tr.center()[1] }, &layout);
    tree.handle_event(UiEvent::PointerDown { button: PointerButton::Left }, &layout);
    tree.handle_event(UiEvent::PointerUp { button: PointerButton::Left }, &layout);
    let actions = tree.take_actions();
    assert!(
        actions.iter().any(|a| matches!(a, UiAction::TabChanged(id, 2) if *id == tabs)),
        "tabs actions {:?}",
        actions
    );
    assert_eq!(tree.tabs_active(tabs), Some(2));
    assert_eq!(tree.focused(), Some(tabs));
    key(&mut tree, &layout, UiKey::Left);
    assert_eq!(tree.tabs_active(tabs), Some(1));
    let actions = tree.take_actions();
    assert!(actions.iter().any(|a| matches!(a, UiAction::TabChanged(id, 1) if *id == tabs)));
    // Clicking the active tab emits nothing.
    let tx1 = tr.x + tab_w * 1.5;
    tree.handle_event(UiEvent::PointerMove { x: tx1, y: tr.center()[1] }, &layout);
    tree.handle_event(UiEvent::PointerDown { button: PointerButton::Left }, &layout);
    assert!(!tree
        .take_actions()
        .iter()
        .any(|a| matches!(a, UiAction::TabChanged(_, _))));
    tree.handle_event(UiEvent::PointerUp { button: PointerButton::Left }, &layout);

    // Draw list builds without warnings and includes widget glyphs.
    tree.take_actions();
    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(list.glyph_quads > 10);
    assert!(list.quad_count > 5);
    assert!(list.warnings.is_empty(), "warnings {:?}", list.warnings);
}

#[test]
fn modal_captures_input_and_is_drawn_on_top() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let under_btn = tree.button(
        root,
        "Under",
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(100.0, 100.0))
            .size(Dimension::dp(120.0), Dimension::dp(40.0)),
    );
    let modal = tree.modal(
        root,
        ModalData::new(false).close_on_backdrop(true),
        NodeProps::new()
            .anchor(Anchor::top_left())
            .size(Dimension::pct(100.0), Dimension::pct(100.0)),
    );
    let modal_btn = tree.button(
        modal,
        "OK",
        NodeProps::new()
            .anchor(Anchor::center())
            .size(Dimension::dp(120.0), Dimension::dp(40.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let ur = layout.rect(under_btn);
    assert!(layout.is_visible(under_btn));
    assert!(!layout.is_visible(modal), "closed modal hidden");
    assert!(!layout.is_visible(modal_btn));
    // Without modal: click hits the underlying button.
    assert_eq!(tree.hit_test(&layout, ur.center()), Some(under_btn));

    // Open the modal: layout invalidated, only modal subtree receives input.
    assert!(tree.set_modal_open(modal, true));
    assert_eq!(tree.modal_open(modal), Some(true));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(layout.is_visible(modal) && layout.is_visible(modal_btn));
    let mr = layout.rect(modal);
    let mbr = layout.rect(modal_btn);
    assert!(approx(mr.w, VIEWPORT[0], 0.5) && approx(mr.h, VIEWPORT[1], 0.5));
    assert!(approx(mbr.center()[0], VIEWPORT[0] * 0.5, 0.5));
    // A point over the lower-layer button hits the modal backdrop instead.
    assert_eq!(tree.hit_test(&layout, ur.center()), Some(modal));
    // Clicking the lower-layer button does nothing (no Click on under_btn).
    click(&mut tree, &layout, ur.center()[0], ur.center()[1]);
    let actions = tree.take_actions();
    assert!(
        !actions.iter().any(|a| matches!(a, UiAction::Click(id) if *id == under_btn)),
        "lower layer must not receive clicks: {:?}",
        actions
    );
    // close_on_backdrop emits Dismiss(modal).
    assert!(
        actions.iter().any(|a| matches!(a, UiAction::Dismiss(id) if *id == modal)),
        "backdrop click should dismiss: {:?}",
        actions
    );
    // Clicking the modal's button hits and clicks it.
    assert_eq!(tree.hit_test(&layout, mbr.center()), Some(modal_btn));
    click(&mut tree, &layout, mbr.center()[0], mbr.center()[1]);
    let actions = tree.take_actions();
    assert!(actions.iter().any(|a| matches!(a, UiAction::Click(id) if *id == modal_btn)));
    // Focus traversal is restricted to the modal subtree.
    let order = tree.focus_order(&layout);
    assert_eq!(order, vec![modal_btn]);
    // Escape emits Dismiss(modal).
    key(&mut tree, &layout, UiKey::Escape);
    let actions = tree.take_actions();
    assert!(actions.iter().any(|a| matches!(a, UiAction::Dismiss(id) if *id == modal)));

    // Draw order: modal backdrop appears after the lower-layer button quads.
    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    let under_pos = list
        .vertices
        .iter()
        .position(|v| (v.mode == MODE_SOLID || v.mode == MODE_SDF) && v.pos[0] <= ur.x + 0.5 && v.pos[0] >= ur.x - 0.5 && v.pos[1] <= ur.y + 0.5)
        .expect("underlying button bg vertex");
    let backdrop = tree.node(modal).modal().unwrap().backdrop;
    let backdrop_pos = list
        .vertices
        .iter()
        .position(|v| {
            v.mode == MODE_SOLID
                && approx(v.color[0], backdrop.r, 1e-4)
                && approx(v.color[3], backdrop.a, 1e-4)
                && approx(v.pos[0], 0.0, 0.01)
                && approx(v.pos[1], 0.0, 0.01)
        })
        .expect("modal backdrop vertex");
    assert!(
        backdrop_pos > under_pos,
        "modal backdrop ({}) must come after lower layer ({})",
        backdrop_pos,
        under_pos
    );
    assert_clips_valid(&list);

    // Closing hides it again and restores input to the lower layer.
    tree.set_modal_open(modal, false);
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(!layout.is_visible(modal));
    assert_eq!(tree.hit_test(&layout, ur.center()), Some(under_btn));
}

#[test]
fn tooltip_hover_delay_and_overlay_draw() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let btn = tree.button(
        root,
        "Info",
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(100.0, 100.0))
            .size(Dimension::dp(140.0), Dimension::dp(40.0)),
    );
    let tip = tree.tooltip(
        btn,
        TooltipData::new("Hint text").delay(0.25),
        NodeProps::new()
            .anchor(Anchor::bottom_left().with_offset(0.0, 4.0))
            .width(Dimension::dp(120.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let br = layout.rect(btn);
    assert!(!layout.is_visible(tip));
    assert_eq!(tree.tooltip_visible(tip), Some(false));

    // Hover the button, advance time below/above the delay.
    move_to(&mut tree, &layout, br.center()[0], br.center()[1]);
    assert_eq!(tree.node(btn).state, State::Hover);
    assert_eq!(tree.hit_test(&layout, br.center()), Some(btn));
    tree.advance(0.10);
    assert_eq!(tree.tooltip_visible(tip), Some(false));
    assert!(tree.advance(0.20));
    assert_eq!(tree.tooltip_visible(tip), Some(true));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(layout.is_visible(tip));
    let tr = layout.rect(tip);
    assert!(tr.w > 0.0 && tr.h > 10.0, "tooltip rect {:?}", tr);
    // Tooltip does not intercept pointer events (hit still returns the button).
    assert_eq!(tree.hit_test(&layout, tr.center()), Some(btn));
    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(list.glyph_quads > 0);
    assert!(list.quad_count > 0);

    // Moving off hides the tooltip on the next advance.
    move_to(&mut tree, &layout, 5.0, 5.0);
    tree.advance(0.05);
    assert_eq!(tree.tooltip_visible(tip), Some(false));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(!layout.is_visible(tip));

    // Flag-controlled tooltip (delay 0).
    let tip2 = tree.tooltip(
        btn,
        TooltipData::new("Flag tip"),
        NodeProps::new().anchor(Anchor::top_left()).width(Dimension::dp(100.0)),
    );
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(!layout.is_visible(tip2));
    assert!(tree.set_tooltip_visible(tip2, true));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(layout.is_visible(tip2));
}

#[test]
fn runtime_updates_invalidate_cache_and_draw_cached_hits() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let panel = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(10.0, 10.0))
            .size(Dimension::dp(400.0), Dimension::dp(300.0))
            .column()
            .align_items(AlignItems::Start)
            .gap(4.0),
    );
    let label = tree.text(panel, "Short", NodeProps::new().font_size(16.0));
    let slider = tree.slider(
        panel,
        SliderData::new(0.0, 10.0, 5.0),
        NodeProps::new().height(Dimension::dp(24.0)),
    );
    let checkbox = tree.checkbox(
        panel,
        CheckboxData::new("Flag", false),
        NodeProps::new().height(Dimension::dp(24.0)),
    );
    let list = tree.virtual_list(
        panel,
        VirtualListData::new(vec!["a".into(), "b".into()], 20.0),
        NodeProps::new().size(Dimension::dp(200.0), Dimension::dp(100.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let mut draw = UiDrawList::new();

    let _layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(engine.layout_count, 1);
    let _ = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(engine.layout_count, 1, "unchanged tree is a cache hit");
    assert_eq!(engine.cache_hits, 1);

    // Draw cache: first build, then hit.
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(draw.build_cached(&tree, &layout, &mut shaper));
    assert_eq!(draw.build_count, 1);
    assert!(!draw.build_cached(&tree, &layout, &mut shaper));
    assert!(!draw.build_cached(&tree, &layout, &mut shaper));
    assert_eq!(draw.build_count, 1);
    assert_eq!(draw.build_cache_hits, 2);

    // set_text invalidates layout and changes measured width.
    let w_before = layout.rect(label).w;
    tree.clear_dirty();
    assert!(tree.set_text(label, "A much longer label text"));
    assert_eq!(tree.dirty_nodes(), vec![label]);
    assert!(tree.is_dirty(label));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(engine.layout_count, 2, "set_text must invalidate layout");
    let w_after = layout.rect(label).w;
    assert!(w_after > w_before, "width {} -> {}", w_before, w_after);
    assert!(draw.build_cached(&tree, &layout, &mut shaper));
    assert_eq!(draw.build_count, 2);
    // Setting the same text again is a no-op.
    assert!(!tree.set_text(label, "A much longer label text"));
    let _ = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(engine.layout_count, 2);

    // set_value / set_checked invalidate and are reflected in getters.
    assert!(tree.set_value(slider, 7.0));
    assert!(approx(tree.slider_value(slider).unwrap(), 7.0, 1e-4));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(engine.layout_count, 3);
    assert!(draw.build_cached(&tree, &layout, &mut shaper));
    assert!(tree.set_checked(checkbox, true));
    let _layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(engine.layout_count, 4);
    assert_eq!(tree.is_checked(checkbox), Some(true));

    // set_enabled changes state to Disabled and blocks hits.
    assert!(tree.set_enabled(checkbox, false));
    assert_eq!(tree.node(checkbox).state, State::Disabled);
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(engine.layout_count, 5);
    let cr = layout.rect(checkbox);
    assert_ne!(tree.hit_test(&layout, cr.center()), Some(checkbox));
    assert!(tree.set_enabled(checkbox, true));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(tree.hit_test(&layout, cr.center()), Some(checkbox));
    assert_eq!(engine.layout_count, 6);

    // List model update invalidates layout once.
    assert!(tree.set_list_len(list, 100));
    let _layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(engine.layout_count, 7);
    assert_eq!(tree.node(list).virtual_list().unwrap().items.len(), 100);
    assert!(!tree.set_list_len(list, 100));
    let _ = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(engine.layout_count, 7);
    let items: Vec<String> = (0..50).map(|i| format!("item {}", i)).collect();
    assert!(tree.set_list_items(list, items));
    assert_eq!(tree.node(list).virtual_list().unwrap().items.len(), 50);

    // advance() changes animation phase without invalidating layout, but the
    // draw cache must see it.
    tree.set_state(checkbox, State::Hover);
    let layout = lay(&mut engine, &tree, &mut shaper);
    let lc = engine.layout_count;
    assert!(tree.advance(0.06));
    assert!(approx(tree.node(checkbox).anim_t, 0.5, 0.05), "anim {}", tree.node(checkbox).anim_t);
    let _ = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(engine.layout_count, lc, "advance must not invalidate layout");
    assert!(draw.build_cached(&tree, &layout, &mut shaper), "advance invalidates draw");
    assert!(!tree.advance(1.0) || approx(tree.node(checkbox).anim_t, 1.0, 1e-4));
    assert!(approx(tree.node(checkbox).anim_t, 1.0, 1e-4));
    assert!(!tree.advance(0.1), "already at target");
    // Animating highlight adds a solid highlight quad with alpha ~0.10.
    let list_draw = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(list_draw.vertices.iter().any(|v| {
        v.mode == MODE_SOLID && approx(v.color[0], 1.0, 1e-4) && approx(v.color[3], 0.10, 0.01)
    }));
}

#[test]
fn hover_pressed_focus_disabled_colors_and_keyboard_focus() {
    let mut tree = UiTree::new(test_theme());
    let tokens = tree.theme().tokens.clone();
    let root = tree.root();
    let b1 = tree.button(
        root,
        "Primary",
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(20.0, 20.0))
            .size(Dimension::dp(140.0), Dimension::dp(40.0)),
    );
    let b2 = tree.button(
        root,
        "Secondary",
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(20.0, 80.0))
            .size(Dimension::dp(140.0), Dimension::dp(40.0)),
    );
    let cb = tree.checkbox(
        root,
        CheckboxData::new("Opt", false),
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(20.0, 140.0))
            .size(Dimension::dp(160.0), Dimension::dp(24.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let r1 = layout.rect(b1);
    let r2 = layout.rect(b2);

    let first_solid_color = |tree: &UiTree, layout: &UiLayout, shaper: &mut TextShaper| -> [f32; 4] {
        let list = UiDrawList::build(tree, layout, shaper);
        list.vertices
            .iter()
            .find(|v| v.mode == MODE_SOLID || v.mode == MODE_SDF)
            .map(|v| v.color)
            .expect("solid quad")
    };
    // b1 is the first node with a solid quad (panel has no background).
    let normal = first_solid_color(&tree, &layout, &mut shaper);
    assert!(approx(normal[0], tokens.surface_alt.r, 1e-4));

    // Hover via pointer move.
    move_to(&mut tree, &layout, r1.center()[0], r1.center()[1]);
    assert_eq!(tree.hovered(), Some(b1));
    assert_eq!(tree.node(b1).state, State::Hover);
    let layout = lay(&mut engine, &tree, &mut shaper);
    let hover_color = first_solid_color(&tree, &layout, &mut shaper);
    assert!(approx(hover_color[0], tokens.primary_hover.r, 1e-4));

    // Pressed.
    tree.handle_event(UiEvent::PointerDown { button: PointerButton::Left }, &layout);
    assert_eq!(tree.pressed(), Some(b1));
    assert_eq!(tree.node(b1).state, State::Pressed);
    assert_eq!(tree.focused(), Some(b1));
    assert!(tree
        .take_actions()
        .iter()
        .any(|a| matches!(a, UiAction::FocusChanged(Some(id)) if *id == b1)));
    let layout = lay(&mut engine, &tree, &mut shaper);
    let pressed_color = first_solid_color(&tree, &layout, &mut shaper);
    assert!(approx(pressed_color[0], tokens.primary_pressed.r, 1e-4));

    // Release inside => Click action, returns to Hover (pointer still over b1).
    tree.handle_event(UiEvent::PointerUp { button: PointerButton::Left }, &layout);
    let actions = tree.take_actions();
    assert!(actions.iter().any(|a| matches!(a, UiAction::Click(id) if *id == b1)));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(tree.node(b1).state, State::Hover);

    // Move away => Focus state (focused but not hovered), click elsewhere.
    move_to(&mut tree, &layout, r2.center()[0], r2.center()[1]);
    assert_eq!(tree.node(b1).state, State::Focus);
    assert_eq!(tree.node(b2).state, State::Hover);
    // Pointer down on b2 moves focus, release clicks b2.
    tree.handle_event(UiEvent::PointerDown { button: PointerButton::Left }, &layout);
    let layout = lay(&mut engine, &tree, &mut shaper);
    tree.handle_event(UiEvent::PointerUp { button: PointerButton::Left }, &layout);
    let actions = tree.take_actions();
    assert!(actions.iter().any(|a| matches!(a, UiAction::Click(id) if *id == b2)));
    assert_eq!(tree.focused(), Some(b2));
    move_to(&mut tree, &layout, 5.0, 5.0);
    let _layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(tree.node(b2).state, State::Focus);

    // Disabled: state color + not hit-testable.
    tree.set_enabled(b1, false);
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(tree.node(b1).state, State::Disabled);
    assert_ne!(tree.hit_test(&layout, r1.center()), Some(b1));
    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(list.vertices.iter().any(|v| {
        (v.mode == MODE_SOLID || v.mode == MODE_SDF) && approx(v.color[0], tokens.disabled_bg.r, 1e-4)
    }));
    tree.set_enabled(b1, true);
    let layout = lay(&mut engine, &tree, &mut shaper);

    // Keyboard focus: Tab order b1 -> b2 -> cb (wraps), BackTab reverses.
    tree.set_focus(None);
    let order = tree.focus_order(&layout);
    assert_eq!(order, vec![b1, b2, cb]);
    key(&mut tree, &layout, UiKey::Tab);
    assert_eq!(tree.focused(), Some(b1));
    key(&mut tree, &layout, UiKey::Tab);
    assert_eq!(tree.focused(), Some(b2));
    key(&mut tree, &layout, UiKey::Tab);
    assert_eq!(tree.focused(), Some(cb));
    key(&mut tree, &layout, UiKey::Tab);
    assert_eq!(tree.focused(), Some(b1));
    key(&mut tree, &layout, UiKey::BackTab);
    assert_eq!(tree.focused(), Some(cb));
    // Enter on focused button emits Click; Space on focused checkbox toggles.
    tree.set_focus(Some(b2));
    tree.take_actions();
    key(&mut tree, &layout, UiKey::Enter);
    assert!(tree
        .take_actions()
        .iter()
        .any(|a| matches!(a, UiAction::Click(id) if *id == b2)));
    tree.set_focus(Some(cb));
    key(&mut tree, &layout, UiKey::Space);
    assert_eq!(tree.is_checked(cb), Some(true));
    tree.take_actions();
    // FocusLost clears focus/hover and emits FocusChanged(None).
    tree.handle_event(UiEvent::PointerMove { x: r1.center()[0], y: r1.center()[1] }, &layout);
    tree.handle_event(UiEvent::FocusLost, &layout);
    assert_eq!(tree.focused(), None);
    assert_eq!(tree.hovered(), None);
    assert_eq!(tree.node(cb).state, State::Normal);
    let actions = tree.take_actions();
    assert!(actions.iter().any(|a| matches!(a, UiAction::FocusChanged(None))));
}

#[test]
fn modal_focus_is_scoped_restored_and_revoked_before_dispatch() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let props = || NodeProps::new().size(Dimension::dp(120.), Dimension::dp(40.));
    let bg = tree.button(root, "background", props());
    let a = tree.modal(root, ModalData::new(false), props());
    let row = tree.view(a, props());
    let edit = tree.edit_box(row, EditBoxData::new("x"), props());
    let b = tree.modal(root, ModalData::new(false), props());
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let [x, y] = layout.rect(bg).center();
    move_to(&mut tree, &layout, x, y);
    let left = PointerButton::Left;
    tree.handle_event(UiEvent::PointerDown { button: left }, &layout);
    assert_eq!(tree.pressed(), Some(bg));
    tree.take_actions();
    tree.set_modal_open(a, true);
    assert!(!tree.set_focus(Some(bg)));
    key(&mut tree, &layout, UiKey::Enter);
    let layout = lay(&mut engine, &tree, &mut shaper);
    key(&mut tree, &layout, UiKey::Enter);
    assert!(!tree.take_actions().iter().any(|a| matches!(a, UiAction::Click(_))));
    assert_eq!(tree.pressed(), None);
    key(&mut tree, &layout, UiKey::BackTab);
    assert_eq!(tree.focused(), Some(edit));
    tree.set_modal_open(b, true);
    let layout = lay(&mut engine, &tree, &mut shaper);
    key(&mut tree, &layout, UiKey::Tab);
    assert_eq!(tree.focused(), None);
    assert!(tree.handle_event(UiEvent::Text(TextInput::Insert('z')), &layout).consumed);
    assert_eq!(tree.edit_text(edit), Some("x"));
    tree.set_modal_open(b, false);
    assert_eq!(tree.focused(), Some(edit));
    tree.set_visible(row, false);
    assert_eq!(tree.focused(), None);
    assert!(!tree.set_focus(Some(edit)));
    tree.set_modal_open(a, false);
    assert_eq!(tree.focused(), Some(bg));
    let layout = lay(&mut engine, &tree, &mut shaper);
    tree.handle_event(UiEvent::PointerUp { button: left }, &layout);
    assert!(!tree.take_actions().iter().any(|a| matches!(a, UiAction::Click(_))));
    tree.set_modal_open(a, true);
    tree.handle_event(UiEvent::FocusLost, &layout);
    tree.set_modal_open(a, false);
    assert_eq!(tree.focused(), None);
}

#[test]
fn bulk_edit_is_bounded_and_publishes_one_change() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let mut box_data = EditBoxData::new("АБВ").max_chars(2);
    assert_eq!((&*box_data.text, box_data.cursor), ("АБ", 4));
    box_data.cursor = 2;
    let edit = tree.edit_box(root, box_data.max_chars(16_384).allowed("Ж"), NodeProps::new());
    let text = "XЖ".repeat(32_768);
    let start = std::time::Instant::now();
    assert!(tree.edit_insert(edit, &text));
    eprintln!("bulk edit 16384 chars {:.3}ms", start.elapsed().as_secs_f64() * 1000.);
    let full = tree.edit_text(edit).unwrap();
    assert!(full.starts_with("АЖ") && full.ends_with("ЖБ"));
    assert_eq!(full.chars().count(), 16_384);
    assert_eq!(tree.edit_cursor(edit), Some(full.len() - 2));
    assert!(!tree.edit_insert(edit, "Ж"));
    assert_eq!(tree.take_widget_events().len(), 1);
}
