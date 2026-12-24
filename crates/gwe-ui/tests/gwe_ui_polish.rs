//! Wave 12 UI polish tests: rich-text runs, scrollbar drag + horizontal
//! scroll, modal stack, multi-line / clamped tooltip, SDF draw flags and the
//! incremental atlas revisions.
//!
//! Uses the built-in `DroidSans.ttf` fixture only.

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

fn lay(engine: &mut LayoutEngine, tree: &UiTree, shaper: &mut TextShaper) -> UiLayout {
    engine.layout(tree, shaper, VIEWPORT, 1.0).clone()
}

fn key(tree: &mut UiTree, layout: &UiLayout, key: UiKey) {
    tree.handle_event(UiEvent::Key { key, pressed: true }, layout);
}

fn move_to(tree: &mut UiTree, layout: &UiLayout, x: f32, y: f32) {
    tree.handle_event(UiEvent::PointerMove { x, y }, layout);
}

fn down(tree: &mut UiTree, layout: &UiLayout) {
    tree.handle_event(
        UiEvent::PointerDown {
            button: PointerButton::Left,
        },
        layout,
    );
}

fn up(tree: &mut UiTree, layout: &UiLayout) {
    tree.handle_event(
        UiEvent::PointerUp {
            button: PointerButton::Left,
        },
        layout,
    );
}

#[test]
fn rich_text_runs_colors_wrap_ellipsis_and_cache() {
    let mut shaper = test_shaper();
    let red = Color::rgb(1.0, 0.0, 0.0);
    let gold = Color::rgb(1.0, 0.8, 0.2);
    let runs = vec![
        TextRun::new("Red ").color(red),
        TextRun::new("Gold")
            .color(gold)
            .size_scale(1.5)
            .weight(700),
        TextRun::new(" plain"),
    ];
    let text = TextRun::concat_text(&runs);
    assert_eq!(text, "Red Gold plain");
    let req = ShapeRequest {
        text: &text,
        family: "DroidSans",
        px: 20.0,
        weight: 400,
        wrap: false,
        max_width: None,
        ellipsis: false,
        max_lines: 0,
    };
    let id = shaper.shape_runs(&req, &runs);
    let shaped = shaper.shaped(id).clone();
    assert!(!shaped.glyphs.is_empty());
    assert!(
        shaped.glyphs.iter().any(|g| g.color == Some(red)),
        "red run glyphs"
    );
    assert!(
        shaped.glyphs.iter().any(|g| g.color == Some(gold)),
        "gold run glyphs"
    );
    assert!(
        shaped.glyphs.iter().any(|g| g.color.is_none()),
        "base-colour run glyphs"
    );
    assert!(
        shaped.glyphs.iter().any(|g| g.px_q > 20 * 16),
        "size_scale spans use a larger font size"
    );
    assert!(
        shaped.glyphs.iter().any(|g| g.px_q == 20 * 16),
        "base size spans keep 20px"
    );

    // Shape cache keyed on runs: same request = cache hit, no new shaping.
    let passes = shaper.shape_passes;
    let count = shaper.shaped_count();
    let id2 = shaper.shape_runs(&req, &runs);
    assert_eq!(id, id2);
    assert_eq!(shaper.shape_passes, passes);
    assert_eq!(shaper.shaped_count(), count);
    assert!(shaper.shape_cache_hits >= 1);

    // Changing a run colour produces a distinct cached shape.
    let mut recolored = runs.clone();
    recolored[0] = recolored[0].clone().color(Color::rgb(0.0, 1.0, 0.0));
    let text2 = TextRun::concat_text(&recolored);
    let req2 = ShapeRequest {
        text: &text2,
        ..req
    };
    let id3 = shaper.shape_runs(&req2, &recolored);
    assert_ne!(id3, id);
    assert!(shaper
        .shaped(id3)
        .glyphs
        .iter()
        .any(|g| g.color == Some(Color::rgb(0.0, 1.0, 0.0))));

    // Wrap across lines with runs keeps per-run sizes/colours.
    let req_wrap = ShapeRequest {
        wrap: true,
        max_width: Some(45.0),
        ..req
    };
    let idw = shaper.shape_runs(&req_wrap, &runs);
    let wrapped = shaper.shaped(idw);
    assert!(
        wrapped.lines.len() >= 2,
        "wrapped run lines {}",
        wrapped.lines.len()
    );
    assert!(wrapped.height > shaped.height * 1.2);
    assert!(wrapped.glyphs.iter().any(|g| g.color == Some(gold)));

    // Ellipsis over runs truncates with `…` and fits `max_width`.
    let req_ell = ShapeRequest {
        ellipsis: true,
        max_width: Some(45.0),
        ..req
    };
    let ide = shaper.shape_runs(&req_ell, &runs);
    let ell = shaper.shaped(ide);
    assert!(ell.truncated, "ellipsis must truncate");
    assert!(
        ell.width <= 45.0 + 1.0,
        "ellipsis width {} vs 45",
        ell.width
    );

    // Tree integration: draw list carries glyphs with the run colours.
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let label = tree.text(
        root,
        "",
        NodeProps::new()
            .font_size(20.0)
            .text_color(Color::WHITE)
            .anchor(Anchor::top_left().with_offset(10.0, 10.0)),
    );
    assert!(tree.set_runs(label, runs.clone()));
    assert_eq!(tree.node(label).text(), Some("Red Gold plain"));
    assert_eq!(tree.runs(label).len(), 3);
    let mut engine = LayoutEngine::new();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let label_rect = layout.rect(label);
    assert!(label_rect.w > 40.0 && label_rect.h > 20.0, "runs measured {:?}", label_rect);
    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    let has_glyph_color = |c: Color| {
        list.vertices.iter().any(|v| {
            v.mode == MODE_TEXT
                && approx(v.color[0], c.r, 1e-3)
                && approx(v.color[1], c.g, 1e-3)
                && approx(v.color[2], c.b, 1e-3)
        })
    };
    assert!(has_glyph_color(red), "red glyph vertices in draw list");
    assert!(has_glyph_color(gold), "gold glyph vertices in draw list");
    // Base-colour span draws with the node text colour (white).
    assert!(has_glyph_color(Color::WHITE));

    // Idempotent set_runs; set_text clears runs and restores plain text.
    assert!(!tree.set_runs(label, runs.clone()));
    assert!(tree.set_text(label, "plain now"));
    assert!(tree.runs(label).is_empty());
    assert_eq!(tree.node(label).text(), Some("plain now"));
    let layout = lay(&mut engine, &tree, &mut shaper);
    let list_plain = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(list_plain.vertices.iter().any(|v| v.mode == MODE_TEXT));
    assert!(
        !list_plain
            .vertices
            .iter()
            .any(|v| v.mode == MODE_TEXT && approx(v.color[1], 0.8, 1e-3)),
        "cleared runs must not keep run colours"
    );
}

