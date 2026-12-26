//! Plan 54 UI1: explicit `consumed` of [`UiTree::handle_event`] and the
//! focus/capture hold of `EditBox`/`ComboBox`.
//!
//! The tree decides `consumed` from its own input state (hit-test, focus,
//! modal stack) — never from listeners or callbacks — and pairs every mouse
//! press with its release on the same recipient. One physical gesture must
//! perform one action and must not leak to the host (exit / capture).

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

fn lay(engine: &mut LayoutEngine, tree: &UiTree, shaper: &mut TextShaper) -> UiLayout {
    engine.layout(tree, shaper, VIEWPORT, 1.0).clone()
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

fn move_to(tree: &mut UiTree, layout: &UiLayout, x: f32, y: f32) -> UiEventResult {
    tree.handle_event(UiEvent::PointerMove { x, y }, layout)
}

fn down(tree: &mut UiTree, layout: &UiLayout) -> UiEventResult {
    tree.handle_event(
        UiEvent::PointerDown {
            button: PointerButton::Left,
        },
        layout,
    )
}

fn up(tree: &mut UiTree, layout: &UiLayout) -> UiEventResult {
    tree.handle_event(
        UiEvent::PointerUp {
            button: PointerButton::Left,
        },
        layout,
    )
}

fn key(tree: &mut UiTree, layout: &UiLayout, key: UiKey) -> UiEventResult {
    tree.handle_event(UiEvent::Key { key, pressed: true }, layout)
}

#[test]
fn click_on_edit_box_is_consumed_and_pairs_its_release() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 420.0, 200.0);
    let edit = tree.edit_box(panel, EditBoxData::new("hero"), NodeProps::new());
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let r = layout.rect(edit);

    // Moving over a widget is UI input; moving over empty space is not.
    assert!(move_to(&mut tree, &layout, r.center()[0], r.center()[1]).consumed);
    assert!(!move_to(&mut tree, &layout, 5.0, 5.0).consumed);
    assert!(move_to(&mut tree, &layout, r.center()[0], r.center()[1]).consumed);
    tree.take_actions();

    // Press: consumed by the field, focuses it (one action), no capture leak.
    let press = down(&mut tree, &layout);
    assert!(press.consumed, "press on a field is consumed");
    assert_eq!(tree.focused(), Some(edit));
    assert!(tree.focus_holds_capture(), "field focus holds the pointer");
    assert_eq!(press.actions, 1, "FocusChanged only: {press:?}");
    assert!(matches!(
        tree.take_actions().as_slice(),
        [UiAction::FocusChanged(Some(id))] if *id == edit
    ));

    // Release: still consumed, no action (a field is not a button).
    let release = up(&mut tree, &layout);
    assert!(release.consumed, "release after a press on a field is consumed");
    assert_eq!(release.actions, 0);
    assert!(tree.take_actions().is_empty());
}

#[test]
fn typing_enter_and_escape_on_edit_box_are_consumed() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 420.0, 200.0);
    let edit = tree.edit_box(panel, EditBoxData::new("hero").max_chars(8), NodeProps::new());
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let r = layout.rect(edit);
    move_to(&mut tree, &layout, r.center()[0], r.center()[1]);
    down(&mut tree, &layout);
    up(&mut tree, &layout);
    tree.take_actions();
    tree.take_widget_events();

    // Typing into the focused field is consumed and emits EditText.
    let typed = tree.handle_event(UiEvent::Text(TextInput::Insert('x')), &layout);
    assert!(typed.consumed);
    assert_eq!(typed.widget_events, 1);
    assert_eq!(tree.edit_text(edit), Some("herox"));
    let evs = tree.take_widget_events();
    assert!(
        matches!(&evs[0], UiWidgetEvent::EditText { node, text } if *node == edit && text == "herox"),
        "{evs:?}"
    );

    // A filtered-out / no-op command is still UI input while the field owns
    // the keyboard.
    let noop = tree.handle_event(UiEvent::Text(TextInput::Delete), &layout);
    assert!(noop.consumed, "focused field keeps the keyboard");

    // Enter submits once and is consumed (no host Enter handling).
    let enter = key(&mut tree, &layout, UiKey::Enter);
    assert!(enter.consumed);
    assert_eq!(enter.widget_events, 1);
    let evs = tree.take_widget_events();
    assert!(
        matches!(&evs[0], UiWidgetEvent::EditSubmit { node, text } if *node == edit && text == "herox"),
        "{evs:?}"
    );
    assert!(tree.take_actions().is_empty());

    // Escape cancels the edit, is consumed and dismisses nothing.
    let escape = key(&mut tree, &layout, UiKey::Escape);
    assert!(escape.consumed, "Escape in a focused field is consumed");
    assert_eq!(escape.widget_events, 1);
    let evs = tree.take_widget_events();
    assert!(matches!(&evs[0], UiWidgetEvent::EditCancel { node } if *node == edit));
    assert!(tree.take_actions().is_empty(), "no Dismiss from an edit box");
    assert_eq!(tree.focused(), Some(edit));
}

