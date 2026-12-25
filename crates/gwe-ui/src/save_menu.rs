//! Save/load menu panel (plan 44D): a retained `gwe-ui` panel listing the save
//! slots of the application with their metadata / preview, the slot actions
//! (Save / Load / Delete) and a delete confirmation state.
//!
//! Pure `gwe-ui` (no platform / game dependency): the application builds the
//! [`SaveMenuModel`] from the live slot list (`save_app::SlotView`) and maps
//! key / pointer input onto [`SaveMenuModel`] navigation and
//! [`UiTree::handle_event`] (buttons, virtual list, focus traversal).
//!
//! Like the dialogue panel ([`crate::dialog`]) all text uses one font size
//! (14 dp) so the shared glyph atlas gains no extra pages; hierarchy comes
//! from weight, colour and layout.

use crate::hud::HintItem;
use crate::style::{Color, TextWrap};
use crate::tree::{AlignItems, Anchor, JustifyContent, NodeId, NodeProps, UiTree};
use crate::units::Dimension;
use crate::widgets::VirtualListData;

/// Height of one slot row in `dp`.
pub const SAVE_ROW_HEIGHT: f32 = 26.0;
/// Width of the save menu panel in `dp`.
pub const SAVE_PANEL_WIDTH: f32 = 860.0;
/// Height of the save menu panel in `dp`.
pub const SAVE_PANEL_HEIGHT: f32 = 600.0;
/// Height of the selected-slot detail / preview box in `dp`.
pub const SAVE_DETAIL_HEIGHT: f32 = 150.0;

const PANEL_BG: Color = Color::from_rgba8(12, 14, 19, 245);
const PANEL_BORDER: Color = Color::from_rgba8(57, 64, 77, 255);
const LIST_BG: Color = Color::from_rgba8(16, 19, 26, 255);
const DETAIL_BG: Color = Color::from_rgba8(20, 24, 33, 255);
const TEXT_COLOR: Color = Color::from_rgba8(230, 234, 240, 255);
const TEXT_MUTED: Color = Color::from_rgba8(148, 156, 170, 255);
const TITLE_COLOR: Color = Color::from_rgba8(224, 192, 96, 255);
const INVALID_COLOR: Color = Color::from_rgba8(196, 112, 112, 255);
const CONFIRM_COLOR: Color = Color::from_rgba8(224, 140, 96, 255);

/// Marker put in front of a slot row whose file could not be parsed.
pub const INVALID_MARK: &str = "[invalid]";
/// Marker of the quick-save slot (`quick`, F5 / F9).
pub const QUICK_MARK: &str = "[quick]";
/// Marker of the autosave slot (`autosave`).
pub const AUTOSAVE_MARK: &str = "[auto]";

/// One row of the save slot list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SaveSlotRow {
    /// Slot name (`quick`, `save1`, ...); empty on a non-actionable row.
    pub slot: String,
    /// One-line label inside the slot list (already formatted by the app).
    pub label: String,
    /// Multi-line preview / metadata of the selected slot.
    pub detail: String,
    /// `true` when the file exists and parsed cleanly.
    pub valid: bool,
    /// `false` for the synthetic "new save" row (nothing to load / delete).
    pub existing: bool,
    /// Slot is the quick-save slot.
    pub is_quick: bool,
    /// Slot is the autosave slot.
    pub is_autosave: bool,
}

impl SaveSlotRow {
    /// Existing, valid slot that can be loaded.
    pub fn can_load(&self) -> bool {
        self.existing && self.valid
    }

    /// Existing slot that can be deleted.
    pub fn can_delete(&self) -> bool {
        self.existing
    }
}

/// Save menu state model.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SaveMenuModel {
    /// Panel title caption.
    pub title: String,
    /// Rows of the slot list (normally the "new save" row first, then slots).
    pub rows: Vec<SaveSlotRow>,
    /// Selected row index (clamped; `0` when empty).
    pub selected: usize,
    /// Vertical scroll offset of the slot list in `dp`.
    pub offset: f32,
    /// Status line under the list (action results / errors).
    pub status: String,
    /// Slot awaiting delete confirmation (`None` = normal browse mode).
    pub confirm_delete: Option<String>,
    /// Key hints shown at the bottom of the panel.
    pub hints: Vec<HintItem>,
}

impl SaveMenuModel {
    /// Default key hints of the save menu.
    pub fn default_hints() -> Vec<HintItem> {
        vec![
            HintItem::new("UP/DOWN", "Select"),
            HintItem::new("ENTER", "Activate"),
            HintItem::new("TAB", "Focus"),
            HintItem::new("ESC", "Close"),
        ]
    }


