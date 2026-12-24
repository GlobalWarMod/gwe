//! Integration tests for the wave-19 HUD / inventory widgets (`gwe_ui::hud`):
//! layout geometry, hit-testing (clicks / wheel / keyboard), and drawn
//! vertices/clips/text batches. Uses the built-in `DroidSans.ttf` fixture.

use gwe_ui::hud::{
    build_hud, build_inventory, format_money, HintItem, HudModel, InventoryModel, InventoryRow,
    INVENTORY_ROW_HEIGHT,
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

fn approx(a: f32, b: f32, eps: f32) -> bool {
    (a - b).abs() <= eps
}

fn sample_hud() -> HudModel {
    HudModel {
        hp: 25.0,
        max_hp: 100.0,
        stamina: 50.0,
        max_stamina: 100.0,
        ammo: 8,
        max_ammo: 30,
        money: 12345,
        damage_flash: 0.0,
        popups: vec!["-20 HP".to_owned(), "+ bread x2".to_owned()],
        hints: vec![
            HintItem::new("TAB", "Inventory"),
            HintItem::new("ENTER", "Use"),
        ],
        crosshair: true,
    }
}

fn sample_inventory(n: usize, selected: usize) -> InventoryModel {
    let mut model = InventoryModel {
        title: "INVENTORY".to_owned(),
        selected,
        money: 12345,
        total_weight: 4.2,
        max_weight: 50.0,
        status: "Selected: medkit".to_owned(),
        hints: vec![
            HintItem::new("UP/DOWN", "Select"),
            HintItem::new("ENTER", "Use"),
            HintItem::new("TAB", "Close"),
        ],
        ..InventoryModel::default()
    };
    for i in 0..n {
        model.rows.push(
            InventoryRow::new(format!("item_{i}"), format!("Item {i}"), (i as u32 % 3) + 1)
                .weight(0.5 * (i as f32 + 1.0))
                .kind(["weapon", "ammo", "outfit", "item"][i % 4])
                .equipped(i == 0),
        );
    }
    model
}

fn assert_clips_valid(list: &UiDrawList) {
    let mut prev_end = 0u32;
    for c in &list.clips {
        assert!(c.index_range.start < c.index_range.end, "empty clip range");
        assert!(
            c.index_range.start >= prev_end,
            "clip ranges not ascending: {:?} after {}",
            c.index_range,
            prev_end
        );
        assert_eq!(c.index_range.start % 3, 0, "clip start not aligned");
        assert_eq!(c.index_range.end % 3, 0, "clip end not aligned");
        assert!(c.index_range.end <= list.indices.len() as u32);
        assert!(c.rect.w > 0.0 && c.rect.h > 0.0);
        prev_end = c.index_range.end;
    }
}

#[test]
fn hud_layout_matches_anchors_and_draws_vertices() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let nodes = build_hud(&mut tree, root, &sample_hud());
    assert!(nodes.damage_flash.is_none(), "no flash at rest");
    assert_eq!(nodes.crosshair.len(), 3);
    assert_eq!(nodes.popup_nodes.len(), 2);
    assert!(nodes.hint_bar.is_some());
    assert_eq!(nodes.hint_nodes.len(), 2);

    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine.layout(&tree, &mut shaper, VIEWPORT, 1.0).clone();

    // HP bar top-left at (24, 22), 280x24; fill = 274 * 0.25.
    let bar = layout.rect(nodes.hp_bar);
    assert!(approx(bar.x, 24.0, 0.01) && approx(bar.y, 22.0, 0.01), "{bar:?}");
    assert!(approx(bar.w, 280.0, 0.01) && approx(bar.h, 24.0, 0.01), "{bar:?}");
    let fill = layout.rect(nodes.hp_fill);
    assert!(approx(fill.x, 27.0, 0.01) && approx(fill.y, 25.0, 0.01), "{fill:?}");
    assert!(approx(fill.w, 274.0 * 0.25, 1.0), "{fill:?}");
    assert!(approx(fill.h, 18.0, 0.01));
    // HP text sits inside the bar.
    let hp_text = layout.rect(nodes.hp_text);
    assert!(hp_text.w > 0.0 && hp_text.h > 0.0, "hp text has size: {hp_text:?}");
    assert!(hp_text.x >= bar.x && hp_text.y >= bar.y);
    assert!(hp_text.y + hp_text.h <= bar.bottom() + 0.01);

    // Stamina bar at (24, 52), 220x10; fill = 216 * 0.5.
    let sbar = layout.rect(nodes.stamina_bar);
    assert!(approx(sbar.x, 24.0, 0.01) && approx(sbar.y, 52.0, 0.01));
    let sfill = layout.rect(nodes.stamina_fill);
    assert!(approx(sfill.w, 216.0 * 0.5, 1.0), "{sfill:?}");

    // Ammo panel anchored bottom-right with a 24 dp margin.
    let panel = layout.rect(nodes.ammo_panel);
    assert!(approx(panel.right(), VIEWPORT[0] - 24.0, 0.01), "{panel:?}");
    assert!(approx(panel.bottom(), VIEWPORT[1] - 24.0, 0.01), "{panel:?}");
    let ammo = layout.rect(nodes.ammo_text);
    let money = layout.rect(nodes.money_text);
    assert!(ammo.w > 0.0 && money.w > 0.0);
    assert!(ammo.x >= panel.x && ammo.x < money.x, "ammo left of money");
    assert!(money.right() <= panel.right() + 0.01);

    // Crosshair dot is centred in the viewport.
    let dot = layout.rect(nodes.crosshair[0]);
    assert!(approx(dot.x + dot.w * 0.5, VIEWPORT[0] * 0.5, 0.01));
    assert!(approx(dot.y + dot.h * 0.5, VIEWPORT[1] * 0.5, 0.01));

    // Hint bar sits at the bottom centre inside the viewport.
    let hint_bar = layout.rect(nodes.hint_bar.unwrap());
    assert!(hint_bar.w > 0.0 && hint_bar.h > 0.0);
    assert!(hint_bar.x >= 0.0 && hint_bar.right() <= VIEWPORT[0] + 0.01);
    assert!(hint_bar.bottom() <= VIEWPORT[1] - 10.0, "{hint_bar:?}");
    for id in &nodes.hint_nodes {
        let r = layout.rect(*id);
        assert!(r.w > 0.0 && r.h > 0.0, "hint text measured: {r:?}");
    }

    // HUD never intercepts the pointer: hit tests pass through.
    assert_eq!(tree.hit_test(&layout, [bar.x + 5.0, bar.y + 5.0]), None);
    assert_eq!(tree.hit_test(&layout, [panel.x + 5.0, panel.y + 5.0]), None);

    // Draw list: solid + text geometry, no warnings, valid batches.
    let draw = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(draw.vertices.len() > 20, "vertices {}", draw.vertices.len());
    assert_eq!(draw.indices.len() % 3, 0);
    assert!(!draw.texture_batches.is_empty(), "solid batches expected");
    assert!(!draw.text_batches.is_empty(), "text batches expected");
    assert!(draw.glyph_quads > 0, "glyphs shaped");
    assert!(draw.warnings.is_empty(), "warnings: {:?}", draw.warnings);
    // Every index is inside the vertex buffer.
    let vcount = draw.vertices.len() as u32;
    assert!(draw.indices.iter().all(|&i| i < vcount));
    // The solid `__white` batch is present; SDF/solid modes stay within the
    // known constant set.
    assert!(draw
        .texture_batches
        .iter()
        .any(|b| b.texture == gwe_ui::draw::SOLID_TEXTURE));
}

