//! Integration tests for the form-field widgets added for the `ui_*` port:
//! `EditBox`, `ComboBox` and `ProgressBar` (layout, draw list, events and
//! runtime setters). Uses the built-in `DroidSans.ttf` fixture only.

use gwe_ui::draw::UiDrawList;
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

fn text(tree: &mut UiTree, layout: &UiLayout, input: TextInput) {
    tree.handle_event(UiEvent::Text(input), layout);
}

fn panel(tree: &mut UiTree, w: f32, h: f32) -> NodeId {
    let root = tree.root();
    tree.view(
        root,
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(40.0, 40.0))
            .size(Dimension::dp(w), Dimension::dp(h))
            .column()
            .gap(8.0)
            .padding(8.0),
    )
}

#[test]
fn edit_box_focus_typing_caret_and_events() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 420.0, 260.0);
    let edit = tree.edit_box(
        panel,
        EditBoxData::new("").placeholder("Name").max_chars(6),
        NodeProps::new(),
    );
    let digits = tree.edit_box(
        panel,
        EditBoxData::new("").allowed("0123456789"),
        NodeProps::new(),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);

    let r = layout.rect(edit);
    assert!(r.w > 20.0 && r.h > 20.0, "edit rect {r:?}");
    assert!(tree.node(edit).focusable);
    assert_eq!(tree.edit_text(edit), Some(""));
    assert_eq!(tree.edit_cursor(edit), Some(0));
    assert!(tree.node(edit).edit_box().unwrap().is_empty());

    // Text input without focus is ignored.
    text(&mut tree, &layout, TextInput::Insert('x'));
    assert_eq!(tree.edit_text(edit), Some(""));
    assert!(tree.take_widget_events().is_empty());

    // Click focuses the box and puts the caret at the end.
    click(&mut tree, &layout, r.center()[0], r.center()[1]);
    assert_eq!(tree.focused(), Some(edit));
    assert!(tree
        .take_actions()
        .iter()
        .any(|a| matches!(a, UiAction::FocusChanged(Some(id)) if *id == edit)));

    for ch in ['a', 'b', 'c'] {
        text(&mut tree, &layout, TextInput::Insert(ch));
    }
    assert_eq!(tree.edit_text(edit), Some("abc"));
    assert_eq!(tree.edit_cursor(edit), Some(3));
    let evs = tree.take_widget_events();
    assert_eq!(evs.len(), 3, "{evs:?}");
    assert!(
        matches!(&evs[2], UiWidgetEvent::EditText { node, text } if *node == edit && text == "abc"),
        "{evs:?}"
    );
    assert_eq!(evs[2].node(), edit);

    // max_chars = 6: three more chars fit, the next ones are rejected silently.
    for ch in ['d', 'e', 'f', 'g'] {
        text(&mut tree, &layout, TextInput::Insert(ch));
    }
    assert_eq!(tree.edit_text(edit), Some("abcdef"));
    assert_eq!(tree.take_widget_events().len(), 3, "rejected chars emit nothing");

    // Left / Right arrows move the caret and keep the focus (UiKey path).
    key(&mut tree, &layout, UiKey::Left);
    assert_eq!(tree.edit_cursor(edit), Some(5));
    assert_eq!(tree.focused(), Some(edit));
    key(&mut tree, &layout, UiKey::Right);
    assert_eq!(tree.edit_cursor(edit), Some(6));

    // Home / Delete / End / Backspace through TextInput.
    text(&mut tree, &layout, TextInput::Home);
    assert_eq!(tree.edit_cursor(edit), Some(0));
    text(&mut tree, &layout, TextInput::Delete);
    assert_eq!(tree.edit_text(edit), Some("bcdef"));
    let evs = tree.take_widget_events();
    assert!(matches!(&evs[0], UiWidgetEvent::EditText { text, .. } if text == "bcdef"));
    text(&mut tree, &layout, TextInput::End);
    assert_eq!(tree.edit_cursor(edit), Some(5));
    text(&mut tree, &layout, TextInput::Backspace);
    assert_eq!(tree.edit_text(edit), Some("bcde"));
    tree.take_widget_events();

    // Enter submits, Space types nothing here, Escape cancels.
    key(&mut tree, &layout, UiKey::Enter);
    let evs = tree.take_widget_events();
    assert!(
        matches!(&evs[0], UiWidgetEvent::EditSubmit { node, text } if *node == edit && text == "bcde"),
        "{evs:?}"
    );
    key(&mut tree, &layout, UiKey::Space);
    assert_eq!(tree.edit_text(edit), Some("bcde"));
    assert!(tree.take_widget_events().is_empty());
    tree.take_actions();
    key(&mut tree, &layout, UiKey::Escape);
    let evs = tree.take_widget_events();
    assert!(matches!(&evs[0], UiWidgetEvent::EditCancel { node } if *node == edit));
    assert!(tree.take_actions().is_empty(), "Escape on an edit box dismisses nothing");
    assert_eq!(tree.focused(), Some(edit));

    // Filtered box: only digits are accepted.
    let dr = layout.rect(digits);
    click(&mut tree, &layout, dr.center()[0], dr.center()[1]);
    assert_eq!(tree.focused(), Some(digits));
    for ch in ['1', 'x', '2'] {
        text(&mut tree, &layout, TextInput::Insert(ch));
    }
    assert_eq!(tree.edit_text(digits), Some("12"));
    tree.take_widget_events();

    // Paste path goes through the same filter and emits EditText.
    assert!(tree.edit_insert(digits, "3y4"));
    assert_eq!(tree.edit_text(digits), Some("1234"));
    let evs = tree.take_widget_events();
    assert!(matches!(&evs[0], UiWidgetEvent::EditText { text, .. } if text == "1234"));
    assert!(!tree.edit_insert(digits, "zz"));

    // Programmatic setter: truncates to max_chars and emits no event.
    assert!(tree.set_edit_text(edit, "toolong"));
    assert_eq!(tree.edit_text(edit), Some("toolon"));
    assert!(tree.take_widget_events().is_empty());
    assert!(!tree.set_edit_text(edit, "toolon"));
    // Caret is clamped into the text and snapped to a char boundary.
    assert!(tree.set_edit_cursor(edit, 99));
    assert_eq!(tree.edit_cursor(edit), Some(6));
    assert!(!tree.set_edit_cursor(edit, 6));

    // A disabled box ignores text input.
    assert!(tree.set_enabled(digits, false));
    text(&mut tree, &layout, TextInput::Insert('9'));
    assert_eq!(tree.edit_text(digits), Some("1234"));

    // Clear wipes the text and moves the caret to the start.
    assert!(tree.set_enabled(digits, true));
    tree.set_focus(Some(digits));
    text(&mut tree, &layout, TextInput::Clear);
    assert_eq!(tree.edit_text(digits), Some(""));
    assert_eq!(tree.edit_cursor(digits), Some(0));
    let evs = tree.take_widget_events();
    assert!(matches!(&evs[0], UiWidgetEvent::EditText { text, .. } if text.is_empty()));
}