#[test]
fn combo_popup_escape_is_consumed_and_never_dismisses() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 420.0, 200.0);
    let combo = tree.combo_box(
        panel,
        ComboBoxData::new(vec!["Low".into(), "High".into()], Some(0)),
        NodeProps::new(),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let r = layout.rect(combo);

    move_to(&mut tree, &layout, r.center()[0], r.center()[1]);
    let press = down(&mut tree, &layout);
    let release = up(&mut tree, &layout);
    assert!(press.consumed && release.consumed);
    assert_eq!(tree.combo_open(combo), Some(true));
    assert!(tree.focus_holds_capture(), "open list holds the pointer");
    tree.take_actions();
    tree.take_widget_events();

    // Escape closes the popup: consumed, no Dismiss action for the host.
    let escape = key(&mut tree, &layout, UiKey::Escape);
    assert!(escape.consumed, "Escape on an open list is consumed");
    assert_eq!(tree.combo_open(combo), Some(false));
    let evs = tree.take_widget_events();
    assert!(matches!(
        &evs[0],
        UiWidgetEvent::ComboOpen { node, open: false } if *node == combo
    ));
    assert!(tree.take_actions().is_empty(), "the open list owns Escape");

    // The combo keeps the keyboard focus (closed): the next Escape has
    // nothing to close in the widget and falls through to the host.
    let next = key(&mut tree, &layout, UiKey::Escape);
    assert!(!next.consumed, "closed list does not claim Escape");
    assert!(tree.take_actions().is_empty(), "no modal to dismiss");
    assert!(tree.focus_holds_capture(), "focused combo still holds the pointer");
}

#[test]
fn modal_dismiss_is_consumed_and_plain_escape_is_not() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let modal = tree.modal(
        root,
        ModalData::new(false).close_on_backdrop(true),
        NodeProps::new()
            .anchor(Anchor::top_left())
            .size(Dimension::pct(100.0), Dimension::pct(100.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let _ = lay(&mut engine, &tree, &mut shaper);

    // Nothing open, nothing focused: Escape belongs to the explicit exit.
    let layout = layout_of(&mut engine, &tree, &mut shaper);
    let plain = key(&mut tree, &layout, UiKey::Escape);
    assert!(!plain.consumed, "Escape with nothing to claim is not UI input");
    assert_eq!(plain.actions, 0);
    assert!(tree.take_actions().is_empty());

    // Open modal: Escape dismisses the top modal and is consumed.
    assert!(tree.set_modal_open(modal, true));
    let layout = layout_of(&mut engine, &tree, &mut shaper);
    let dismiss = key(&mut tree, &layout, UiKey::Escape);
    assert!(dismiss.consumed, "modal dismiss is consumed");
    assert_eq!(dismiss.actions, 1);
    assert!(matches!(
        tree.take_actions().as_slice(),
        [UiAction::Dismiss(id)] if *id == modal
    ));

    // Closed again: Escape is the host's explicit exit path once more.
    assert!(tree.set_modal_open(modal, false));
    let layout = layout_of(&mut engine, &tree, &mut shaper);
    let exit = key(&mut tree, &layout, UiKey::Escape);
    assert!(!exit.consumed);
    assert!(tree.take_actions().is_empty());
}

fn layout_of(engine: &mut LayoutEngine, tree: &UiTree, shaper: &mut TextShaper) -> UiLayout {
    lay(engine, tree, shaper)
}

#[test]
fn press_and_release_pair_to_the_same_recipient() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 420.0, 200.0);
    let button = tree.button(panel, "Go", NodeProps::new());
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let r = layout.rect(button);

    // Press on the button, drag off it, release over empty space: the release
    // still belongs to the button's gesture (consumed), but no click fires.
    move_to(&mut tree, &layout, r.center()[0], r.center()[1]);
    let press = down(&mut tree, &layout);
    assert!(press.consumed);
    assert_eq!(tree.pressed(), Some(button));
    assert_eq!(press.actions, 1, "only the focus change on press: {press:?}");
    tree.take_actions();
    move_to(&mut tree, &layout, 5.0, 5.0);
    let release = up(&mut tree, &layout);
    assert!(release.consumed, "release stays with the pressed recipient");
    assert_eq!(release.actions, 0, "released outside: no click");
    assert!(tree.take_actions().is_empty());
    assert_eq!(tree.pressed(), None);

    // Press and release over empty space: nothing claims the gesture.
    let press = down(&mut tree, &layout);
    assert!(!press.consumed, "empty space press is not consumed");
    assert_eq!(tree.pressed(), None);
    let release = up(&mut tree, &layout);
    assert!(!release.consumed, "empty space release is not consumed");
    assert!(tree.take_actions().is_empty());
}
#[test]
fn one_physical_click_is_one_action() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 420.0, 200.0);
    let button = tree.button(panel, "Go", NodeProps::new());
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let r = layout.rect(button);

    move_to(&mut tree, &layout, r.center()[0], r.center()[1]);
    let press = down(&mut tree, &layout);
    assert!(press.consumed);
    assert!(
        !tree.actions().iter().any(|a| matches!(a, UiAction::Click(_))),
        "no click on press: {:?}",
        tree.actions()
    );
    let release = up(&mut tree, &layout);
    assert!(release.consumed);
    assert_eq!(release.actions, 1, "exactly one action per click");
    let clicks = tree
        .take_actions()
        .into_iter()
        .filter(|a| matches!(a, UiAction::Click(_)))
        .count();
    assert_eq!(clicks, 1, "one physical click is one Click action");

    // Keyboard activation is one action and consumed too.
    let enter = key(&mut tree, &layout, UiKey::Enter);
    assert!(enter.consumed);
    assert_eq!(enter.actions, 1);
    assert!(matches!(
        tree.take_actions().as_slice(),
        [UiAction::Click(id)] if *id == button
    ));
}