#[test]
fn hud_flash_ratio_width_and_popup_limit() {
    // Damage flash overlay covers the full viewport.
    let model = HudModel {
        damage_flash: 0.6,
        popups: (0..7).map(|i| format!("popup {i}")).collect(),
        ..sample_hud()
    };
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let nodes = build_hud(&mut tree, root, &model);
    let flash = nodes.damage_flash.expect("flash node");
    assert_eq!(nodes.popup_nodes.len(), 4, "popups clipped to MAX_POPUPS");
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine.layout(&tree, &mut shaper, VIEWPORT, 1.0).clone();
    let fr = layout.rect(flash);
    assert!(approx(fr.x, 0.0, 0.01) && approx(fr.y, 0.0, 0.01), "{fr:?}");
    assert!(approx(fr.w, VIEWPORT[0], 0.01) && approx(fr.h, VIEWPORT[1], 0.01));

    // Fill width follows the HP ratio; empty crosshair when disabled.
    for (hp, expected) in [(100.0, 274.0), (50.0, 137.0), (0.0, 2.0)] {
        let mut tree = UiTree::new(test_theme());
        let root = tree.root();
        let nodes = build_hud(
            &mut tree,
            root,
            &HudModel {
                hp,
                crosshair: false,
                ..sample_hud()
            },
        );
        assert!(nodes.crosshair.is_empty());
        let mut engine = LayoutEngine::new();
        let layout = engine.layout(&tree, &mut shaper, VIEWPORT, 1.0).clone();
        let w = layout.rect(nodes.hp_fill).w;
        assert!(approx(w, expected, 1.0), "hp {hp}: fill width {w}");
    }
}