#[test]
fn edit_box_caret_blink_blur_and_draw() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 400.0, 200.0);
    let edit = tree.edit_box(
        panel,
        EditBoxData::new("").placeholder("Login"),
        NodeProps::new(),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let r = layout.rect(edit);

    // Unfocused, empty box: box quads only, placeholder glyphs, no caret.
    let base = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(base.glyph_quads > 0, "placeholder glyphs");
    assert!(base.warnings.is_empty(), "{:?}", base.warnings);
    let unfocused = base.quad_count;

    // Focus (click): caret appears immediately (blink phase 0, no fade yet).
    click(&mut tree, &layout, r.center()[0], r.center()[1]);
    assert_eq!(tree.focused(), Some(edit));
    let focused = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_eq!(focused.quad_count, unfocused + 1, "caret quad");

    // Blink: on for the first half period, off for the second, then on again.
    let caret_on = |t: &UiTree| t.node(edit).edit_box().unwrap().cursor_visible();
    assert!(caret_on(&tree));
    tree.advance(0.5);
    assert!(!caret_on(&tree), "caret off after half a period");
    tree.advance(0.2);
    assert!(!caret_on(&tree));
    assert!(tree.advance(0.3), "blink toggled back on");
    assert!(caret_on(&tree));

    // Typing restarts the blink phase so the caret is solid while typing.
    tree.advance(0.6);
    assert!(!caret_on(&tree));
    text(&mut tree, &layout, TextInput::Insert('a'));
    assert!(caret_on(&tree));
    for ch in ['b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j'] {
        text(&mut tree, &layout, TextInput::Insert(ch));
    }
    assert_eq!(tree.edit_text(edit), Some("abcdefghij"));
    let typed = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(typed.warnings.is_empty(), "{:?}", typed.warnings);
    // Deterministic draw list: rebuilding yields identical geometry.
    let again = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_eq!(again.vertex_count(), typed.vertex_count());
    assert_eq!(again.index_count(), typed.index_count());

    // Focus lost: the caret disappears and the node settles back to Normal.
    tree.handle_event(UiEvent::FocusLost, &layout);
    assert_eq!(tree.focused(), None);
    tree.advance(1.0);
    let blurred = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_eq!(blurred.quad_count, unfocused, "no caret, no highlight");
    assert!(
        blurred.glyph_quads > base.glyph_quads,
        "10 typed glyphs replace the 5-glyph placeholder"
    );
    assert_eq!(tree.edit_cursor(edit), Some(10));
}

