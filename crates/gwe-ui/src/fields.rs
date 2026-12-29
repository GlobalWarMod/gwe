//! Form-field widget data: single-line text box (`EditBox`), drop-down
//! (`ComboBox`) and progress bar (`ProgressBar`), plus the text-input and
//! widget-event contract used by the retained tree.
//!
//! Everything here is plain POD data (no GPU/platform types), following the
//! `widgets.rs` conventions: lengths in design units (`dp`), text offsets are
//! byte indices on UTF-8 char boundaries, and all mutable state is driven by
//! [`UiTree`](crate::tree::UiTree) event handling.
//!
//! Events that carry a payload which does not fit
//! [`UiAction`](crate::widgets::UiAction) (text, selection index) are queued
//! as [`UiWidgetEvent`]s and drained with
//! [`UiTree::take_widget_events`](crate::tree::UiTree::take_widget_events).

use crate::style::Color;
use crate::tree::NodeId;
use crate::units::Rect;

/// Default caret blink period of an [`EditBoxData`] in seconds.
pub const EDITBOX_BLINK_PERIOD: f32 = 1.0;

/// Editing command for a focused [`EditBoxData`] node.
///
/// Carried by [`UiEvent::Text`](crate::widgets::UiEvent::Text); the host maps
/// platform text input / editing keys onto it (`ConsoleInput` in
/// `console.rs` is the same idea for the console panel).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextInput {
    /// Insert one printable character at the caret.
    Insert(char),
    /// Delete the character before the caret.
    Backspace,
    /// Delete the character at the caret.
    Delete,
    /// Move the caret one character left.
    Left,
    /// Move the caret one character right.
    Right,
    /// Move the caret to the start of the text.
    Home,
    /// Move the caret to the end of the text.
    End,
    /// Delete the whole text.
    Clear,
}

/// Single-line text box: text, caret, optional placeholder / length /
/// character filter and a blinking caret while the node is focused.
#[derive(Clone, Debug, PartialEq)]
pub struct EditBoxData {
    /// Current text.
    pub text: String,
    /// Muted hint drawn while `text` is empty.
    pub placeholder: String,
    /// Caret position: byte index into `text` (always on a char boundary).
    pub cursor: usize,
    /// Maximum length in characters (`0` = unlimited).
    pub max_chars: usize,
    /// Accepted characters: `None` = any printable char, `Some(set)` = only
    /// chars contained in `set` (e.g. `"0123456789."` for numeric input).
    pub allowed: Option<String>,
    /// Caret blink period in seconds (`0` = steady caret).
    pub blink_period: f32,
    /// Seconds since the box gained focus (internal, advanced by
    /// [`UiTree::advance`](crate::tree::UiTree::advance)).
    pub blink_t: f32,
}

use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

fn snap_grapheme(text: &str, mut at: usize, forward: bool) -> usize {
    if at == 0 || at == text.len() { return at; }
    while !text.is_char_boundary(at) { at -= 1; }
    let mut cursor = GraphemeCursor::new(at, text.len(), true);
    if cursor.is_boundary(text, 0).unwrap_or(false) { return at; }
    if forward {
        cursor.next_boundary(text, 0).ok().flatten().unwrap_or(text.len())
    } else {
        cursor.prev_boundary(text, 0).ok().flatten().unwrap_or(0)
    }
}

