//! Dialog panel widgets (wave 19D): the X-Ray dialogue screen on `gwe-ui`.
//!
//! [`build_dialog`] builds one retained-layout panel on [`UiTree`] with the
//! existing widget primitives (`view` / `text` / `virtual_list`):
//!
//! * title bar — the dialog caption (or dialog id) and the current phrase id;
//! * the current phrase text (multi-line, wrapped);
//! * the reply list — one row per `<next>` of the current phrase: available
//!   replies in plain text, locked ones marked `[locked: <condition>]`; the
//!   selected row is highlighted by the virtual list, a row click emits
//!   [`UiAction::RowClicked`](crate::widgets::UiAction::RowClicked);
//! * the detail line of the selected reply (its text or the reason it is
//!   locked);
//! * `Choose` / `Close` buttons and the key-hint row.
//!
//! Everything here is plain `gwe-ui` (no platform/game dependency): the
//! application (`gwe-app`) feeds the POD model ([`DialogModel`]) from the
//! live dialog state of `gwe-lua-api` (`SharedDialogs`) and maps key / pointer
//! input onto [`DialogNav`] and [`UiTree::handle_event`].
//!
//! Like the HUD ([`crate::hud`]) all text uses one font size (14 dp) so the
//! shared glyph atlas gains no extra pages; hierarchy comes from weight,
//! colour and layout.

use crate::hud::HintItem;
use crate::style::{Color, TextWrap};
use crate::tree::{AlignItems, Anchor, JustifyContent, NodeId, NodeProps, UiTree};
use crate::units::Dimension;
use crate::widgets::VirtualListData;

/// Height of one reply row in `dp`.
pub const DIALOG_ROW_HEIGHT: f32 = 28.0;
/// Width of the dialog panel in `dp`.
pub const DIALOG_PANEL_WIDTH: f32 = 820.0;
/// Height of the dialog panel in `dp`.
pub const DIALOG_PANEL_HEIGHT: f32 = 560.0;
/// Height of the phrase text area in `dp`.
pub const DIALOG_PHRASE_HEIGHT: f32 = 120.0;

const PANEL_BG: Color = Color::from_rgba8(12, 14, 19, 245);
const PANEL_BORDER: Color = Color::from_rgba8(57, 64, 77, 255);
const LIST_BG: Color = Color::from_rgba8(16, 19, 26, 255);
const PHRASE_BG: Color = Color::from_rgba8(20, 24, 33, 255);
const TEXT_COLOR: Color = Color::from_rgba8(230, 234, 240, 255);
const TEXT_MUTED: Color = Color::from_rgba8(148, 156, 170, 255);
const TITLE_COLOR: Color = Color::from_rgba8(224, 192, 96, 255);
const LOCK_COLOR: Color = Color::from_rgba8(196, 112, 112, 255);

/// Marker put in front of a reply that cannot be selected right now.
pub const LOCKED_MARK: &str = "[locked]";

/// One reply row of the dialog panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DialogReplyRow {
    /// 0-based engine reply index (`<next>` order of the current phrase).
    pub index: usize,
    /// Target phrase id (`""` for a cross-dialog jump).
    pub phrase: String,
    /// Display text: already localized by the application.
    pub text: String,
    /// Source text from the dialogue XML (localization key or literal text).
    pub key: String,
    /// `true` when the reply can be selected right now.
    pub available: bool,
    /// Failed condition label (`has_info:x`, `predicate_false:m.f`, ...);
    /// empty when the reply is available.
    pub reason: String,
    /// Target phrase is a dialog finalizer (`<is_final>`).
    pub is_final: bool,
    /// Target phrase is a dummy line (no text, no script text).
    pub is_dummy: bool,
}