#[test]
fn vertical_scrollbar_drag_and_horizontal_scroll() {
    // ---- vertical scrollbar drag -----------------------------------------
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let scroll = tree.scroll(
        root,
        ScrollData::new(),
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(20.0, 20.0))
            .size(Dimension::dp(200.0), Dimension::dp(100.0)),
    );
    for i in 0..10 {
        tree.view(
            scroll,
            NodeProps::new()
                .height(Dimension::dp(24.0))
                .background(Color::rgb(0.2, 0.2 + 0.03 * i as f32, 0.3)),
        );
    }
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let sr = layout.rect(scroll);
    assert!(approx(layout.scroll_content(scroll), 241.0, 0.5));
    assert!(approx(layout.scroll_max(scroll), 141.0, 0.5));

    // Scrollbar track: right edge, 4dp wide, 2dp inset.
    let track_x = sr.right() - 6.0 + 2.0;
    let track_y = sr.y + 2.0;
    let track_h = sr.h - 4.0;
    let thumb_h = (track_h * (sr.h / 241.0)).max(12.0).min(track_h);
    let grab_y = track_y + thumb_h * 0.5;

    // Pressing inside the scroll content does not start a drag.
    move_to(&mut tree, &layout, sr.x + 50.0, sr.y + 10.0);
    down(&mut tree, &layout);
    assert!(!tree.node(scroll).scroll().unwrap().dragging);
    up(&mut tree, &layout);
    tree.take_actions();

    // Press on the scrollbar thumb → captured drag.
    move_to(&mut tree, &layout, track_x, grab_y);
    down(&mut tree, &layout);
    assert!(tree.node(scroll).scroll().unwrap().dragging);
    assert_eq!(tree.pressed(), Some(scroll));
    // Drag to the middle of the track: offset ≈ half of the range.
    let mid_y = track_y + track_h * 0.5;
    move_to(&mut tree, &layout, track_x, mid_y);
    let offset_mid = tree.scroll_offset(scroll).unwrap();
    assert!(
        offset_mid > 40.0 && offset_mid < 100.0,
        "drag offset mid {}",
        offset_mid
    );
    assert!(tree
        .take_actions()
        .iter()
        .any(|a| matches!(a, UiAction::Scrolled(id) if *id == scroll)));
    // Drag past the bottom clamps to the content end.
    move_to(&mut tree, &layout, track_x, sr.bottom() + 50.0);
    let offset_end = tree.scroll_offset(scroll).unwrap();
    assert!(approx(offset_end, 141.0, 0.5), "drag end {}", offset_end);
    // Release ends the drag; further moves do not scroll.
    up(&mut tree, &layout);
    assert!(!tree.node(scroll).scroll().unwrap().dragging);
    assert_eq!(tree.pressed(), None);
    move_to(&mut tree, &layout, track_x, track_y);
    assert!(approx(tree.scroll_offset(scroll).unwrap(), 141.0, 0.5));
    // Layout applies the dragged offset to children.
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(approx(layout.scroll_offset(scroll), 141.0, 0.5));

    // A new press elsewhere ends a drag in progress (no pointer-up needed).
    tree.set_offset(scroll, 0.0);
    let layout = lay(&mut engine, &tree, &mut shaper);
    move_to(&mut tree, &layout, track_x, grab_y);
    down(&mut tree, &layout);
    assert!(tree.node(scroll).scroll().unwrap().dragging);
    move_to(&mut tree, &layout, track_x, mid_y);
    // Press on the scroll content (away from the scrollbar) ends the drag.
    move_to(&mut tree, &layout, sr.x + 50.0, sr.y + 10.0);
    down(&mut tree, &layout);
    assert!(
        !tree.node(scroll).scroll().unwrap().dragging,
        "press elsewhere must end the scrollbar drag"
    );
    up(&mut tree, &layout);
    tree.take_actions();

    // ---- horizontal scroll -----------------------------------------------
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let hscroll = tree.scroll(
        root,
        ScrollData::new().horizontal(true),
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(20.0, 20.0))
            .size(Dimension::dp(200.0), Dimension::dp(60.0))
            .row(),
    );
    let mut cells = Vec::new();
    for i in 0..5 {
        let cell = tree.view(
            hscroll,
            NodeProps::new()
                .width(Dimension::dp(100.0))
                .height(Dimension::dp(40.0))
                .background(Color::rgb(0.1 + 0.15 * i as f32, 0.3, 0.4)),
        );
        cells.push(cell);
    }
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let hr = layout.rect(hscroll);
    // Border 1dp + 5 * 100 = 501 content width, viewport 200.
    assert!(
        approx(layout.scroll_content_x(hscroll), 501.0, 1.0),
        "horizontal content {}",
        layout.scroll_content_x(hscroll)
    );
    assert!(
        approx(layout.scroll_max_x(hscroll), 301.0, 1.0),
        "horizontal max {}",
        layout.scroll_max_x(hscroll)
    );
    assert!(approx(layout.scroll_offset_x(hscroll), 0.0, 0.01));
    let x0 = layout.rect(cells[0]).x;
    assert!(approx(x0, hr.x + 1.0, 1.0), "first cell x {}", x0);

    // Programmatic offset shifts children left and clamps to max.
    assert!(tree.set_offset_x(hscroll, 150.0));
    assert_eq!(tree.scroll_offset_x(hscroll), Some(150.0));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(approx(layout.scroll_offset_x(hscroll), 150.0, 0.01));
    assert!(approx(layout.rect(cells[0]).x, x0 - 150.0, 0.01));
    assert!(tree.set_offset_x(hscroll, 10_000.0));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(approx(layout.scroll_offset_x(hscroll), 301.0, 1.0));
    // Horizontal scroll clips its children to the viewport rect.
    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(
        list.clips.iter().any(|c| c.rect == hr),
        "horizontal scroll clip rect"
    );
    assert!(list.quad_count > 0);
    // Clipped-away cells are culled from the draw list at max offset:
    // cells 0 and 1 end before the scroll left edge (x < 20).
    let color_of = |i: usize| Color::rgb(0.1 + 0.15 * i as f32, 0.3, 0.4);
    let cell_visible = |list: &UiDrawList, i: usize| {
        let c = color_of(i);
        list.vertices.iter().any(|v| {
            approx(v.color[0], c.r, 1e-3)
                && approx(v.color[1], c.g, 1e-3)
                && approx(v.color[2], c.b, 1e-3)
        })
    };
    assert!(!cell_visible(&list, 0), "cell 0 culled at max offset");
    assert!(!cell_visible(&list, 1), "cell 1 culled at max offset");
    assert!(cell_visible(&list, 4), "last cell visible at max offset");
    // Hit-testing follows the horizontal offset: cell 4 now under the middle.
    let cr4 = layout.rect(cells[4]);
    assert!(cr4.x < hr.right() && cr4.right() > hr.x);
    assert_eq!(
        tree.hit_test(&layout, [cr4.x + 5.0, cr4.center()[1]]),
        Some(cells[4])
    );

    // Horizontal scrollbar drag on the bottom track.
    tree.set_offset_x(hscroll, 0.0);
    let layout = lay(&mut engine, &tree, &mut shaper);
    let hr = layout.rect(hscroll);
    let track_y = hr.bottom() - 2.0 - 4.0 + 2.0;
    let track_x = hr.x + 2.0;
    let track_w = hr.w - 4.0;
    let thumb_w = (track_w * (hr.w / 501.0)).max(12.0).min(track_w);
    let grab_x = track_x + thumb_w * 0.5;
    move_to(&mut tree, &layout, grab_x, track_y);
    down(&mut tree, &layout);
    assert!(tree.node(hscroll).scroll().unwrap().dragging);
    move_to(&mut tree, &layout, hr.right() + 40.0, track_y);
    let off = tree.scroll_offset_x(hscroll).unwrap();
    assert!(approx(off, 301.0, 1.0), "horizontal drag end {}", off);
    assert!(tree
        .take_actions()
        .iter()
        .any(|a| matches!(a, UiAction::Scrolled(id) if *id == hscroll)));
    up(&mut tree, &layout);
    assert!(!tree.node(hscroll).scroll().unwrap().dragging);

    // Wheel scrolls a horizontal container along X (delta_y → offset_x).
    tree.set_offset_x(hscroll, 0.0);
    let layout = lay(&mut engine, &tree, &mut shaper);
    move_to(&mut tree, &layout, hr.center()[0], hr.center()[1]);
    tree.handle_event(UiEvent::Wheel { delta_y: 80.0 }, &layout);
    assert!(approx(tree.scroll_offset_x(hscroll).unwrap(), 80.0, 0.01));
    // set_offset maps onto the active axis for horizontal containers too.
    assert!(tree.set_offset(hscroll, 120.0));
    assert!(approx(tree.scroll_offset_x(hscroll).unwrap(), 120.0, 0.01));
}