impl EditBoxData {
    /// Empty box with the caret at the start and a 1 s blink period.
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.len();
        Self {
            text,
            placeholder: String::new(),
            cursor,
            max_chars: 0,
            allowed: None,
            blink_period: EDITBOX_BLINK_PERIOD,
            blink_t: 0.0,
        }
    }

    /// Placeholder shown while the text is empty.
    pub fn placeholder(mut self, text: impl Into<String>) -> Self {
        self.placeholder = text.into();
        self
    }

    /// Maximum length in characters (`0` = unlimited).
    pub fn max_chars(mut self, n: usize) -> Self {
        self.max_chars = n;
        if n != 0 {
            if let Some((at, _)) = self.text.char_indices().nth(n) {
                self.text.truncate(snap_grapheme(&self.text, at, false));
                self.cursor = self.clamped_cursor();
            }
        }
        self
    }

    /// Restrict input to the characters of `set` (empty = any printable char).
    pub fn allowed(mut self, set: impl Into<String>) -> Self {
        let set = set.into();
        self.allowed = if set.is_empty() { None } else { Some(set) };
        self
    }

    /// Caret blink period in seconds (`0` = steady caret).
    pub fn blink_period(mut self, secs: f32) -> Self {
        self.blink_period = secs.max(0.0);
        self
    }

    /// True when the text is empty (the placeholder is drawn instead).
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Number of characters (not bytes) in the text.
    pub fn char_count(&self) -> usize {
        self.text.chars().count()
    }

    /// Whether `ch` may be typed into the box.
    pub fn accepts(&self, ch: char) -> bool {
        if ch.is_control() {
            return false;
        }
        match &self.allowed {
            Some(set) => set.contains(ch),
            None => true,
        }
    }

    /// Whether the caret should be painted right now (blink phase).
    pub fn cursor_visible(&self) -> bool {
        if self.blink_period <= 0.0 {
            return true;
        }
        let p = self.blink_period;
        (self.blink_t.rem_euclid(p)) < p * 0.5
    }

    /// `cursor` clamped into `text` and snapped to a grapheme boundary.
    pub fn clamped_cursor(&self) -> usize {
        snap_grapheme(&self.text, self.cursor.min(self.text.len()), false)
    }

    /// Replace the text programmatically: truncated to `max_chars`, caret
    /// kept inside the new text. Returns `true` when the text changed.
    pub fn set_text(&mut self, text: &str) -> bool {
        let new_text = if self.max_chars > 0 {
            text.char_indices().nth(self.max_chars).map_or(text, |(at, _)| &text[..snap_grapheme(text, at, false)])
        } else {
            text
        };
        if new_text == self.text {
            self.cursor = self.clamped_cursor();
            return false;
        }
        self.text = new_text.to_owned();
        self.cursor = self.clamped_cursor();
        true
    }

    /// Insert one character at the caret (filtered / length-limited).
    pub fn insert_char(&mut self, ch: char) -> bool {
        if !self.accepts(ch) {
            return false;
        }
        if self.max_chars > 0 && self.char_count() >= self.max_chars {
            return false;
        }
        let at = self.clamped_cursor();
        self.text.insert(at, ch);
        self.cursor = snap_grapheme(&self.text, at + ch.len_utf8(), true);
        true
    }

    /// Insert a string at the caret (paste); every char goes through
    /// [`EditBoxData::accepts`] and `max_chars`. Returns `true` when anything
    /// was inserted.
    pub fn insert_str(&mut self, text: &str) -> bool {
        let mut remaining = if self.max_chars == 0 {
            usize::MAX
        } else {
            self.max_chars.saturating_sub(self.char_count())
        };
        let mut filtered = String::new();
        for cluster in text.graphemes(true) {
            let count = cluster.chars().filter(|&ch| self.accepts(ch)).count();
            if count > remaining { break; }
            filtered.extend(cluster.chars().filter(|&ch| self.accepts(ch)));
            remaining -= count;
        }
        if filtered.is_empty() {
            return false;
        }
        let at = self.clamped_cursor();
        self.text.insert_str(at, &filtered);
        self.cursor = snap_grapheme(&self.text, at + filtered.len(), true);
        true
    }

    /// Delete the character before the caret.
    pub fn backspace(&mut self) -> bool {
        let at = self.clamped_cursor();
        if at == 0 {
            self.cursor = 0;
            return false;
        }
        let prev = self.text[..at]
            .graphemes(true)
            .next_back()
            .map(|c| at - c.len())
            .unwrap_or(0);
        self.text.replace_range(prev..at, "");
        self.cursor = prev;
        true
    }

    /// Delete the character at the caret.
    pub fn delete(&mut self) -> bool {
        let at = self.clamped_cursor();
        let Some(ch) = self.text[at..].graphemes(true).next() else {
            self.cursor = at;
            return false;
        };
        let next = at + ch.len();
        self.text.replace_range(at..next, "");
        self.cursor = at;
        true
    }

    /// Move the caret one character left. Returns `true` when it moved.
    pub fn move_left(&mut self) -> bool {
        let at = self.clamped_cursor();
        let prev = self.text[..at]
            .graphemes(true)
            .next_back()
            .map(|c| at - c.len())
            .unwrap_or(0);
        if prev == at {
            return false;
        }
        self.cursor = prev;
        true
    }

    /// Move the caret one character right. Returns `true` when it moved.
    pub fn move_right(&mut self) -> bool {
        let at = self.clamped_cursor();
        let next = self.text[at..]
            .graphemes(true)
            .next()
            .map(|c| at + c.len())
            .unwrap_or(at);
        if next == at {
            return false;
        }
        self.cursor = next;
        true
    }

    /// Move the caret to the start of the text.
    pub fn home(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = 0;
        true
    }

    /// Move the caret to the end of the text.
    pub fn end(&mut self) -> bool {
        if self.cursor == self.text.len() {
            return false;
        }
        self.cursor = self.text.len();
        true
    }

    /// Delete the whole text (caret moves to the start).
    pub fn clear(&mut self) -> bool {
        if self.text.is_empty() && self.cursor == 0 {
            return false;
        }
        self.text.clear();
        self.cursor = 0;
        true
    }

    /// Apply one [`TextInput`] command; `true` when the state changed.
    pub fn apply(&mut self, input: TextInput) -> bool {
        match input {
            TextInput::Insert(ch) => self.insert_char(ch),
            TextInput::Backspace => self.backspace(),
            TextInput::Delete => self.delete(),
            TextInput::Left => self.move_left(),
            TextInput::Right => self.move_right(),
            TextInput::Home => self.home(),
            TextInput::End => self.end(),
            TextInput::Clear => self.clear(),
        }
    }
}