    /// Selected row (clamped), `None` when the list is empty.
    pub fn selected_row(&self) -> Option<&SaveSlotRow> {
        if self.rows.is_empty() {
            None
        } else {
            self.rows.get(self.selected.min(self.rows.len() - 1))
        }
    }

    /// Title line: caption plus slot count.
    pub fn title_text(&self) -> String {
        let title = if self.title.is_empty() {
            "SAVES"
        } else {
            self.title.as_str()
        };
        let slots = self.rows.iter().filter(|row| row.existing).count();
        format!("{title} ({slots})")
    }

    /// Row labels for the virtual list (with quick / auto / invalid markers).
    pub fn labels(&self) -> Vec<String> {
        self.rows.iter().map(Self::row_label).collect()
    }

    /// Text of the selected-slot detail box.
    pub fn detail_text(&self) -> String {
        if let Some(slot) = &self.confirm_delete {
            return format!(
                "Delete save slot '{slot}'?\n\nThis removes {slot}.gwesave from appdata/saves and cannot be undone.\nPress Delete / Enter to confirm, Escape to cancel."
            );
        }
        match self.selected_row() {
            Some(row) if !row.detail.is_empty() => row.detail.clone(),
            Some(_) => "(no preview)".to_owned(),
            None => "No save slots yet. Select `New save` and press Save to write the current game.".to_owned(),
        }
    }

    /// Colour of the detail box text (confirmation / invalid slot / normal).
    pub fn detail_color(&self) -> Color {
        if self.confirm_delete.is_some() {
            return CONFIRM_COLOR;
        }
        match self.selected_row() {
            Some(row) if row.existing && !row.valid => INVALID_COLOR,
            _ => TEXT_COLOR,
        }
    }

    /// Status line (`status`, or a confirmation note while confirming).
    pub fn status_text(&self) -> String {
        if let Some(slot) = &self.confirm_delete {
            format!("Confirm delete of slot '{slot}'")
        } else {
            self.status.clone()
        }
    }

    /// Label of the Save button.
    pub fn save_label(&self) -> &'static str {
        "Save"
    }

    /// Label of the Load button.
    pub fn load_label(&self) -> &'static str {
        "Load"
    }

    /// Label of the Delete / Confirm button.
    pub fn delete_label(&self) -> &'static str {
        if self.confirm_delete.is_some() {
            "Confirm"
        } else {
            "Delete"
        }
    }

    /// Label of the Close / Cancel button.
    pub fn close_label(&self) -> &'static str {
        if self.confirm_delete.is_some() {
            "Cancel"
        } else {
            "Close"
        }
    }

    /// Moves the selection by `delta` rows inside `0..rows.len()` (no wrap).
    pub fn move_selection(&mut self, delta: i32) -> bool {
        let len = self.rows.len();
        if len == 0 {
            return false;
        }
        let current = self.selected.min(len - 1) as i32;
        let next = (current + delta).clamp(0, len as i32 - 1) as usize;
        if next == self.selected {
            return false;
        }
        self.selected = next;
        true
    }

    /// Selects row `index` (clamped); returns `true` when the selection moved.
    pub fn select(&mut self, index: usize) -> bool {
        if self.rows.is_empty() {
            return false;
        }
        let clamped = index.min(self.rows.len() - 1);
        if clamped == self.selected {
            return false;
        }
        self.selected = clamped;
        true
    }

    /// Colour of a list row label is drawn by the virtual list, so the
    /// invalid marker lives in the label text ([`INVALID_MARK`]).
    pub fn row_label(row: &SaveSlotRow) -> String {
        let mut out = String::with_capacity(row.label.len() + 16);
        out.push_str("  ");
        if row.is_quick {
            out.push_str(QUICK_MARK);
            out.push(' ');
        }
        if row.is_autosave {
            out.push_str(AUTOSAVE_MARK);
            out.push(' ');
        }
        if row.existing && !row.valid {
            out.push_str(INVALID_MARK);
            out.push(' ');
        }
        out.push_str(&row.label);
        out
    }
}

/// Node ids created by [`build_save_menu`].
#[derive(Clone, Debug, PartialEq)]
pub struct SaveMenuNodes {
    pub panel: NodeId,
    pub title: NodeId,
    pub list: NodeId,
    pub detail: NodeId,
    pub status: NodeId,
    pub save_button: NodeId,
    pub load_button: NodeId,
    pub delete_button: NodeId,
    pub close_button: NodeId,
    pub hint_nodes: Vec<NodeId>,
}