#[test]
fn modal_stack_top_only_input_and_dismiss() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let under_btn = tree.button(
        root,
        "Under",
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(40.0, 40.0))
            .size(Dimension::dp(120.0), Dimension::dp(40.0)),
    );
    // First created modal A (red backdrop), then modal B (blue backdrop).
    let modal_a = tree.modal(
        root,
        ModalData::new(false)
            .close_on_backdrop(true)
            .backdrop(Color::rgba(1.0, 0.0, 0.0, 0.6)),
        NodeProps::new()
            .anchor(Anchor::top_left())
            .size(Dimension::pct(100.0), Dimension::pct(100.0)),
    );
    let btn_a = tree.button(
        modal_a,
        "A ok",
        NodeProps::new()
            .anchor(Anchor::center())
            .size(Dimension::dp(120.0), Dimension::dp(40.0)),
    );
    let modal_b = tree.modal(
        root,
        ModalData::new(false)
            .close_on_backdrop(true)
            .backdrop(Color::rgba(0.0, 0.0, 1.0, 0.6)),
        NodeProps::new()
            .anchor(Anchor::top_left())
            .size(Dimension::pct(100.0), Dimension::pct(100.0)),
    );
    let btn_b = tree.button(
        modal_b,
        "B ok",
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(100.0, 100.0))
            .size(Dimension::dp(120.0), Dimension::dp(40.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    assert!(!tree.has_open_modal());

    // Open B first, then A: A is the top of the stack even though B was
    // created first in the tree.
    assert!(tree.set_modal_open(modal_b, true));
    assert!(tree.set_modal_open(modal_a, true));
    assert!(tree.has_open_modal());
    assert_eq!(tree.modal_stack(), &[modal_b, modal_a]);
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(tree.top_modal(&layout), Some(modal_a));

    // Overlay draw order follows the stack: B's backdrop (blue) is drawn
    // before A's backdrop (red), so A is painted on top.
    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    let color_pos = |c: Color| {
        list.vertices
            .iter()
            .position(|v| {
                (v.mode == MODE_SOLID || v.mode == MODE_SDF)
                    && approx(v.color[0], c.r, 1e-3)
                    && approx(v.color[1], c.g, 1e-3)
                    && approx(v.color[2], c.b, 1e-3)
            })
            .expect("modal backdrop vertex")
    };
    assert!(
        color_pos(Color::rgb(0.0, 0.0, 1.0)) < color_pos(Color::rgb(1.0, 0.0, 0.0)),
        "top-of-stack modal backdrop must be drawn last"
    );

    // Input only reaches the top modal: hitting where B's button lives hits
    // A's backdrop, not B's button.
    let br = layout.rect(btn_b);
    assert_eq!(tree.hit_test(&layout, br.center()), Some(modal_a));
    // A point over the lower-layer button hits the top modal backdrop too.
    let ur = layout.rect(under_btn);
    assert_eq!(tree.hit_test(&layout, ur.center()), Some(modal_a));
    // Focus traversal is restricted to the top modal subtree.
    assert_eq!(tree.focus_order(&layout), vec![btn_a]);

    // Backdrop click emits Dismiss(top) only and never clicks lower buttons.
    move_to(&mut tree, &layout, ur.center()[0], ur.center()[1]);
    down(&mut tree, &layout);
    up(&mut tree, &layout);
    let actions = tree.take_actions();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, UiAction::Dismiss(id) if *id == modal_a)),
        "top modal dismissed: {:?}",
        actions
    );
    assert!(!actions
        .iter()
        .any(|a| matches!(a, UiAction::Dismiss(id) if *id == modal_b)));
    assert!(!actions
        .iter()
        .any(|a| matches!(a, UiAction::Click(id) if *id == under_btn || *id == btn_b)));

    // Escape also only dismisses the top modal (A), B stays open.
    key(&mut tree, &layout, UiKey::Escape);
    let actions = tree.take_actions();
    assert!(actions
        .iter()
        .any(|a| matches!(a, UiAction::Dismiss(id) if *id == modal_a)));
    assert!(!actions
        .iter()
        .any(|a| matches!(a, UiAction::Dismiss(id) if *id == modal_b)));

    // Close A: B is now the top modal and receives input/focus.
    assert!(tree.set_modal_open(modal_a, false));
    assert_eq!(tree.modal_stack(), &[modal_b]);
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(tree.top_modal(&layout), Some(modal_b));
    assert!(tree.has_open_modal());
    assert_eq!(tree.focus_order(&layout), vec![btn_b]);
    assert_eq!(tree.hit_test(&layout, br.center()), Some(btn_b));
    key(&mut tree, &layout, UiKey::Escape);
    let actions = tree.take_actions();
    assert!(actions
        .iter()
        .any(|a| matches!(a, UiAction::Dismiss(id) if *id == modal_b)));
    assert!(!actions
        .iter()
        .any(|a| matches!(a, UiAction::Dismiss(id) if *id == modal_a)));

    // Close B as well: input goes back to the lower layer.
    assert!(tree.set_modal_open(modal_b, false));
    assert!(!tree.has_open_modal());
    assert!(tree.modal_stack().is_empty());
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert_eq!(tree.top_modal(&layout), None);
    assert_eq!(tree.hit_test(&layout, ur.center()), Some(under_btn));
    move_to(&mut tree, &layout, ur.center()[0], ur.center()[1]);
    down(&mut tree, &layout);
    up(&mut tree, &layout);
    let actions = tree.take_actions();
    assert!(actions
        .iter()
        .any(|a| matches!(a, UiAction::Click(id) if *id == under_btn)));
}