impl DialogReplyRow {
    /// Reply of a phrase without text (dummy line).
    pub fn new(index: usize, phrase: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            index,
            phrase: phrase.into(),
            text: text.into(),
            ..Self::default()
        }
    }

    /// Marks the reply as selectable or locked with `reason`.
    pub fn available(mut self, available: bool, reason: impl Into<String>) -> Self {
        self.available = available;
        self.reason = if available { String::new() } else { reason.into() };
        self
    }

    /// Sets the source text of the row.
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = key.into();
        self
    }

    /// Marks the reply as a dialog finalizer.
    pub fn final_phrase(mut self, is_final: bool) -> Self {
        self.is_final = is_final;
        self
    }

    /// Marks the reply as a dummy line.
    pub fn dummy(mut self, is_dummy: bool) -> Self {
        self.is_dummy = is_dummy;
        self
    }

    /// Single-line label of the row inside the reply list.
    ///
    /// Available: `"  <text>"` (a dummy line reads `"(dummy line)"`);
    /// locked: `"  [locked] <text>  - <reason>"`.
    pub fn label(&self) -> String {
        let text = if self.text.is_empty() {
            if self.is_dummy {
                "(dummy line)".to_owned()
            } else {
                self.phrase.clone()
            }
        } else {
            self.text.clone()
        };
        let mut out = String::with_capacity(text.len() + 32);
        out.push_str("  ");
        if !self.available {
            out.push_str(LOCKED_MARK);
            out.push(' ');
        }
        out.push_str(&text.replace('\n', " "));
        if !self.available && !self.reason.is_empty() {
            out.push_str("  - ");
            out.push_str(&self.reason);
        }
        if self.is_final {
            out.push_str("  (final)");
        }
        out
    }
}

/// Dialog panel state model.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DialogModel {
    /// Dialog id shown under the caption.
    pub dialog_id: String,
    /// Dialog caption (`<caption>`), if any.
    pub caption: String,
    /// Current phrase id.
    pub phrase_id: String,
    /// Current phrase text (already localized).
    pub phrase: String,
    /// Reply options of the current phrase in XML order.
    pub replies: Vec<DialogReplyRow>,
    /// Selected row index (clamped to the reply count; `0` when empty).
    pub selected: usize,
    /// Vertical scroll offset of the reply list in `dp`.
    pub offset: f32,
    /// Status line under the list (selection / finish note).
    pub status: String,
    /// The session finished: the reply list is read-only.
    pub finished: bool,
    /// Why the session finished (`no_replies`, `no_available_replies`,
    /// `step_limit`, `jump:<dialog>`).
    pub finish_reason: String,
    /// Key hints shown at the bottom of the panel.
    pub hints: Vec<HintItem>,
}

impl DialogModel {
    /// Default key hints of the dialog panel.
    pub fn default_hints() -> Vec<HintItem> {
        vec![
            HintItem::new("UP/DOWN", "Select"),
            HintItem::new("ENTER", "Choose"),
            HintItem::new("ESC", "Close"),
        ]
    }

    /// Row labels for the virtual list.
    pub fn labels(&self) -> Vec<String> {
        self.replies.iter().map(DialogReplyRow::label).collect()
    }

    /// Selected row (clamped), `None` when the phrase has no replies.
    pub fn selected_row(&self) -> Option<&DialogReplyRow> {
        if self.replies.is_empty() {
            None
        } else {
            self.replies.get(self.selected.min(self.replies.len() - 1))
        }
    }

    /// Title line: the caption (or dialog id) plus the phrase id.
    pub fn title_text(&self) -> String {
        let title = if self.caption.is_empty() {
            self.dialog_id.as_str()
        } else {
            &self.caption
        };
        if self.phrase_id.is_empty() {
            title.to_owned()
        } else {
            format!("{title}  #{}.{}", self.dialog_id, self.phrase_id)
        }
    }