/// Builds the save menu panel into `parent` (normally `tree.root()`); the panel
/// is centred on the viewport and drawn above the HUD / Lua screen.
pub fn build_save_menu(tree: &mut UiTree, parent: NodeId, model: &SaveMenuModel) -> SaveMenuNodes {
    let panel = tree.view(
        parent,
        NodeProps::new()
            .anchor(Anchor::center())
            .size(Dimension::dp(SAVE_PANEL_WIDTH), Dimension::dp(SAVE_PANEL_HEIGHT))
            .column()
            .gap(10.0)
            .padding(16.0)
            .background(PANEL_BG)
            .border(PANEL_BORDER, 1.0)
            .radius(8.0),
    );

    // ---- header ---------------------------------------------------------
    let header = tree.view(
        panel,
        NodeProps::new()
            .row()
            .gap(12.0)
            .align_items(AlignItems::Center)
            .height(Dimension::dp(28.0))
            .shrink(0.0),
    );
    let title = tree.text(
        header,
        model.title_text(),
        NodeProps::new()
            .grow(1.0)
            .font_size(14.0)
            .font_weight(700)
            .text_color(TITLE_COLOR)
            .ellipsis(true)
            .max_lines(1)
            .text_wrap(TextWrap::NoWrap),
    );

    // ---- slot list ------------------------------------------------------
    let labels = model.labels();
    let selected = if labels.is_empty() {
        None
    } else {
        Some(model.selected.min(labels.len() - 1) as u32)
    };
    let list_data = VirtualListData::new(labels, SAVE_ROW_HEIGHT)
        .selected(selected)
        .offset(model.offset)
        .overscan(2)
        .font_size(14.0);
    let list = tree.virtual_list(
        panel,
        list_data,
        NodeProps::new()
            .grow(1.0)
            .width(Dimension::pct(100.0))
            .min_height(Dimension::dp(160.0))
            .background(LIST_BG)
            .border(PANEL_BORDER, 1.0)
            .radius(4.0),
    );

    // ---- selected slot preview / metadata -------------------------------
    let detail = tree.text(
        panel,
        model.detail_text(),
        NodeProps::new()
            .width(Dimension::pct(100.0))
            .height(Dimension::dp(SAVE_DETAIL_HEIGHT))
            .shrink(0.0)
            .font_size(14.0)
            .text_color(model.detail_color())
            .text_wrap(TextWrap::Wrap)
            .padding(10.0)
            .background(DETAIL_BG)
            .border(PANEL_BORDER, 1.0)
            .radius(4.0),
    );

    // ---- status line ----------------------------------------------------
    let status_text = model.status_text();
    let status = tree.text(
        panel,
        if status_text.is_empty() {
            " ".to_owned()
        } else {
            status_text
        },
        NodeProps::new()
            .width(Dimension::pct(100.0))
            .height(Dimension::dp(18.0))
            .shrink(0.0)
            .font_size(14.0)
            .text_color(TEXT_MUTED)
            .ellipsis(true)
            .max_lines(1)
            .text_wrap(TextWrap::NoWrap),
    );

    // ---- action buttons -------------------------------------------------
    let buttons = tree.view(
        panel,
        NodeProps::new()
            .row()
            .gap(10.0)
            .align_items(AlignItems::Center)
            .justify_content(JustifyContent::End)
            .height(Dimension::dp(34.0))
            .shrink(0.0),
    );
    let save_button = tree.button(
        buttons,
        model.save_label(),
        NodeProps::new()
            .size(Dimension::dp(110.0), Dimension::dp(32.0))
            .font_size(14.0),
    );
    let load_button = tree.button(
        buttons,
        model.load_label(),
        NodeProps::new()
            .size(Dimension::dp(110.0), Dimension::dp(32.0))
            .font_size(14.0),
    );
    let delete_button = tree.button(
        buttons,
        model.delete_label(),
        NodeProps::new()
            .size(Dimension::dp(120.0), Dimension::dp(32.0))
            .font_size(14.0),
    );
    let close_button = tree.button(
        buttons,
        model.close_label(),
        NodeProps::new()
            .size(Dimension::dp(110.0), Dimension::dp(32.0))
            .font_size(14.0),
    );

    // ---- key hints ------------------------------------------------------
    let mut hint_nodes = Vec::new();
    if !model.hints.is_empty() {
        let hints = tree.view(
            panel,
            NodeProps::new()
                .row()
                .gap(14.0)
                .align_items(AlignItems::Center)
                .height(Dimension::dp(18.0))
                .shrink(0.0),
        );
        for hint in &model.hints {
            hint_nodes.push(tree.text(
                hints,
                hint.caption(),
                NodeProps::new()
                    .font_size(14.0)
                    .text_color(TEXT_MUTED)
                    .text_wrap(TextWrap::NoWrap),
            ));
        }
    }

    SaveMenuNodes {
        panel,
        title,
        list,
        detail,
        status,
        save_button,
        load_button,
        delete_button,
        close_button,
        hint_nodes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(slot: &str, existing: bool, valid: bool) -> SaveSlotRow {
        SaveSlotRow {
            slot: slot.to_owned(),
            label: format!("{slot} | factory | tick 120 | 4.4 KB"),
            detail: format!("level 'factory' tick 120 ({slot})"),
            valid,
            existing,
            is_quick: slot == "quick",
            is_autosave: slot == "autosave",
        }
    }

    #[test]
    fn labels_mark_quick_auto_and_invalid_slots() {
        let mut m = SaveMenuModel {
            title: "SAVES".to_owned(),
            ..SaveMenuModel::default()
        };
        m.rows.push(SaveSlotRow {
            slot: "save1".to_owned(),
            label: "New save: save1".to_owned(),
            detail: "new".to_owned(),
            ..SaveSlotRow::default()
        });
        m.rows.push(row("quick", true, true));
        m.rows.push(row("autosave", true, true));
        m.rows.push(row("broken", true, false));
        let labels = m.labels();
        assert_eq!(labels[0], "  New save: save1");
        assert_eq!(labels[1], "  [quick] quick | factory | tick 120 | 4.4 KB");
        assert_eq!(labels[2], "  [auto] autosave | factory | tick 120 | 4.4 KB");
        assert_eq!(
            labels[3],
            "  [invalid] broken | factory | tick 120 | 4.4 KB"
        );
        assert!(m.rows[1].can_load() && m.rows[1].can_delete());
        assert!(!m.rows[0].can_load() && !m.rows[0].can_delete());
        assert!(!m.rows[3].can_load() && m.rows[3].can_delete());
        assert_eq!(m.title_text(), "SAVES (3)");
    }

    #[test]
    fn selection_moves_clamped_and_detail_follows() {
        let mut m = SaveMenuModel {
            rows: vec![
                SaveSlotRow {
                    slot: "save1".to_owned(),
                    label: "New save: save1".to_owned(),
                    detail: "new slot".to_owned(),
                    ..SaveSlotRow::default()
                },
                row("quick", true, true),
            ],
            hints: SaveMenuModel::default_hints(),
            ..SaveMenuModel::default()
        };
        assert_eq!(m.detail_text(), "new slot");
        assert!(m.move_selection(1));
        assert_eq!(m.selected, 1);
        assert!(!m.move_selection(1), "clamped at the end");
        assert_eq!(m.detail_text(), "level 'factory' tick 120 (quick)");
        assert!(m.move_selection(-1));
        assert!(!m.move_selection(-1), "clamped at the start");
        assert!(m.select(1));
        assert!(!m.select(1));
        assert!(!m.select(99), "clamped to the already-selected last row");
        assert_eq!(m.selected, 1);
        assert!(m.select(0));
        assert!(m.select(99), "clamped from row 0 to the last row");
        assert_eq!(m.selected, 1);
        // Delete confirmation replaces the detail text and button labels.
        m.confirm_delete = Some("quick".to_owned());
        assert!(m.detail_text().contains("Delete save slot 'quick'?"));
        assert_eq!(m.delete_label(), "Confirm");
        assert_eq!(m.close_label(), "Cancel");
        assert_eq!(m.status_text(), "Confirm delete of slot 'quick'");
        assert_eq!(m.detail_color(), CONFIRM_COLOR);
        // Empty model explains how to create the first save.
        let mut empty = SaveMenuModel::default();
        assert!(empty.detail_text().contains("No save slots yet"));
        assert_eq!(empty.selected_row(), None);
        assert!(!empty.move_selection(1));
        assert!(!empty.select(0));
        assert_eq!(empty.title_text(), "SAVES (0)");
    }

    #[test]
    fn invalid_selected_row_uses_the_error_colour() {
        let mut m = SaveMenuModel {
            rows: vec![row("broken", true, false)],
            ..SaveMenuModel::default()
        };
        assert_eq!(m.detail_color(), INVALID_COLOR);
        m.confirm_delete = Some("broken".to_owned());
        assert_eq!(m.detail_color(), CONFIRM_COLOR);
        m.confirm_delete = None;
        m.rows[0].valid = true;
        assert_eq!(m.detail_color(), TEXT_COLOR);
    }
}
