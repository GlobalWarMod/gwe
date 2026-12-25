//! Layout / geometry / widget tests of the save menu panel (`gwe-ui::save_menu`).
//! Uses the built-in `DroidSans.ttf` fixture only (no GPU, no app state).

use gwe_ui::save_menu::{
    build_save_menu, SaveMenuModel, SaveSlotRow, INVALID_MARK, SAVE_DETAIL_HEIGHT,
    SAVE_PANEL_HEIGHT, SAVE_PANEL_WIDTH, SAVE_ROW_HEIGHT,
};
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

fn model() -> SaveMenuModel {
    SaveMenuModel {
        title: "SAVES".to_owned(),
        rows: vec![
            SaveSlotRow {
                slot: "save1".to_owned(),
                label: "New save: save1".to_owned(),
                detail: "Press Save to write the current game to slot 'save1'.".to_owned(),
                ..SaveSlotRow::default()
            },
            SaveSlotRow {
                slot: "quick".to_owned(),
                label: "quick | level 'factory' | tick 120 | 2.0 s | 4425 B".to_owned(),
                detail: "level 'factory' | tick 120\nactor: HP 100/100 ST 100/100 AMMO 8/30 | money 500".to_owned(),
                valid: true,
                existing: true,
                is_quick: true,
                is_autosave: false,
            },
            SaveSlotRow {
                slot: "broken".to_owned(),
                label: "broken | invalid save".to_owned(),
                detail: "invalid: checksum mismatch".to_owned(),
                valid: false,
                existing: true,
                is_quick: false,
                is_autosave: false,
            },
        ],
        selected: 1,
        offset: 0.0,
        status: "Selected quick".to_owned(),
        confirm_delete: None,
        hints: SaveMenuModel::default_hints(),
    }
}

fn build() -> (UiTree, LayoutEngine, TextShaper, gwe_ui::SaveMenuNodes, UiLayout) {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let m = model();
    let nodes = build_save_menu(&mut tree, root, &m);
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine.layout(&tree, &mut shaper, VIEWPORT, 1.0).clone();
    (tree, engine, shaper, nodes, layout)
}

#[test]
fn panel_is_centred_and_fits_the_viewport() {
    let (_tree, _engine, _shaper, nodes, layout) = build();
    let panel = layout.rect(nodes.panel);
    assert!(
        (panel.x - (VIEWPORT[0] - SAVE_PANEL_WIDTH) * 0.5).abs() <= 1.0,
        "panel x {} (w {})",
        panel.x,
        panel.w
    );
    assert!(
        (panel.y - (VIEWPORT[1] - SAVE_PANEL_HEIGHT) * 0.5).abs() <= 1.0,
        "panel y {} (h {})",
        panel.y,
        panel.h
    );
    assert!((panel.w - SAVE_PANEL_WIDTH).abs() <= 1.0);
    assert!((panel.h - SAVE_PANEL_HEIGHT).abs() <= 1.0);
    // Every child stays inside the panel and has a positive rect.
    for id in [
        nodes.title,
        nodes.list,
        nodes.detail,
        nodes.status,
        nodes.save_button,
        nodes.load_button,
        nodes.delete_button,
        nodes.close_button,
    ] {
        let r = layout.rect(id);
        assert!(r.w > 0.0 && r.h > 0.0, "empty rect {r:?}");
        assert!(
            r.x >= panel.x - 0.5 && r.right() <= panel.right() + 0.5,
            "child {r:?} outside panel {panel:?}"
        );
        assert!(
            r.y >= panel.y - 0.5 && r.bottom() <= panel.bottom() + 0.5,
            "child {r:?} outside panel {panel:?}"
        );
    }
    // The detail box honours its configured height and the list fills the
    // space between the header and the detail box.
    let detail = layout.rect(nodes.detail);
    assert!((detail.h - SAVE_DETAIL_HEIGHT).abs() <= 1.0, "detail h {}", detail.h);
    let list = layout.rect(nodes.list);
    let title = layout.rect(nodes.title);
    assert!(list.y > title.y && list.bottom() <= detail.y + 0.5);
    assert!(list.h > SAVE_ROW_HEIGHT * 2.0, "list h {}", list.h);
    // Buttons sit on one row in Save / Load / Delete / Close order.
    let save = layout.rect(nodes.save_button);
    let load = layout.rect(nodes.load_button);
    let del = layout.rect(nodes.delete_button);
    let close = layout.rect(nodes.close_button);
    assert!(save.right() <= load.x + 0.5);
    assert!(load.right() <= del.x + 0.5);
    assert!(del.right() <= close.x + 0.5);
    assert!((save.y - close.y).abs() <= 0.5, "buttons share a row");
    assert!(!nodes.hint_nodes.is_empty());
}