/// Drop-down list: the closed box shows the selected item, the popup shows
/// `max_visible_rows` rows starting at `first_row`.
#[derive(Clone, Debug, PartialEq)]
pub struct ComboBoxData {
    /// Option labels.
    pub items: Vec<String>,
    /// Selected index (`None` when the list is empty).
    pub selected: Option<u32>,
    /// Popup expanded.
    pub open: bool,
    /// Height of the closed box and of one popup row in `dp`.
    pub row_height: f32,
    /// Maximum popup rows shown at once (`0` = show all).
    pub max_visible_rows: u32,
    /// First popup row drawn (scroll window into `items`).
    pub first_row: u32,
    /// Popup row under the pointer (maintained by pointer events).
    pub hover: Option<u32>,
    /// Popup label font size in `dp`.
    pub font_size: f32,
}

impl ComboBoxData {
    /// Closed combo box with `selected` clamped into `items`.
    pub fn new(items: Vec<String>, selected: Option<u32>) -> Self {
        let selected = selected.and_then(|i| {
            if (i as usize) < items.len() {
                Some(i)
            } else {
                None
            }
        });
        Self {
            items,
            selected,
            open: false,
            row_height: 28.0,
            max_visible_rows: 8,
            first_row: 0,
            hover: None,
            font_size: 14.0,
        }
    }

    /// Box / row height in `dp`.
    pub fn row_height(mut self, dp: f32) -> Self {
        self.row_height = dp.max(1.0);
        self
    }

    /// Maximum popup rows shown at once (`0` = show all).
    pub fn max_visible_rows(mut self, rows: u32) -> Self {
        self.max_visible_rows = rows;
        self
    }

    /// Popup label font size in `dp`.
    pub fn font_size(mut self, dp: f32) -> Self {
        self.font_size = dp;
        self
    }

    /// Label of the selected item.
    pub fn selected_text(&self) -> Option<&str> {
        self.selected
            .and_then(|i| self.items.get(i as usize))
            .map(String::as_str)
    }

    /// Number of popup rows drawn at once (0 when the list is empty).
    pub fn visible_count(&self) -> u32 {
        let total = self.items.len() as u32;
        if self.max_visible_rows == 0 {
            total
        } else {
            self.max_visible_rows.min(total)
        }
    }

    /// Largest allowed `first_row` for the current list/window.
    pub fn max_first_row(&self) -> u32 {
        (self.items.len() as u32).saturating_sub(self.visible_count())
    }