#[test]
fn inventory_panel_layout_click_wheel_and_keys() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let model = sample_inventory(14, 2);
    let nodes = build_inventory(&mut tree, root, &model);

    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine.layout(&tree, &mut shaper, VIEWPORT, 1.0).clone();

    // Centred 640x440 panel.
    let panel = layout.rect(nodes.panel);
    assert!(approx(panel.w, 640.0, 0.01) && approx(panel.h, 440.0, 0.01), "{panel:?}");
    assert!(approx(panel.x, (VIEWPORT[0] - 640.0) * 0.5, 0.01), "{panel:?}");
    assert!(approx(panel.y, (VIEWPORT[1] - 440.0) * 0.5, 0.01), "{panel:?}");

    // Virtual list fills the middle of the panel.
    let list = layout.rect(nodes.list);
    assert!(list.w > 400.0 && list.h >= 160.0, "{list:?}");
    assert!(list.x >= panel.x && list.right() <= panel.right() + 0.01);
    assert!(list.y > layout.rect(nodes.title).y);
    // Buttons inside the panel.
    let use_btn = layout.rect(nodes.use_button);
    let close_btn = layout.rect(nodes.close_button);
    assert!(use_btn.w > 40.0 && use_btn.h > 20.0, "{use_btn:?}");
    assert!(close_btn.right() <= panel.right() + 0.01);
    assert!(use_btn.right() <= close_btn.x, "Use left of Close");
    assert!(layout.rect(nodes.detail).w > 0.0);
    assert_eq!(nodes.hint_nodes.len(), 3);

    // Hit test: row 3 of the virtual list is the list node itself.
    let row_y = list.y + 3.5 * INVENTORY_ROW_HEIGHT - 0.0;
    let row_x = list.x + 40.0;
    assert_eq!(tree.hit_test(&layout, [row_x, row_y]), Some(nodes.list));
    tree.handle_event(UiEvent::PointerMove { x: row_x, y: row_y }, &layout);
    tree.handle_event(
        UiEvent::PointerDown {
            button: PointerButton::Left,
        },
        &layout,
    );
    let actions = tree.take_actions();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, UiAction::RowClicked(id, 3) if *id == nodes.list)),
        "click on row 3: {actions:?}"
    );
    tree.handle_event(
        UiEvent::PointerUp {
            button: PointerButton::Left,
        },
        &layout,
    );
    let _ = tree.take_actions();

    // Keyboard Down on the focused list moves the selection.
    tree.handle_event(
        UiEvent::Key {
            key: UiKey::Down,
            pressed: true,
        },
        &layout,
    );
    let actions = tree.take_actions();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, UiAction::RowClicked(id, 4) if *id == nodes.list)),
        "Down from row 3: {actions:?}"
    );
    assert_eq!(tree.list_selected(nodes.list), Some(4));

    // Wheel scrolls the list.
    tree.handle_event(UiEvent::Wheel { delta_y: 84.0 }, &layout);
    let offset = tree.scroll_offset(nodes.list).unwrap_or(0.0);
    assert!(offset > 0.0, "wheel scrolled the list: {offset}");
    tree.take_actions();

    // Buttons emit Click actions.
    for (id, what) in [(nodes.use_button, "Use"), (nodes.close_button, "Close")] {
        let r = layout.rect(id);
        let (cx, cy) = (r.x + r.w * 0.5, r.y + r.h * 0.5);
        tree.handle_event(UiEvent::PointerMove { x: cx, y: cy }, &layout);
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
                .any(|a| matches!(a, UiAction::Click(node) if *node == id)),
            "{what} click: {actions:?}"
        );
    }

    // Draw list: rows clipped to the list rect, text glyphs shaped.
    let draw = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(draw.vertices.len() > 50, "vertices {}", draw.vertices.len());
    assert!(draw.glyph_quads > 0, "glyphs shaped");
    assert!(!draw.clips.is_empty(), "virtual list clips rows");
    assert_clips_valid(&draw);
    assert!(
        draw.clips.iter().any(|c| approx(c.rect.x, list.x, 0.5)
            && approx(c.rect.y, list.y, 0.5)
            && approx(c.rect.w, list.w, 0.5)),
        "clip rect matches the list: {:?} vs {list:?}",
        draw.clips.iter().map(|c| c.rect).collect::<Vec<_>>()
    );
    assert!(draw.warnings.is_empty(), "warnings: {:?}", draw.warnings);
    let vcount = draw.vertices.len() as u32;
    assert!(draw.indices.iter().all(|&i| i < vcount));
}