#[test]
fn focus_holds_capture_tracks_fields_and_lists() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 420.0, 260.0);
    let edit = tree.edit_box(panel, EditBoxData::new(""), NodeProps::new());
    let combo = tree.combo_box(
        panel,
        ComboBoxData::new(vec!["A".into(), "B".into()], None),
        NodeProps::new(),
    );
    let button = tree.button(panel, "Go", NodeProps::new());
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);

    assert!(!tree.focus_holds_capture(), "nothing focused");

    // Click the edit box: focus holds the pointer.
    let er = layout.rect(edit);
    move_to(&mut tree, &layout, er.center()[0], er.center()[1]);
    down(&mut tree, &layout);
    up(&mut tree, &layout);
    assert_eq!(tree.focused(), Some(edit));
    assert!(tree.focus_holds_capture());

    // Tab moves to the combo box (still a field/list), then to the button.
    assert!(key(&mut tree, &layout, UiKey::Tab).consumed);
    assert_eq!(tree.focused(), Some(combo));
    assert!(tree.focus_holds_capture(), "focused list holds the pointer");
    assert!(key(&mut tree, &layout, UiKey::Tab).consumed);
    assert_eq!(tree.focused(), Some(button));
    assert!(!tree.focus_holds_capture(), "a button does not hold the pointer");

    // Opening the popup keeps the pointer with the UI even when the focus is
    // on a plain button: an open list owns the pointer.
    assert!(tree.set_combo_open(combo, true));
    assert_eq!(tree.focused(), Some(button));
    assert!(
        tree.focus_holds_capture(),
        "an open popup keeps the pointer with the UI"
    );
    assert!(tree.set_combo_open(combo, false));
    assert!(!tree.focus_holds_capture());
}

#[test]
fn wheel_is_consumed_only_by_scrollables() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 300.0, 120.0);
    let scroll = tree.scroll(panel, ScrollData::new(), NodeProps::new());
    for i in 0..10 {
        tree.text(scroll, format!("row {i}"), NodeProps::new());
    }
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
    let r = layout.rect(scroll);

    move_to(&mut tree, &layout, r.center()[0], r.center()[1]);
    let wheel = tree.handle_event(UiEvent::Wheel { delta_y: 40.0 }, &layout);
    assert!(wheel.consumed, "scroll container claims the wheel");

    move_to(&mut tree, &layout, 5.0, 5.0);
    let wheel = tree.handle_event(UiEvent::Wheel { delta_y: 40.0 }, &layout);
    assert!(!wheel.consumed, "wheel over empty space is not UI input");
}

#[test]
fn focus_lost_reports_cleared_state() {
    let mut tree = UiTree::new(test_theme());
    let panel = panel(&mut tree, 420.0, 200.0);
    let edit = tree.edit_box(panel, EditBoxData::new(""), NodeProps::new());
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);

    // Nothing to clear yet.
    assert!(!tree.handle_event(UiEvent::FocusLost, &layout).consumed);
    let r = layout.rect(edit);
    move_to(&mut tree, &layout, r.center()[0], r.center()[1]);
    down(&mut tree, &layout);
    up(&mut tree, &layout);
    let lost = tree.handle_event(UiEvent::FocusLost, &layout);
    assert!(lost.consumed, "focused field state was cleared");
    assert_eq!(tree.focused(), None);
    assert!(!tree.focus_holds_capture());
    // A second FocusLost has nothing left to clear.
    assert!(!tree.handle_event(UiEvent::FocusLost, &layout).consumed);
}