    /// `(first, end)` item indices drawn in the popup (`end` exclusive).
    pub fn visible_range(&self) -> (u32, u32) {
        let first = self.first_row.min(self.max_first_row());
        (first, (first + self.visible_count()).min(self.items.len() as u32))
    }

    /// Popup rectangle (physical pixels) below the box `rect`, `None` when
    /// the popup is closed or the list is empty.
    pub fn popup_rect(&self, rect: Rect, scale: f32) -> Option<Rect> {
        if !self.open || self.items.is_empty() || scale <= 0.0 {
            return None;
        }
        let (first, end) = self.visible_range();
        let rows = end.saturating_sub(first);
        if rows == 0 {
            return None;
        }
        let h = rows as f32 * self.row_height * scale;
        Some(Rect::new(rect.x, rect.bottom(), rect.w, h))
    }

    /// Item index under a pointer `y` coordinate (physical pixels) inside the
    /// open popup.
    pub fn row_at(&self, rect: Rect, scale: f32, y: f32) -> Option<u32> {
        let popup = self.popup_rect(rect, scale)?;
        if y < popup.y || y >= popup.bottom() {
            return None;
        }
        let row_h = self.row_height * scale;
        if row_h <= 0.0 {
            return None;
        }
        let (first, end) = self.visible_range();
        let row = ((y - popup.y) / row_h).floor();
        if row < 0.0 {
            return None;
        }
        let index = first + row as u32;
        if index < end {
            Some(index)
        } else {
            None
        }
    }

    /// Scroll the popup window so the selected row is visible.
    pub fn ensure_visible(&mut self) {
        let count = self.visible_count().max(1);
        let max_first = self.max_first_row();
        if self.items.is_empty() {
            self.first_row = 0;
            return;
        }
        let sel = self.selected.unwrap_or(0).min(self.items.len() as u32 - 1);
        if sel < self.first_row {
            self.first_row = sel;
        } else if sel >= self.first_row + count {
            self.first_row = sel + 1 - count;
        }
        self.first_row = self.first_row.min(max_first);
    }

    /// Scroll the popup window by `delta` rows; `true` when it moved.
    pub fn scroll_rows(&mut self, delta: i32) -> bool {
        if delta == 0 {
            return false;
        }
        let max_first = self.max_first_row();
        let next = (self.first_row as i64 + i64::from(delta)).clamp(0, i64::from(max_first));
        let next = next as u32;
        if next == self.first_row {
            return false;
        }
        self.first_row = next;
        true
    }

    /// Replace the option list; `selected` is dropped when out of range.
    pub fn set_items(&mut self, items: Vec<String>) -> bool {
        if self.items == items {
            return false;
        }
        self.items = items;
        if let Some(sel) = self.selected {
            if sel as usize >= self.items.len() {
                self.selected = None;
            }
        }
        self.hover = None;
        self.first_row = self.first_row.min(self.max_first_row());
        self.ensure_visible();
        true
    }

    /// Select `index` (clamped into the list; out of range = no selection);
    /// the popup window follows the selection. `true` when it changed.
    pub fn set_selected(&mut self, index: Option<u32>) -> bool {
        let next = match index {
            Some(i) if (i as usize) < self.items.len() => Some(i),
            _ => None,
        };
        if self.selected == next {
            return false;
        }
        self.selected = next;
        self.ensure_visible();
        true
    }
}

/// Progress bar: `value` in `min..=max` drawn as a filled track (horizontal
/// only). No input, no events — driven programmatically or by gameplay.
#[derive(Clone, Debug, PartialEq)]
pub struct ProgressBarData {
    /// Lower bound of the range.
    pub min: f32,
    /// Upper bound of the range.
    pub max: f32,
    /// Current value, always clamped into `min..=max`.
    pub value: f32,
    /// Bar thickness in `dp` (intrinsic height when the flex height is auto).
    pub thickness: f32,
    /// Optional centred label (empty = none).
    pub label: String,
    /// Fill colour override (`None` = theme `primary`).
    pub fill: Option<Color>,
}

impl ProgressBarData {
    /// Bar over `min..=max` with `value` clamped into the range.
    pub fn new(min: f32, max: f32, value: f32) -> Self {
        let (min, max) = if min <= max { (min, max) } else { (max, min) };
        let mut d = Self {
            min,
            max,
            value,
            thickness: 8.0,
            label: String::new(),
            fill: None,
        };
        d.value = d.clamp(value);
        d
    }