    /// Detail line of the selected reply: its text, or why it is locked.
    pub fn detail_text(&self) -> String {
        match self.selected_row() {
            Some(row) => {
                let text = if row.text.is_empty() {
                    row.phrase.as_str()
                } else {
                    row.text.as_str()
                };
                if row.available {
                    format!("{} -> phrase {}", text.replace('\n', " "), row.phrase)
                } else {
                    format!(
                        "{} - locked: {}",
                        text.replace('\n', " "),
                        if row.reason.is_empty() {
                            "condition not met"
                        } else {
                            row.reason.as_str()
                        }
                    )
                }
            }
            None => {
                if self.finished {
                    format!("Dialog finished ({}).", self.finish_reason)
                } else {
                    "No replies.".to_owned()
                }
            }
        }
    }

    /// Status line (`status`, or a finish note when it is empty).
    pub fn status_text(&self) -> String {
        if !self.status.is_empty() {
            self.status.clone()
        } else if self.finished {
            format!("Finished: {}", self.finish_reason)
        } else {
            String::new()
        }
    }

    /// Colour of the detail line (the locked red when the selected reply is
    /// not available).
    pub fn detail_color(&self) -> Color {
        match self.selected_row() {
            Some(row) if !row.available => LOCK_COLOR,
            _ => TEXT_MUTED,
        }
    }
}

/// Node ids created by [`build_dialog`].
#[derive(Clone, Debug, PartialEq)]
pub struct DialogNodes {
    pub panel: NodeId,
    pub title: NodeId,
    pub phrase: NodeId,
    pub list: NodeId,
    pub detail: NodeId,
    pub status: NodeId,
    pub choose_button: NodeId,
    pub close_button: NodeId,
    pub hint_nodes: Vec<NodeId>,
}

/// Builds the dialog panel into `parent` (normally `tree.root()`); the panel
/// is centred on the viewport and drawn above the HUD.
pub fn build_dialog(tree: &mut UiTree, parent: NodeId, model: &DialogModel) -> DialogNodes {
    build_dialog_with_labels(tree, parent, model, None)
}

/// Localized gameplay labels. Without these the inspector keeps its diagnostic IDs.
pub struct DialogLabels<'a> {
    pub title: &'a str,
    pub locked: &'a str,
    pub choose: &'a str,
    pub close: &'a str,
}