#[test]
fn tooltip_multiline_and_viewport_clamp() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let single = tree.tooltip(
        root,
        TooltipData::new("Line one").visible(true),
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(30.0, 30.0))
            .width(Dimension::dp(200.0)),
    );
    let multi = tree.tooltip(
        root,
        TooltipData::new("Line one\nLine two").visible(true),
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(300.0, 30.0))
            .width(Dimension::dp(200.0)),
    );
    // Anchored past the bottom-right corner: must be clamped into the
    // viewport instead of sticking out.
    let clamped = tree.tooltip(
        root,
        TooltipData::new("Edge line one\nEdge line two").visible(true),
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(1900.0, 1060.0))
            .width(Dimension::dp(220.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let r_single = layout.rect(single);
    let r_multi = layout.rect(multi);
    let r_clamped = layout.rect(clamped);
    assert!(r_single.h > 0.0 && r_multi.h > 0.0);
    assert!(
        r_multi.h > r_single.h + 8.0,
        "two lines ({}) must be taller than one ({})",
        r_multi.h,
        r_single.h
    );
    assert!(
        r_clamped.right() <= VIEWPORT[0] + 0.01,
        "tooltip clamped right: {:?}",
        r_clamped
    );
    assert!(
        r_clamped.bottom() <= VIEWPORT[1] + 0.01,
        "tooltip clamped bottom: {:?}",
        r_clamped
    );
    assert!(r_clamped.x >= 0.0 && r_clamped.y >= 0.0);
    assert!(r_clamped.w > 0.0 && r_clamped.h > r_single.h + 8.0);
    // Multi-line tooltip draws glyphs on two lines (more glyph quads than
    // the single-line one).
    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    let count_glyphs = |rect: Rect| -> usize {
        list.vertices
            .iter()
            .filter(|v| {
                v.mode == MODE_TEXT
                    && v.pos[0] >= rect.x - 1.0
                    && v.pos[0] <= rect.right() + 1.0
                    && v.pos[1] >= rect.y - 1.0
                    && v.pos[1] <= rect.bottom() + 1.0
            })
            .count()
    };
    let g_single = count_glyphs(r_single);
    let g_multi = count_glyphs(r_multi);
    assert!(g_single > 0, "single-line tooltip glyphs");
    assert!(
        g_multi >= g_single + 8,
        "multi-line tooltip glyphs {} vs single {}",
        g_multi,
        g_single
    );
    // Distinct y rows for the two lines of the multi-line tooltip.
    let line_ys: Vec<f32> = list
        .vertices
        .iter()
        .filter(|v| {
            v.mode == MODE_TEXT
                && v.pos[0] >= r_multi.x - 1.0
                && v.pos[0] <= r_multi.right() + 1.0
                && v.pos[1] >= r_multi.y - 1.0
                && v.pos[1] <= r_multi.bottom() + 1.0
        })
        .map(|v| v.pos[1].round())
        .collect();
    assert!(line_ys.iter().any(|y| *y > r_multi.y + r_multi.h * 0.4));

    // A tooltip anchored outside the top-left is clamped to (0, 0).
    let top_left_tip = tree.tooltip(
        root,
        TooltipData::new("Offscreen").visible(true),
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(-40.0, -30.0))
            .width(Dimension::dp(120.0)),
    );
    let layout = lay(&mut engine, &tree, &mut shaper);
    let r_off = layout.rect(top_left_tip);
    assert!(r_off.x >= 0.0 && r_off.y >= 0.0, "clamped top-left {:?}", r_off);
}