    /// Bar over `0..=1` with `fraction` clamped into the range.
    pub fn from_fraction(fraction: f32) -> Self {
        Self::new(0.0, 1.0, fraction)
    }

    /// Bar over `0..=100` with `percent` clamped into the range.
    pub fn from_percent(percent: f32) -> Self {
        Self::new(0.0, 100.0, percent)
    }

    /// Bar thickness in `dp`.
    pub fn thickness(mut self, dp: f32) -> Self {
        self.thickness = dp.max(1.0);
        self
    }

    /// Centred label drawn over the bar.
    pub fn label(mut self, text: impl Into<String>) -> Self {
        self.label = text.into();
        self
    }

    /// Fill colour override (`None` = theme `primary`).
    pub fn fill(mut self, color: Color) -> Self {
        self.fill = Some(color);
        self
    }

    /// Clamp a candidate value into `min..=max` (non-finite values are
    /// ignored and keep the current value).
    pub fn clamp(&self, v: f32) -> f32 {
        if !v.is_finite() {
            return self.value.clamp(self.min, self.max);
        }
        v.clamp(self.min, self.max)
    }

    /// Normalised value in `0..=1` (0 when the range is empty).
    pub fn fraction(&self) -> f32 {
        let range = self.max - self.min;
        if range > 0.0 {
            ((self.value - self.min) / range).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Normalised value in `0..=100`.
    pub fn percent(&self) -> f32 {
        self.fraction() * 100.0
    }
}

/// Widget event carrying a payload that does not fit
/// [`UiAction`](crate::widgets::UiAction) (text, selection index).
///
/// Queued by [`UiTree`](crate::tree::UiTree) alongside `UiAction`s and drained
/// with [`UiTree::take_widget_events`](crate::tree::UiTree::take_widget_events);
/// the `gwe.ui` Lua bridge maps them onto `on_change` / `on_submit` /
/// `on_cancel` callbacks.
#[derive(Clone, Debug, PartialEq)]
pub enum UiWidgetEvent {
    /// `EditBox` text changed (user input, paste or [`TextInput::Clear`]).
    EditText {
        /// Node that changed.
        node: NodeId,
        /// Full new text.
        text: String,
    },
    /// `EditBox` submitted: Enter pressed while the box was focused.
    EditSubmit {
        /// Node that was submitted.
        node: NodeId,
        /// Submitted text.
        text: String,
    },
    /// `EditBox` cancelled: Escape pressed while the box was focused.
    EditCancel {
        /// Cancelled node.
        node: NodeId,
    },
    /// `ComboBox` selection changed (pointer, Up/Down or Enter on the popup).
    ComboChanged {
        /// Node that changed.
        node: NodeId,
        /// New selected index.
        index: u32,
    },
    /// `ComboBox` popup opened or closed.
    ComboOpen {
        /// Node that toggled.
        node: NodeId,
        /// New popup state.
        open: bool,
    },
}

impl UiWidgetEvent {
    /// Node the event belongs to.
    pub fn node(&self) -> NodeId {
        match self {
            UiWidgetEvent::EditText { node, .. }
            | UiWidgetEvent::EditSubmit { node, .. }
            | UiWidgetEvent::EditCancel { node }
            | UiWidgetEvent::ComboChanged { node, .. }
            | UiWidgetEvent::ComboOpen { node, .. } => *node,
        }
    }
}

#[test]
fn edit_box_preserves_grapheme_clusters() {
    let mut edit = EditBoxData::new("");
    assert!(edit.insert_str("й👩‍🔬🇷🇺"));
    assert!(edit.move_left());
    assert!(edit.backspace());
    assert_eq!(edit.text, "й🇷🇺");
    assert!(edit.delete());
    assert_eq!(edit.text, "й");
    edit.cursor = 2;
    assert_eq!(edit.clamped_cursor(), 0);
    assert!(edit.move_right());
    assert_eq!(edit.cursor, edit.text.len());
    let mut limited = EditBoxData::new("").max_chars(2);
    assert!(limited.insert_str("а👩‍🔬"));
    assert_eq!(limited.text, "а");
}