pub fn build_dialog_with_labels(tree: &mut UiTree, parent: NodeId, model: &DialogModel,
                                text: Option<DialogLabels<'_>>) -> DialogNodes {
    let panel = tree.view(
        parent,
        NodeProps::new()
            .anchor(Anchor::center())
            .size(
                Dimension::dp(DIALOG_PANEL_WIDTH),
                Dimension::dp(DIALOG_PANEL_HEIGHT),
            )
            .column()
            .gap(10.0)
            .padding(16.0)
            .background(PANEL_BG)
            .border(PANEL_BORDER, 1.0)
            .radius(8.0),
    );

    // ---- header: caption + phrase id -----------------------------------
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
        text.as_ref().map_or_else(|| model.title_text(), |t| t.title.to_owned()),
        NodeProps::new()
            .grow(1.0)
            .font_size(14.0)
            .font_weight(700)
            .text_color(TITLE_COLOR)
            .ellipsis(true)
            .max_lines(1)
            .text_wrap(TextWrap::NoWrap),
    );

    // ---- current phrase -------------------------------------------------
    let phrase = tree.text(
        panel,
        if model.phrase.is_empty() {
            " ".to_owned()
        } else {
            model.phrase.clone()
        },
        NodeProps::new()
            .width(Dimension::pct(100.0))
            .height(Dimension::dp(DIALOG_PHRASE_HEIGHT))
            .shrink(0.0)
            .font_size(14.0)
            .text_color(TEXT_COLOR)
            .text_wrap(TextWrap::Wrap)
            .padding(10.0)
            .background(PHRASE_BG)
            .border(PANEL_BORDER, 1.0)
            .radius(4.0),
    );

    // ---- reply list -----------------------------------------------------
    let labels = if let Some(t) = &text {
        model.replies.iter().map(|row| {
            let prefix = if row.available { "" } else { t.locked };
            format!("  {prefix} {}", row.text.replace('\n', " "))
        }).collect()
    } else { model.labels() };
    let selected = if labels.is_empty() {
        None
    } else {
        Some(model.selected.min(labels.len() - 1) as u32)
    };
    let list_data = VirtualListData::new(labels, DIALOG_ROW_HEIGHT)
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
            .min_height(Dimension::dp(120.0))
            .background(LIST_BG)
            .border(PANEL_BORDER, 1.0)
            .radius(4.0),
    );

    // ---- selected reply detail ------------------------------------------
    let detail = tree.text(
        panel,
        text.as_ref().map_or_else(|| model.detail_text(), |t| {
            model.selected_row().filter(|row| !row.available)
                .map_or_else(String::new, |_| t.locked.to_owned())
        }),
        NodeProps::new()
            .width(Dimension::pct(100.0))
            .height(Dimension::dp(20.0))
            .shrink(0.0)
            .font_size(14.0)
            .text_color(model.detail_color())
            .ellipsis(true)
            .max_lines(1)
            .text_wrap(TextWrap::NoWrap),
    );

    // ---- status line ----------------------------------------------------
    let status_text = if text.is_some() { model.status.clone() } else { model.status_text() };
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
    let choose_button = tree.button(
        buttons,
        text.as_ref().map_or("Choose", |t| t.choose),
        NodeProps::new()
            .size(Dimension::dp(140.0), Dimension::dp(32.0))
            .font_size(14.0),
    );
    let close_button = tree.button(
        buttons,
        text.as_ref().map_or("Close", |t| t.close),
        NodeProps::new()
            .size(Dimension::dp(120.0), Dimension::dp(32.0))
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

    DialogNodes {
        panel,
        title,
        phrase,
        list,
        detail,
        status,
        choose_button,
        close_button,
        hint_nodes,
    }
}

/// Keyboard navigation helper of the dialog reply list.
#[derive(Clone, Copy, Debug, Default)]
pub struct DialogNav;

impl DialogNav {
    /// Moves `current` by `delta` rows inside `0..len` (no wrapping; an empty
    /// list yields `None`).
    pub fn step(current: Option<usize>, len: usize, delta: i32) -> Option<usize> {
        if len == 0 {
            return None;
        }
        let cur = current.unwrap_or(0) as i32;
        let next = (cur + delta).clamp(0, len as i32 - 1);
        Some(next as usize)
    }

    /// Moves `current` by `delta` rows, skipping locked replies (the Up/Down
    /// navigation of the panel). Falls back to the current row when no
    /// available reply lies in that direction.
    pub fn step_available(
        replies: &[DialogReplyRow],
        current: Option<usize>,
        delta: i32,
    ) -> Option<usize> {
        if replies.is_empty() {
            return None;
        }
        let cur = current.unwrap_or(0).min(replies.len() - 1) as i32;
        let mut index = cur + delta;
        while index >= 0 && (index as usize) < replies.len() {
            if replies[index as usize].available {
                return Some(index as usize);
            }
            index += delta;
        }
        Some(cur as usize)
    }

    /// First selectable reply of a phrase.
    pub fn first_available(replies: &[DialogReplyRow]) -> Option<usize> {
        replies.iter().position(|r| r.available)
    }