#[test]
fn sdf_mode_flags_radius_and_single_mode_batches() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let rounded_color = Color::rgb(0.25, 0.5, 0.75);
    let square_color = Color::rgb(0.4, 0.3, 0.2);
    let rounded = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(20.0, 20.0))
            .size(Dimension::dp(120.0), Dimension::dp(60.0))
            .background(rounded_color)
            .radius(8.0),
    );
    let _square = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(20.0, 100.0))
            .size(Dimension::dp(120.0), Dimension::dp(60.0))
            .background(square_color),
    );
    // Rounded panel with a border (border strips are square MODE_SOLID).
    let _bordered = tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(20.0, 180.0))
            .size(Dimension::dp(120.0), Dimension::dp(60.0))
            .background(Color::rgb(0.1, 0.1, 0.1))
            .radius(10.0)
            .border(Color::rgb(0.6, 0.6, 0.6), 2.0),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let list = UiDrawList::build(&tree, &layout, &mut shaper);
    let rr = layout.rect(rounded);

    // Rounded background: vertices in MODE_SDF with the radius in pixels.
    let sdf: Vec<_> = list.vertices.iter().filter(|v| v.mode == MODE_SDF).collect();
    assert!(!sdf.is_empty(), "rounded quads must emit MODE_SDF");
    assert!(
        sdf.iter()
            .all(|v| v.radius > 0.0 && v.radius.is_finite()),
        "SDF vertices carry a pixel radius"
    );
    assert!(
        sdf.iter().any(|v| approx(v.radius, 8.0, 0.01)
            && approx(v.color[0], rounded_color.r, 1e-3)
            && approx(v.pos[0], rr.x, 0.01)
            && approx(v.pos[1], rr.y, 0.01)),
        "rounded bg vertex is SDF with radius 8px"
    );
    assert!(
        sdf.iter().any(|v| approx(v.radius, 10.0, 0.01)
            && approx(v.color[0], 0.1, 1e-3)),
        "rounded 10px panel bg corner vertex"
    );
    // Plain quads stay MODE_SOLID with radius 0.
    let plain: Vec<_> = list
        .vertices
        .iter()
        .filter(|v| v.mode == MODE_SOLID)
        .collect();
    assert!(!plain.is_empty(), "plain square quads stay MODE_SOLID");
    assert!(plain.iter().all(|v| v.radius == 0.0));
    assert!(
        plain.iter().any(|v| approx(v.color[0], square_color.r, 1e-3)),
        "square bg is plain MODE_SOLID"
    );
    // No quad mixes modes inside one texture batch, and the rounded/plain
    // solid quads land in separate `__white` batches.
    let mut white_batches = 0usize;
    for batch in &list.texture_batches {
        let mut mode: Option<u32> = None;
        for &idx in &list.indices[batch.index_range.start as usize..batch.index_range.end as usize] {
            let m = list.vertices[idx as usize].mode;
            match mode {
                None => mode = Some(m),
                Some(prev) => assert_eq!(
                    prev, m,
                    "texture batch `{}` mixes modes {} and {}",
                    batch.texture, prev, m
                ),
            }
        }
        if batch.texture == SOLID_TEXTURE {
            white_batches += 1;
        }
    }
    assert!(
        white_batches >= 2,
        "SDF and plain solid quads must be separate batches, got {}",
        white_batches
    );
    // Text batches carry only MODE_TEXT quads.
    for batch in &list.text_batches {
        for &idx in &list.indices[batch.index_range.start as usize..batch.index_range.end as usize] {
            assert_eq!(list.vertices[idx as usize].mode, MODE_TEXT);
        }
    }
}