#[test]
fn combo_box_open_select_close_and_events() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 420.0, 400.0);
    let combo = tree.combo_box(
        panel,
        ComboBoxData::new(vec!["One".into(), "Two".into(), "Three".into()], Some(0))
            .row_height(24.0),
        NodeProps::new().width(Dimension::dp(200.0)),
    );
    let other = tree.button(
        panel,
        "Other",
        NodeProps::new().size(Dimension::dp(120.0), Dimension::dp(28.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);

    let r = layout.rect(combo);
    assert!(approx(r.h, 24.0, 0.01), "combo height {}", r.h);
    assert!(approx(r.w, 200.0, 0.01));
    assert!(tree.node(combo).focusable);
    assert_eq!(tree.combo_selected(combo), Some(0));
    assert_eq!(tree.combo_selected_text(combo), Some("One"));
    assert_eq!(tree.combo_open(combo), Some(false));

    // Click the box: focus + popup opens below it.
    click(&mut tree, &layout, r.center()[0], r.center()[1]);
    assert_eq!(tree.focused(), Some(combo));
    assert_eq!(tree.combo_open(combo), Some(true));
    let evs = tree.take_widget_events();
    assert!(
        matches!(evs.as_slice(), [UiWidgetEvent::ComboOpen { node, open: true }] if *node == combo),
        "{evs:?}"
    );
    let popup = tree
        .node(combo)
        .combo_box()
        .unwrap()
        .popup_rect(r, 1.0)
        .unwrap();
    assert!(approx(popup.y, r.bottom(), 0.01));
    assert!(approx(popup.h, 24.0 * 3.0, 0.01));
    // Hit-testing reaches the popup rows even though they lie outside the box.
    assert_eq!(
        tree.hit_test(&layout, [popup.x + 10.0, popup.y + 24.0 * 2.0 + 5.0]),
        Some(combo)
    );
    // Hover tracks the popup row under the pointer.
    tree.handle_event(
        UiEvent::PointerMove {
            x: popup.x + 10.0,
            y: popup.y + 24.0 * 1.5,
        },
        &layout,
    );
    assert_eq!(tree.node(combo).combo_box().unwrap().hover, Some(1));

    // Click the third row: selects it and closes the popup.
    click(&mut tree, &layout, popup.x + 10.0, popup.y + 24.0 * 2.5);
    assert_eq!(tree.combo_selected(combo), Some(2));
    assert_eq!(tree.combo_selected_text(combo), Some("Three"));
    assert_eq!(tree.combo_open(combo), Some(false));
    let evs = tree.take_widget_events();
    assert!(
        matches!(&evs[0], UiWidgetEvent::ComboChanged { node, index: 2 } if *node == combo),
        "{evs:?}"
    );
    assert!(matches!(&evs[1], UiWidgetEvent::ComboOpen { node, open: false } if *node == combo));
    assert_eq!(evs.len(), 2);

    // Keyboard: Enter opens, Up/Down move the selection, Escape closes.
    key(&mut tree, &layout, UiKey::Enter);
    assert_eq!(tree.combo_open(combo), Some(true));
    tree.take_widget_events();
    key(&mut tree, &layout, UiKey::Down);
    assert_eq!(tree.combo_selected(combo), Some(2));
    assert!(tree.take_widget_events().is_empty(), "clamped selection emits nothing");
    key(&mut tree, &layout, UiKey::Up);
    assert_eq!(tree.combo_selected(combo), Some(1));
    let evs = tree.take_widget_events();
    assert!(
        matches!(&evs[0], UiWidgetEvent::ComboChanged { node, index: 1 } if *node == combo),
        "{evs:?}"
    );
    key(&mut tree, &layout, UiKey::Escape);
    assert_eq!(tree.combo_open(combo), Some(false));
    let evs = tree.take_widget_events();
    assert!(matches!(&evs[0], UiWidgetEvent::ComboOpen { node, open: false } if *node == combo));
    assert_eq!(tree.focused(), Some(combo), "Escape keeps the focus");
    // Closed combo + Down still changes the value and keeps the focus.
    key(&mut tree, &layout, UiKey::Down);
    assert_eq!(tree.combo_selected(combo), Some(2));
    assert_eq!(tree.focused(), Some(combo));
    tree.take_widget_events();

    // A press elsewhere closes the open popup and moves the focus.
    key(&mut tree, &layout, UiKey::Enter);
    assert_eq!(tree.combo_open(combo), Some(true));
    tree.take_widget_events();
    let or = layout.rect(other);
    click(&mut tree, &layout, or.center()[0], or.center()[1]);
    assert_eq!(tree.combo_open(combo), Some(false));
    let evs = tree.take_widget_events();
    assert!(
        evs.iter()
            .any(|e| matches!(e, UiWidgetEvent::ComboOpen { node, open: false } if *node == combo)),
        "{evs:?}"
    );
    assert_eq!(tree.focused(), Some(other));

    // Runtime setters never emit widget events.
    tree.take_widget_events();
    assert!(tree.set_combo_items(combo, vec!["A".into(), "B".into()]));
    assert_eq!(tree.combo_selected(combo), None, "out-of-range selection dropped");
    assert!(tree.set_combo_selected(combo, Some(1)));
    assert_eq!(tree.combo_selected_text(combo), Some("B"));
    assert!(!tree.set_combo_selected(combo, Some(1)));
    assert!(tree.set_combo_open(combo, true));
    assert_eq!(tree.combo_open(combo), Some(true));
    assert!(tree.set_combo_open(combo, false));
    assert!(tree.take_widget_events().is_empty());
    assert!(tree.set_combo_selected(combo, Some(9)));
    assert_eq!(tree.combo_selected(combo), None);
}

#[test]
fn combo_box_popup_window_scroll_and_draw() {
    // Data-level: a 4-row window over 20 items follows the selection.
    let items: Vec<String> = (0..20).map(|i| format!("Item {i}")).collect();
    let mut data = ComboBoxData::new(items.clone(), Some(10))
        .max_visible_rows(4)
        .row_height(20.0);
    assert_eq!(data.visible_count(), 4);
    assert_eq!(data.max_first_row(), 16);
    data.ensure_visible();
    assert_eq!(data.visible_range(), (7, 11));
    assert!(data.popup_rect(Rect::new(0.0, 0.0, 100.0, 24.0), 1.0).is_none(), "closed");
    data.open = true;
    let popup = data.popup_rect(Rect::new(0.0, 0.0, 100.0, 24.0), 1.0).unwrap();
    assert!(approx(popup.y, 24.0, 0.01) && approx(popup.h, 80.0, 0.01));
    assert_eq!(data.row_at(Rect::new(0.0, 0.0, 100.0, 24.0), 1.0, 24.0 + 45.0), Some(9));
    assert!(data.scroll_rows(1));
    assert_eq!(data.visible_range(), (8, 12));
    assert!(data.scroll_rows(-3));
    assert_eq!(data.visible_range(), (5, 9));
    assert!(data.scroll_rows(-100));
    assert_eq!(data.first_row, 0);
    assert!(!data.scroll_rows(-1), "already at the top");
    data.set_selected(Some(19));
    assert_eq!(data.visible_range(), (16, 20));

    // Tree-level: popup geometry, wheel scrolling and draw list.
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 420.0, 420.0);
    let combo = tree.combo_box(
        panel,
        ComboBoxData::new(items, Some(18))
            .max_visible_rows(4)
            .row_height(20.0),
        NodeProps::new().width(Dimension::dp(180.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let r = layout.rect(combo);
    assert!(approx(r.h, 20.0, 0.01));

    let closed = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(closed.warnings.is_empty(), "{:?}", closed.warnings);

    click(&mut tree, &layout, r.center()[0], r.center()[1]);
    assert_eq!(tree.combo_open(combo), Some(true));
    let data = tree.node(combo).combo_box().unwrap();
    assert_eq!(data.visible_range(), (15, 19), "window follows the selection");
    let popup = data.popup_rect(r, 1.0).unwrap();
    assert!(approx(popup.h, 80.0, 0.01));

    let open = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(open.quad_count > closed.quad_count + 4, "popup panel + rows");
    assert!(open.glyph_quads > closed.glyph_quads, "row labels");
    assert!(
        open.clips.iter().any(|c| approx(c.rect.y, popup.y, 0.01)
            && approx(c.rect.h, popup.h, 0.01)
            && approx(c.rect.w, popup.w, 0.01)),
        "popup is clipped to its own rect: {:?}",
        open.clips.iter().map(|c| c.rect).collect::<Vec<_>>()
    );
    let again = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_eq!(again.vertex_count(), open.vertex_count());
    assert_eq!(again.index_count(), open.index_count());

    // Wheel over the open popup scrolls the row window.
    tree.handle_event(
        UiEvent::PointerMove {
            x: popup.x + 8.0,
            y: popup.y + 8.0,
        },
        &layout,
    );
    tree.handle_event(UiEvent::Wheel { delta_y: 1.0 }, &layout);
    assert_eq!(tree.node(combo).combo_box().unwrap().first_row, 16);
    // One wheel event scrolls one row (the delta sign picks the direction).
    tree.handle_event(UiEvent::Wheel { delta_y: -2.0 }, &layout);
    assert_eq!(tree.node(combo).combo_box().unwrap().first_row, 15);
    // The selection is unchanged by wheel scrolling.
    assert_eq!(tree.combo_selected(combo), Some(18));
}

#[test]
fn progress_bar_clamp_draw_and_no_events() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 320.0, 160.0);
    let bar = tree.progress_bar(
        panel,
        ProgressBarData::from_percent(50.0).thickness(10.0),
        NodeProps::new().width(Dimension::dp(200.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);

    let r = layout.rect(bar);
    assert!(approx(r.h, 10.0, 0.01), "bar height {}", r.h);
    assert!(approx(r.w, 200.0, 0.01));
    assert!(!tree.node(bar).focusable);
    assert_eq!(tree.progress(bar), Some(50.0));

    // Value clamping and change detection.
    assert!(tree.set_progress(bar, 150.0));
    assert_eq!(tree.progress(bar), Some(100.0));
    assert!(!tree.set_progress(bar, 100.0));
    assert!(tree.set_progress(bar, -5.0));
    assert_eq!(tree.progress(bar), Some(0.0));
    assert!(!tree.set_progress(bar, f32::NAN), "non-finite value is ignored");
    assert_eq!(tree.progress(bar), Some(0.0));
    assert!(approx(tree.node(bar).progress_bar().unwrap().fraction(), 0.0, 1e-6));
    assert!(approx(ProgressBarData::from_fraction(0.3).percent(), 30.0, 0.01));
    assert!(approx(ProgressBarData::new(10.0, 10.0, 5.0).fraction(), 0.0, 1e-6));
    assert!(approx(ProgressBarData::new(0.0, 4.0, 1.0).fraction(), 0.25, 1e-6));

    // Draw: track only at 0 %, track + fill at 50 %; no text without a label.
    let zero = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_eq!(zero.glyph_quads, 0, "no label, no glyphs");
    assert_eq!(zero.quad_count, 1, "track quad only");
    assert!(tree.set_progress(bar, 50.0));
    let half = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_eq!(half.quad_count, 2, "track + fill quad");
    assert!(half.warnings.is_empty(), "{:?}", half.warnings);
    let again = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_eq!(again.vertex_count(), half.vertex_count());
    assert_eq!(again.index_count(), half.index_count());

    // A label adds centred glyphs; the value still drives the fill.
    let labelled = tree.progress_bar(
        panel,
        ProgressBarData::new(0.0, 1.0, 0.25).label("25%"),
        NodeProps::new().width(Dimension::dp(200.0)),
    );
    let layout = lay(&mut engine, &tree, &mut shaper);
    let with_label = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(with_label.glyph_quads > 0, "label glyphs");
    assert!(tree.set_progress(labelled, 0.5));
    assert_eq!(tree.progress(labelled), Some(0.5));
    let updated = UiDrawList::build(&tree, &layout, &mut shaper);
    assert_eq!(updated.glyph_quads, with_label.glyph_quads, "same label text");
    assert!(updated.quad_count >= with_label.quad_count);

    // Draw-only: a click does not focus the bar and queues nothing.
    tree.take_actions();
    tree.take_widget_events();
    click(&mut tree, &layout, r.center()[0], r.center()[1]);
    assert_ne!(tree.focused(), Some(bar));
    assert!(tree.take_actions().is_empty());
    assert!(tree.take_widget_events().is_empty());
}

#[test]
fn form_fields_focus_order_and_intrinsic_sizes() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 420.0, 320.0);
    let bar = tree.progress_bar(
        panel,
        ProgressBarData::from_fraction(0.5),
        NodeProps::new().width(Dimension::dp(200.0)),
    );
    let edit = tree.edit_box(panel, EditBoxData::new("hello"), NodeProps::new());
    let combo = tree.combo_box(
        panel,
        ComboBoxData::new(vec!["Alpha".into(), "Beta".into()], Some(0)),
        NodeProps::new(),
    );
    let button = tree.button(panel, "OK", NodeProps::new());
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);

    // Intrinsic sizes: auto width from the text, fixed height from the data.
    let er = layout.rect(edit);
    let cr = layout.rect(combo);
    let br = layout.rect(bar);
    assert!(er.w > 30.0 && er.h > 20.0, "edit rect {er:?}");
    assert!(cr.w > 40.0 && approx(cr.h, 28.0, 0.01), "combo rect {cr:?}");
    assert!(approx(br.h, 8.0, 0.01), "default thickness 8 dp, got {}", br.h);

    // Tab order: edit_box → combo_box → button; the progress bar is skipped.
    assert_eq!(tree.focus_order(&layout), vec![edit, combo, button]);
    key(&mut tree, &layout, UiKey::Tab);
    assert_eq!(tree.focused(), Some(edit));
    key(&mut tree, &layout, UiKey::Tab);
    assert_eq!(tree.focused(), Some(combo));
    key(&mut tree, &layout, UiKey::Tab);
    assert_eq!(tree.focused(), Some(button));
    key(&mut tree, &layout, UiKey::Tab);
    assert_eq!(tree.focused(), Some(edit));

    // Up/Down on a focused edit box fall through to focus traversal.
    key(&mut tree, &layout, UiKey::Down);
    assert_eq!(tree.focused(), Some(combo));
    // Left/Right on an edit box are consumed by the caret.
    tree.set_focus(Some(edit));
    key(&mut tree, &layout, UiKey::Right);
    assert_eq!(tree.focused(), Some(edit));
    assert_eq!(tree.edit_cursor(edit), Some(5));
}