#[test]
fn inventory_and_hud_compose_into_one_frame() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let hud = build_hud(&mut tree, root, &sample_hud());
    let inv = build_inventory(&mut tree, root, &sample_inventory(10, 0));
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine.layout(&tree, &mut shaper, VIEWPORT, 1.0).clone();
    // Inventory panel is centred, HUD bars stay top-left: no overlap.
    let panel = layout.rect(inv.panel);
    let bar = layout.rect(hud.hp_bar);
    assert!(panel.y > bar.bottom(), "panel {} below hp bar {}", panel.y, bar.bottom());
    // A click inside the inventory panel hits a panel node (never the HUD),
    // and the HUD bar area itself passes the pointer through untouched.
    let (cx, cy) = (panel.x + 20.0, panel.y + 20.0);
    let hit = tree.hit_test(&layout, [cx, cy]);
    assert!(hit.is_some() && hit != Some(hud.hp_bar), "panel hit: {hit:?}");
    assert_eq!(
        tree.hit_test(&layout, [bar.x + 4.0, bar.y + 4.0]),
        None,
        "HUD area passes pointer through"
    );
    // The combined draw list stays structurally valid.
    let draw = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(draw.glyph_quads > 0);
    assert_clips_valid(&draw);
    assert_eq!(draw.indices.len() % 3, 0);
    assert!(draw.warnings.is_empty(), "warnings: {:?}", draw.warnings);
}

#[test]
fn empty_inventory_builds_without_rows() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let model = InventoryModel {
        title: "INVENTORY".to_owned(),
        money: 0,
        ..InventoryModel::default()
    };
    let nodes = build_inventory(&mut tree, root, &model);
    assert!(nodes.hint_nodes.is_empty());
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine.layout(&tree, &mut shaper, VIEWPORT, 1.0).clone();
    let panel = layout.rect(nodes.panel);
    assert!(panel.w > 0.0 && panel.h > 0.0);
    // No rows: the list rect still exists and hit-tests to itself.
    let list = layout.rect(nodes.list);
    assert!(list.w > 0.0 && list.h > 0.0);
    assert_eq!(
        tree.hit_test(&layout, [list.x + 10.0, list.y + 10.0]),
        Some(nodes.list)
    );
    let draw = UiDrawList::build(&tree, &layout, &mut shaper);
    assert!(draw.vertices.len() > 4);
    assert_eq!(model.detail_text(), "Inventory is empty");
    assert_eq!(format_money(model.money), "0");
}