#[test]
fn draw_list_has_geometry_and_text_glyphs() {
    let (tree, _engine, mut shaper, _nodes, layout) = build();
    let mut draw = UiDrawList::new();
    draw.build_into(&tree, &layout, &mut shaper);
    assert!(!draw.vertices.is_empty());
    assert!(draw.glyph_quads > 0, "panel text shaped");
    assert_eq!(draw.indices.len() % 3, 0);
    let vcount = draw.vertices.len() as u32;
    assert!(draw.indices.iter().all(|&i| i < vcount));
}

#[test]
fn buttons_emit_clicks_and_row_click_hits_the_list() {
    let (mut tree, _engine, _shaper, nodes, layout) = build();
    let click = |tree: &mut UiTree, id: NodeId| {
        let r = layout.rect(id);
        let x = r.x + r.w * 0.5;
        let y = r.y + r.h * 0.5;
        tree.handle_event(UiEvent::PointerMove { x, y }, &layout);
        tree.handle_event(
            UiEvent::PointerDown {
                button: PointerButton::Left,
            },
            &layout,
        );
        tree.handle_event(
            UiEvent::PointerUp {
                button: PointerButton::Left,
            },
            &layout,
        );
        tree.take_actions()
    };
    for id in [
        nodes.save_button,
        nodes.load_button,
        nodes.delete_button,
        nodes.close_button,
    ] {
        let actions = click(&mut tree, id);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, UiAction::Click(clicked) if *clicked == id)),
            "button {id:?} click not emitted: {actions:?}"
        );
    }
    // The list emits RowClicked with the clicked row index.
    let list = layout.rect(nodes.list);
    let x = list.x + 40.0;
    let y = list.y + SAVE_ROW_HEIGHT * 1.5;
    tree.handle_event(UiEvent::PointerMove { x, y }, &layout);
    tree.handle_event(
        UiEvent::PointerDown {
            button: PointerButton::Left,
        },
        &layout,
    );
    tree.handle_event(
        UiEvent::PointerUp {
            button: PointerButton::Left,
        },
        &layout,
    );
    let actions = tree.take_actions();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, UiAction::RowClicked(id, row) if *id == nodes.list && *row == 1)),
        "row 1 click: {actions:?}"
    );
}

#[test]
fn labels_include_markers_and_confirm_mode_relabels_buttons() {
    let m = model();
    let labels = m.labels();
    assert_eq!(labels[0], "  New save: save1");
    assert!(labels[1].starts_with("  [quick] quick"));
    assert!(labels[2].starts_with(&format!("  {INVALID_MARK} broken")));
    let mut confirm = model();
    confirm.confirm_delete = Some("quick".to_owned());
    assert!(confirm.detail_text().contains("Delete save slot 'quick'?"));
    assert_eq!(confirm.delete_label(), "Confirm");
    assert_eq!(confirm.close_label(), "Cancel");
    assert_eq!(confirm.save_label(), "Save");
    // The confirmation build still lays out and draws.
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let nodes = build_save_menu(&mut tree, root, &confirm);
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine.layout(&tree, &mut shaper, VIEWPORT, 1.0).clone();
    let mut draw = UiDrawList::new();
    draw.build_into(&tree, &layout, &mut shaper);
    assert!(!draw.vertices.is_empty());
    assert!(layout.rect(nodes.detail).h > 10.0);
}