#[test]
fn incremental_atlas_dirty_pages_and_json_like_info() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let label = tree.text(
        root,
        "Hello",
        NodeProps::new()
            .font_size(16.0)
            .anchor(Anchor::top_left().with_offset(10.0, 10.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    assert_eq!(shaper.atlas_revision(), 0);
    assert_eq!(shaper.atlas_page_count(), 0);
    let layout = lay(&mut engine, &tree, &mut shaper);
    let mut draw = UiDrawList::new();
    assert!(draw.build_cached(&tree, &layout, &mut shaper));
    let rev0 = shaper.atlas_revision();
    assert!(rev0 > 0, "rasterized glyphs bump the atlas revision");
    let pages0 = shaper.atlas_page_count();
    assert_eq!(pages0, 1);
    // Everything is dirty against revision 0.
    assert_eq!(shaper.dirty_pages_since(0), vec![0]);
    assert_eq!(shaper.atlas_page_revision(0), rev0);
    assert_eq!(shaper.atlas_page_revisions().len(), pages0);
    let (pw, ph) = shaper.page_size(0).expect("page 0 exists");
    assert_eq!((pw, ph), (ATLAS_PAGE_SIZE, ATLAS_PAGE_SIZE));
    let pixels = shaper.page_pixels(0).expect("page 0 pixels");
    assert_eq!(pixels.len(), (pw * ph * 4) as usize);
    assert!(
        pixels.chunks(4).any(|p| p[0] == 255 && p[3] > 0),
        "rasterized page has white/alpha texels"
    );
    assert_eq!(shaper.atlas_dimensions(), vec![(pw, ph)]);
    assert_eq!(shaper.atlas_bytes(), (pw * ph * 4) as usize);
    assert_eq!(shaper.atlas_page_revision(99), 0);

    // Cached rebuild: no shaping / rasterization, no dirty pages.
    let passes = shaper.atlas_revision();
    assert!(!draw.build_cached(&tree, &layout, &mut shaper));
    let layout2 = lay(&mut engine, &tree, &mut shaper);
    let _ = layout2;
    let info = shaper.atlas_info(rev0);
    assert_eq!(info.revision, rev0);
    assert_eq!(info.since_rev, rev0);
    assert_eq!(info.page_count, pages0 as u32);
    assert!(info.dirty_pages.is_empty(), "cached frame dirty: {:?}", info.dirty_pages);
    assert_eq!(shaper.atlas_revision(), passes);

    // A different font size allocates a second page; only it becomes dirty.
    let _big = tree.text(
        root,
        "Big",
        NodeProps::new()
            .font_size(48.0)
            .anchor(Anchor::top_left().with_offset(10.0, 60.0)),
    );
    let layout = lay(&mut engine, &tree, &mut shaper);
    let _ = draw.build_cached(&tree, &layout, &mut shaper);
    let rev1 = shaper.atlas_revision();
    assert!(rev1 > rev0);
    let pages1 = shaper.atlas_page_count();
    assert_eq!(pages1, 2, "new quantized size gets its own page");
    let dirty = shaper.dirty_pages_since(rev0);
    assert_eq!(dirty, vec![1], "only the new page is dirty: {:?}", dirty);
    assert!(shaper.atlas_page_revision(1) > rev0);
    assert_eq!(
        shaper.atlas_page_revision(0),
        rev0,
        "untouched page keeps its revision"
    );
    assert_eq!(shaper.dirty_pages_since(rev1), Vec::<u32>::new());
    let info1 = shaper.atlas_info(rev0);
    assert_eq!(info1.revision, rev1);
    assert_eq!(info1.page_count, 2);
    assert_eq!(info1.dirty_pages, vec![1]);

    // New glyphs at the first size reuse page 0 (dirty), page 1 untouched.
    let _more = tree.text(
        root,
        "WORLD",
        NodeProps::new()
            .font_size(16.0)
            .anchor(Anchor::top_left().with_offset(10.0, 110.0)),
    );
    let layout = lay(&mut engine, &tree, &mut shaper);
    let _ = draw.build_cached(&tree, &layout, &mut shaper);
    let rev2 = shaper.atlas_revision();
    assert!(rev2 > rev1);
    assert_eq!(shaper.atlas_page_count(), 2);
    let dirty2 = shaper.dirty_pages_since(rev1);
    assert_eq!(dirty2, vec![0], "new glyphs dirtied page 0 only: {:?}", dirty2);
    assert!(
        shaper.atlas_page_revision(1) < rev1 + 1 || shaper.atlas_page_revision(1) <= rev1,
        "page 1 revision unchanged"
    );
    // Old revision diff still reports both pages updated since rev0.
    assert_eq!(shaper.dirty_pages_since(rev0), vec![0, 1]);
    assert!(shaper.page_pixels(1).is_some());
    assert!(label.0 < tree.len() as u32);
}

#[test]
fn dirty_page_updates_and_page_pixels_since() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let _label = tree.text(
        root,
        "Hello",
        NodeProps::new()
            .font_size(16.0)
            .anchor(Anchor::top_left().with_offset(10.0, 10.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let mut draw = UiDrawList::new();
    assert!(draw.build_cached(&tree, &layout, &mut shaper));
    let rev0 = shaper.atlas_revision();
    assert!(rev0 > 0);
    // Against revision 0 the only page is dirty and its pixels are returned.
    let updates = shaper.dirty_page_updates_since(0);
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].page, 0);
    assert_eq!(updates[0].revision, shaper.atlas_page_revision(0));
    let (pw, ph) = shaper.page_size(0).unwrap();
    assert_eq!((updates[0].width, updates[0].height), (pw, ph));
    assert_eq!(updates[0].pixels.len(), (pw * ph * 4) as usize);
    assert_eq!(Some(updates[0].pixels), shaper.page_pixels_since(0, 0));
    // Clean pages yield no updates and no pixels since the current revision.
    assert!(shaper.dirty_page_updates_since(rev0).is_empty());
    assert_eq!(shaper.page_pixels_since(0, rev0), None);
    assert_eq!(shaper.page_pixels_since(7, 0), None);
    // New glyphs at a larger size allocate page 1 only.
    let _big = tree.text(
        root,
        "Big",
        NodeProps::new()
            .font_size(48.0)
            .anchor(Anchor::top_left().with_offset(10.0, 60.0)),
    );
    let layout = lay(&mut engine, &tree, &mut shaper);
    let _ = draw.build_cached(&tree, &layout, &mut shaper);
    let updates = shaper.dirty_page_updates_since(rev0);
    assert_eq!(updates.len(), 1, "only page 1 changed: {updates:?}");
    assert_eq!(updates[0].page, 1);
    assert!(updates[0].revision > rev0);
    assert_eq!(shaper.page_pixels_since(0, rev0), None);
    assert!(shaper.page_pixels_since(1, rev0).is_some());
}

#[test]
fn rebuild_clears_stale_text_batches() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let label = tree.text(
        root,
        "Hello",
        NodeProps::new()
            .font_size(16.0)
            .anchor(Anchor::top_left().with_offset(10.0, 10.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let mut draw = UiDrawList::new();
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(draw.build_cached(&tree, &layout, &mut shaper));
    let first = draw.text_batches.len();
    assert!(first > 0);
    for batch in &draw.text_batches {
        assert!(batch.index_range.end as usize <= draw.indices.len());
    }
    // Runtime text update (`gwe.ui.set_text`) rebuilds the draw list: old
    // text batches must be dropped, not appended to the new ones.
    assert!(tree.set_text(label, "Updated label with more glyphs"));
    let layout = lay(&mut engine, &tree, &mut shaper);
    assert!(draw.build_cached(&tree, &layout, &mut shaper));
    assert!(!draw.text_batches.is_empty());
    assert!(
        draw.text_batches.len() <= first + 4,
        "stale text batches accumulated: {} (was {first})",
        draw.text_batches.len()
    );
    for batch in &draw.text_batches {
        assert!(
            batch.index_range.end as usize <= draw.indices.len(),
            "stale text batch range {:?} > {} indices",
            batch.index_range,
            draw.indices.len()
        );
    }
    assert_eq!(draw.indices.len() % 3, 0);
}