    /// Last (`end = true`) / first row of the list.
    pub fn edge(len: usize, end: bool) -> Option<usize> {
        if len == 0 {
            None
        } else if end {
            Some(len - 1)
        } else {
            Some(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(index: usize, phrase: &str, text: &str, available: bool, reason: &str) -> DialogReplyRow {
        DialogReplyRow::new(index, phrase, text).available(available, reason)
    }

    #[test]
    fn row_labels_mark_locked_and_final_replies() {
        let open = row(0, "11", "Я готов.", true, "");
        assert_eq!(open.label(), "  Я готов.");
        let locked = row(2, "13", "Третий бой", false, "has_info:bar_arena_fight_2_done");
        assert_eq!(
            locked.label(),
            "  [locked] Третий бой  - has_info:bar_arena_fight_2_done"
        );
        let final_row = row(1, "3", "Пока", true, "").final_phrase(true);
        assert_eq!(final_row.label(), "  Пока  (final)");
        let dummy = DialogReplyRow::new(3, "7", "").available(true, "").dummy(true);
        assert_eq!(dummy.label(), "  (dummy line)");
        let multiline = row(4, "8", "две\nстроки", true, "");
        assert_eq!(multiline.label(), "  две строки");
    }

    #[test]
    fn model_texts_describe_the_selection_and_finish_state() {
        let mut model = DialogModel {
            dialog_id: "bar_arena_man_job".to_owned(),
            phrase_id: "0".to_owned(),
            phrase: "Я хочу сразиться.".to_owned(),
            replies: vec![
                row(0, "11", "Первый бой", true, ""),
                row(1, "12", "Второй бой", false, "has_info:bar_arena_fight_1_done"),
            ],
            hints: DialogModel::default_hints(),
            ..DialogModel::default()
        };
        assert_eq!(model.title_text(), "bar_arena_man_job  #bar_arena_man_job.0");
        assert_eq!(model.labels().len(), 2);
        assert_eq!(model.detail_text(), "Первый бой -> phrase 11");
        assert_eq!(model.detail_color(), TEXT_MUTED);
        model.selected = 1;
        assert_eq!(
            model.detail_text(),
            "Второй бой - locked: has_info:bar_arena_fight_1_done"
        );
        assert_eq!(model.detail_color(), LOCK_COLOR);
        assert_eq!(model.status_text(), "");
        model.status = "Selected 2/2".to_owned();
        assert_eq!(model.status_text(), "Selected 2/2");
        // A caption replaces the dialog id in the title.
        model.caption = "Арена".to_owned();
        assert_eq!(model.title_text(), "Арена  #bar_arena_man_job.0");
        // Finished phrases without replies explain the finish reason.
        let done = DialogModel {
            finished: true,
            finish_reason: "no_replies".to_owned(),
            ..DialogModel::default()
        };
        assert_eq!(done.detail_text(), "Dialog finished (no_replies).");
        assert_eq!(done.status_text(), "Finished: no_replies");
        assert!(done.selected_row().is_none());
    }

    #[test]
    fn nav_steps_clamps_and_skips_locked_rows() {
        assert_eq!(DialogNav::step(None, 0, 1), None);
        assert_eq!(DialogNav::step(Some(0), 3, 1), Some(1));
        assert_eq!(DialogNav::step(Some(2), 3, 1), Some(2));
        assert_eq!(DialogNav::step(Some(0), 3, -1), Some(0));
        assert_eq!(DialogNav::edge(0, true), None);
        assert_eq!(DialogNav::edge(3, true), Some(2));
        let replies = vec![
            row(0, "11", "first", true, ""),
            row(1, "12", "second", false, "has_info:a"),
            row(2, "13", "third", false, "has_info:b"),
            row(3, "14", "fourth", true, ""),
        ];
        assert_eq!(DialogNav::first_available(&replies), Some(0));
        assert_eq!(DialogNav::step_available(&replies, Some(0), 1), Some(3));
        assert_eq!(DialogNav::step_available(&replies, Some(3), -1), Some(0));
        // No available reply in that direction: the selection stays put.
        assert_eq!(DialogNav::step_available(&replies, Some(0), -1), Some(0));
        assert_eq!(DialogNav::step_available(&replies, Some(3), 1), Some(3));
        assert_eq!(DialogNav::step_available(&[], None, 1), None);
        let locked_only = vec![
            row(0, "1", "a", false, "has_info:x"),
            row(1, "2", "b", false, "has_info:y"),
        ];
        assert_eq!(DialogNav::first_available(&locked_only), None);
    }
}
