//! In-game console widget + editing state (plan 40 §2) on `gwe-ui`.
//!
//! * [`ConsoleUiState`] — plain editing state: input buffer + cursor, command
//!   history ring (Up/Down), log scroll offset (PageUp/PageDown, wheel),
//!   completion list + selected index (Tab) and a small internal clipboard
//!   (Ctrl+C / Ctrl+V). [`ConsoleUiState::handle_input`] maps
//!   [`ConsoleInput`] events to [`ConsoleOutcome`]s; it never touches the
//!   game, CVars or files — `gwe-app`'s `console_app` feeds it.
//! * [`build_console`] — the retained-layout panel: bottom-anchored,
//!   translucent, full width (~`panel_height`), log lines coloured by
//!   [`ConsoleLineKind`], completion popup, input line with a caret and a hint
//!   row. Closed console = nothing built (zero work).
//!
//! All text uses one font size ([`CONSOLE_FONT_SIZE`], 14 dp) like the HUD and
//! the dialog panel so the shared glyph atlas gains no extra pages.

use crate::style::{Color, TextWrap};
use crate::tree::{AlignItems, Anchor, AnchorH, AnchorV, NodeId, NodeProps, UiTree};
use crate::units::Dimension;

/// Single font size of every console text node in `dp` (shared atlas page).
pub const CONSOLE_FONT_SIZE: f32 = 14.0;
/// Height of one log / completion row in `dp`.
pub const CONSOLE_ROW_HEIGHT: f32 = 18.0;
/// Header (title + hints) height in `dp`.
pub const CONSOLE_HEADER_HEIGHT: f32 = 20.0;
/// Input line height in `dp`.
pub const CONSOLE_INPUT_HEIGHT: f32 = 26.0;
/// Hint line height in `dp`.
pub const CONSOLE_HINT_HEIGHT: f32 = 18.0;
/// Panel inner padding in `dp`.
pub const CONSOLE_PADDING: f32 = 10.0;
/// Gap between panel rows in `dp`.
pub const CONSOLE_GAP: f32 = 4.0;
/// Default history capacity (last N submitted lines).
pub const CONSOLE_HISTORY_LIMIT: usize = 100;
/// Default PageUp/PageDown step in log lines.
pub const CONSOLE_PAGE_LINES: usize = 10;
/// Maximum completion rows drawn in the popup.
pub const CONSOLE_MAX_COMPLETIONS: usize = 8;

const PANEL_BG: Color = Color::from_rgba8(8, 10, 14, 224);
const PANEL_BORDER: Color = Color::from_rgba8(70, 80, 96, 255);
const INPUT_BG: Color = Color::from_rgba8(16, 20, 27, 240);
const POPUP_BG: Color = Color::from_rgba8(14, 17, 23, 245);
const SELECTED_BG: Color = Color::from_rgba8(52, 68, 96, 255);
const TITLE_COLOR: Color = Color::from_rgba8(224, 192, 96, 255);
const TEXT_MUTED: Color = Color::from_rgba8(148, 156, 170, 255);
const TEXT_INFO: Color = Color::from_rgba8(200, 206, 216, 255);
const TEXT_ECHO: Color = Color::from_rgba8(150, 190, 235, 255);
const TEXT_OK: Color = Color::from_rgba8(130, 220, 140, 255);
const TEXT_ERROR: Color = Color::from_rgba8(238, 110, 110, 255);
const PROMPT_COLOR: Color = Color::from_rgba8(224, 192, 96, 255);
const CURSOR_COLOR: Color = Color::from_rgba8(236, 240, 246, 255);

/// Kind of a console log line (selects the text colour).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleLineKind {
    /// Plain output / informational text.
    Info,
    /// Echo of an executed command (`> set r_exposure 1.5`).
    Echo,
    /// Successful command result.
    Ok,
    /// Error message (unknown command / bad value).
    Error,
}

impl ConsoleLineKind {
    /// Text colour of the line.
    pub fn color(self) -> Color {
        match self {
            ConsoleLineKind::Info => TEXT_INFO,
            ConsoleLineKind::Echo => TEXT_ECHO,
            ConsoleLineKind::Ok => TEXT_OK,
            ConsoleLineKind::Error => TEXT_ERROR,
        }
    }
}

/// One console log line.
#[derive(Clone, Debug, PartialEq)]
pub struct ConsoleLine {
    /// Line text (single line, no newlines).
    pub text: String,
    /// Visual kind / colour.
    pub kind: ConsoleLineKind,
}

impl ConsoleLine {
    /// Builds a line.
    pub fn new(text: impl Into<String>, kind: ConsoleLineKind) -> Self {
        Self {
            text: text.into(),
            kind,
        }
    }
}

/// Logical console input events (mapped from `InputEvent` by `gwe-app`).
#[derive(Clone, Debug, PartialEq)]
pub enum ConsoleInput {
    /// Typed text (already filtered for control characters).
    Text(String),
    /// Enter: submit the current line.
    Enter,
    /// Backspace: delete the character before the cursor.
    Backspace,
    /// Delete: delete the character at the cursor.
    Delete,
    Left,
    Right,
    Home,
    End,
    Up,
    Down,
    PageUp,
    PageDown,
    Tab,
    Escape,
    /// Ctrl+C: copy the input line to the internal clipboard.
    Copy,
    /// Ctrl+V: paste `text` (or the internal clipboard when empty).
    Paste(String),
    /// `` ` `` / `~` / F10: open the console when closed, close it when open.
    Toggle,
}

/// Result of [`ConsoleUiState::handle_input`].
#[derive(Clone, Debug, PartialEq)]
pub enum ConsoleOutcome {
    /// Event ignored (console closed and not a toggle key).
    Ignored,
    /// Event consumed; state changed (redraw the console).
    Changed,
    /// Event consumed; the user submitted `line` (buffer already cleared,
    /// line pushed to history).
    Submit(String),
    /// Event consumed; the console was closed by Escape / toggle.
    Close,
}

/// Editing state of the console panel.
#[derive(Clone, Debug)]
pub struct ConsoleUiState {
    visible: bool,
    buffer: String,
    /// Cursor as a byte index into `buffer` (always on a char boundary).
    cursor: usize,
    history: Vec<String>,
    max_history: usize,
    /// `Some(i)` while browsing `history[i]`; `None` = editing `draft`.
    history_index: Option<usize>,
    draft: String,
    /// Log lines scrolled up from the tail (`0` = follow newest).
    scroll: usize,
    completions: Vec<String>,
    completion_index: usize,
    clipboard: String,
    /// PageUp/PageDown step in log lines.
    pub page_lines: usize,
}

impl Default for ConsoleUiState {
    fn default() -> Self {
        Self::new()
    }
}

impl ConsoleUiState {
    /// Closed console with default history / page limits.
    pub fn new() -> Self {
        Self {
            visible: false,
            buffer: String::new(),
            cursor: 0,
            history: Vec::new(),
            max_history: CONSOLE_HISTORY_LIMIT,
            history_index: None,
            draft: String::new(),
            scroll: 0,
            completions: Vec::new(),
            completion_index: 0,
            clipboard: String::new(),
            page_lines: CONSOLE_PAGE_LINES,
        }
    }

    /// Whether the console is open (closed = zero work).
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Opens the console (clears the scroll offset).
    pub fn open(&mut self) {
        self.visible = true;
        self.scroll = 0;
    }

    /// Closes the console and clears transient popup state.
    pub fn close(&mut self) {
        self.visible = false;
        self.completions.clear();
        self.completion_index = 0;
    }

    /// Toggles visibility; returns the new state.
    pub fn toggle(&mut self) -> bool {
        if self.visible {
            self.close();
        } else {
            self.open();
        }
        self.visible
    }

    /// Current input line.
    pub fn buffer(&self) -> &str {
        &self.buffer
    }

    /// Cursor byte index (char boundary of [`ConsoleUiState::buffer`]).
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Lines scrolled up from the tail of the log.
    pub fn scroll(&self) -> usize {
        self.scroll
    }

    /// Submitted command history, oldest first.
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Current completion candidates.
    pub fn completions(&self) -> &[String] {
        &self.completions
    }

    /// Index of the candidate the next Tab inserts.
    pub fn completion_index(&self) -> usize {
        self.completion_index
    }

    /// Replaces the input line and puts the cursor at the end.
    pub fn set_buffer(&mut self, text: &str) {
        self.buffer = text.chars().filter(|c| !c.is_control()).collect();
        self.cursor = self.buffer.len();
        self.history_index = None;
        self.completions.clear();
        self.completion_index = 0;
    }

    /// Loads history (keeps the last `max_history` non-empty lines).
    pub fn load_history<I: IntoIterator<Item = S>, S: AsRef<str>>(&mut self, lines: I) {
        self.history = lines
            .into_iter()
            .map(|s| s.as_ref().trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        self.trim_history();
        self.history_index = None;
    }

    /// History capacity (number of lines kept and saved).
    pub fn set_history_limit(&mut self, limit: usize) {
        self.max_history = limit.max(1);
        self.trim_history();
    }

    fn trim_history(&mut self) {
        if self.history.len() > self.max_history {
            let drop = self.history.len() - self.max_history;
            self.history.drain(..drop);
        }
    }

    /// Sets the completion candidates (resets the selection to the first).
    pub fn set_completions(&mut self, items: Vec<String>) {
        self.completions = items;
        self.completion_index = 0;
    }

    /// Drops the completion popup.
    pub fn clear_completions(&mut self) {
        self.completions.clear();
        self.completion_index = 0;
    }

    /// Scrolls the log up by `n` lines.
    pub fn scroll_up(&mut self, n: usize) {
        self.scroll = self.scroll.saturating_add(n);
    }

    /// Scrolls the log down by `n` lines (clamped at the tail).
    pub fn scroll_down(&mut self, n: usize) {
        self.scroll = self.scroll.saturating_sub(n);
    }

    /// Scrolls the log by `delta` lines (positive = older lines).
    pub fn scroll_by(&mut self, delta: i32) {
        if delta >= 0 {
            self.scroll_up(delta as usize);
        } else {
            self.scroll_down(delta.unsigned_abs() as usize);
        }
    }

    /// Byte range `(start, end)` of the log window to draw: `rows` lines the
    /// newest except `scroll` lines scrolled up (clamped to the log length).
    pub fn window(total: usize, rows: usize, scroll: usize) -> (usize, usize) {
        if total == 0 || rows == 0 {
            return (0, 0);
        }
        if total <= rows {
            return (0, total);
        }
        let max_start = total - rows;
        let start = max_start.saturating_sub(scroll);
        (start, start + rows)
    }

    fn insert_str(&mut self, text: &str) {
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return;
        }
        self.buffer.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.history_index = None;
    }

    fn prev_boundary(&self) -> usize {
        self.buffer[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0)
    }

    fn next_boundary(&self) -> usize {
        self.buffer[self.cursor..]
            .chars()
            .next()
            .map(|c| self.cursor + c.len_utf8())
            .unwrap_or(self.buffer.len())
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_index {
            None => {
                self.draft = self.buffer.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_index = Some(next);
        self.buffer = self.history[next].clone();
        self.cursor = self.buffer.len();
        self.completions.clear();
        self.completion_index = 0;
    }

    fn history_next(&mut self) {
        let Some(index) = self.history_index else {
            return;
        };
        if index + 1 < self.history.len() {
            self.history_index = Some(index + 1);
            self.buffer = self.history[index + 1].clone();
        } else {
            self.history_index = None;
            self.buffer = self.draft.clone();
        }
        self.cursor = self.buffer.len();
        self.completions.clear();
        self.completion_index = 0;
    }

    /// Start of the word before the cursor (for Tab completion).
    fn token_start(&self) -> usize {
        self.buffer[..self.cursor]
            .rfind(char::is_whitespace)
            .map(|i| i + 1)
            .unwrap_or(0)
    }

    /// Replaces the word before the cursor with the selected completion and
    /// advances the selection for the next Tab (cycles through candidates).
    fn tab_complete(&mut self) {
        if self.completions.is_empty() {
            return;
        }
        let index = self.completion_index % self.completions.len();
        let candidate = self.completions[index].clone();
        let start = self.token_start();
        self.buffer.replace_range(start..self.cursor, &candidate);
        self.cursor = start + candidate.len();
        self.history_index = None;
        self.completion_index = (index + 1) % self.completions.len();
    }

    fn push_history(&mut self, line: &str) {
        if self.history.last().map(String::as_str) != Some(line) {
            self.history.push(line.to_owned());
            self.trim_history();
        }
        self.history_index = None;
        self.draft.clear();
    }

    /// Handles one logical console event, updating the state.
    pub fn handle_input(&mut self, input: ConsoleInput) -> ConsoleOutcome {
        if !self.visible {
            return match input {
                ConsoleInput::Toggle => {
                    self.open();
                    ConsoleOutcome::Changed
                }
                _ => ConsoleOutcome::Ignored,
            };
        }
        match input {
            ConsoleInput::Toggle | ConsoleInput::Escape => {
                self.close();
                ConsoleOutcome::Close
            }
            ConsoleInput::Text(text) => {
                self.insert_str(&text);
                ConsoleOutcome::Changed
            }
            ConsoleInput::Enter => {
                let line = self.buffer.trim().to_owned();
                self.buffer.clear();
                self.cursor = 0;
                self.history_index = None;
                self.draft.clear();
                self.completions.clear();
                self.completion_index = 0;
                self.scroll = 0;
                if line.is_empty() {
                    return ConsoleOutcome::Changed;
                }
                self.push_history(&line);
                ConsoleOutcome::Submit(line)
            }
            ConsoleInput::Backspace => {
                if self.cursor > 0 {
                    let prev = self.prev_boundary();
                    self.buffer.replace_range(prev..self.cursor, "");
                    self.cursor = prev;
                    self.history_index = None;
                }
                ConsoleOutcome::Changed
            }
            ConsoleInput::Delete => {
                if self.cursor < self.buffer.len() {
                    let next = self.next_boundary();
                    self.buffer.replace_range(self.cursor..next, "");
                    self.history_index = None;
                }
                ConsoleOutcome::Changed
            }
            ConsoleInput::Left => {
                self.cursor = self.prev_boundary();
                ConsoleOutcome::Changed
            }
            ConsoleInput::Right => {
                self.cursor = self.next_boundary();
                ConsoleOutcome::Changed
            }
            ConsoleInput::Home => {
                self.cursor = 0;
                ConsoleOutcome::Changed
            }
            ConsoleInput::End => {
                self.cursor = self.buffer.len();
                ConsoleOutcome::Changed
            }
            ConsoleInput::Up => {
                self.history_prev();
                ConsoleOutcome::Changed
            }
            ConsoleInput::Down => {
                self.history_next();
                ConsoleOutcome::Changed
            }
            ConsoleInput::PageUp => {
                self.scroll_up(self.page_lines);
                ConsoleOutcome::Changed
            }
            ConsoleInput::PageDown => {
                self.scroll_down(self.page_lines);
                ConsoleOutcome::Changed
            }
            ConsoleInput::Tab => {
                self.tab_complete();
                ConsoleOutcome::Changed
            }
            ConsoleInput::Copy => {
                self.clipboard = self.buffer.clone();
                ConsoleOutcome::Changed
            }
            ConsoleInput::Paste(text) => {
                if text.is_empty() {
                    let clip = self.clipboard.clone();
                    self.insert_str(&clip);
                } else {
                    self.insert_str(&text);
                }
                self.completions.clear();
                self.completion_index = 0;
                ConsoleOutcome::Changed
            }
        }
    }
}

/// Console panel model passed to [`build_console`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConsoleModel {
    /// Panel title (e.g. `"GWE console"`).
    pub title: String,
    /// Log lines to draw (already windowed to `rows`, oldest first).
    pub lines: Vec<ConsoleLine>,
    /// Visible log rows (panel height is sized from it).
    pub rows: usize,
    /// Input line text.
    pub input: String,
    /// Cursor byte index inside `input`.
    pub cursor: usize,
    /// Completion candidates (empty = no popup).
    pub completions: Vec<String>,
    /// Selected completion index.
    pub completion_index: usize,
    /// Hint row caption.
    pub hints: String,
}

impl ConsoleModel {
    /// Panel height in `dp` for the log rows and completion popup.
    pub fn panel_height(&self) -> f32 {
        let popup_rows = self.completions.len().min(CONSOLE_MAX_COMPLETIONS);
        let popup = if popup_rows == 0 {
            0.0
        } else {
            popup_rows as f32 * CONSOLE_ROW_HEIGHT + CONSOLE_GAP
        };
        CONSOLE_PADDING * 2.0
            + CONSOLE_HEADER_HEIGHT
            + CONSOLE_GAP
            + self.rows as f32 * CONSOLE_ROW_HEIGHT
            + CONSOLE_GAP
            + popup
            + CONSOLE_INPUT_HEIGHT
            + CONSOLE_GAP
            + CONSOLE_HINT_HEIGHT
    }
}

/// Node ids created by [`build_console`].
#[derive(Clone, Debug, PartialEq)]
pub struct ConsoleNodes {
    pub panel: NodeId,
    pub title: NodeId,
    pub log: NodeId,
    pub completion: Option<NodeId>,
    pub input: NodeId,
    pub cursor: NodeId,
}

/// Builds the console panel into `parent` (normally `tree.root()`): anchored
/// to the bottom edge, full width, translucent.
pub fn build_console(tree: &mut UiTree, parent: NodeId, model: &ConsoleModel) -> ConsoleNodes {
    let panel = tree.view(
        parent,
        NodeProps::new()
            .anchor(Anchor::new(AnchorH::Left, AnchorV::Bottom))
            .size(Dimension::pct(100.0), Dimension::dp(model.panel_height()))
            .column()
            .gap(CONSOLE_GAP)
            .padding(CONSOLE_PADDING)
            .background(PANEL_BG)
            .border(PANEL_BORDER, 1.0),
    );

    // ---- header: title + key hints ---------------------------------------
    let header = tree.view(
        panel,
        NodeProps::new()
            .row()
            .gap(12.0)
            .align_items(AlignItems::Center)
            .width(Dimension::pct(100.0))
            .height(Dimension::dp(CONSOLE_HEADER_HEIGHT))
            .shrink(0.0),
    );
    let title = tree.text(
        header,
        model.title.clone(),
        NodeProps::new()
            .font_size(CONSOLE_FONT_SIZE)
            .font_weight(700)
            .text_color(TITLE_COLOR)
            .text_wrap(TextWrap::NoWrap),
    );
    tree.text(
        header,
        model.hints.clone(),
        NodeProps::new()
            .grow(1.0)
            .font_size(CONSOLE_FONT_SIZE)
            .text_color(TEXT_MUTED)
            .text_align(crate::style::TextAlign::Right)
            .ellipsis(true)
            .max_lines(1)
            .text_wrap(TextWrap::NoWrap),
    );

    // ---- log lines --------------------------------------------------------
    let log = tree.view(
        panel,
        NodeProps::new()
            .column()
            .width(Dimension::pct(100.0))
            .grow(1.0)
            .clip_children(true),
    );
    for line in &model.lines {
        tree.text(
            log,
            line.text.clone(),
            NodeProps::new()
                .width(Dimension::pct(100.0))
                .height(Dimension::dp(CONSOLE_ROW_HEIGHT))
                .shrink(0.0)
                .font_size(CONSOLE_FONT_SIZE)
                .text_color(line.kind.color())
                .ellipsis(true)
                .max_lines(1)
                .text_wrap(TextWrap::NoWrap),
        );
    }

    // ---- completion popup -------------------------------------------------
    let completion = if model.completions.is_empty() {
        None
    } else {
        let visible = model.completions.len().min(CONSOLE_MAX_COMPLETIONS);
        let selected = model.completion_index.min(visible.saturating_sub(1));
        let list = tree.view(
            panel,
            NodeProps::new()
                .column()
                .width(Dimension::pct(100.0))
                .height(Dimension::dp(visible as f32 * CONSOLE_ROW_HEIGHT))
                .shrink(0.0)
                .background(POPUP_BG)
                .border(PANEL_BORDER, 1.0)
                .clip_children(true),
        );
        for (index, item) in model.completions.iter().take(visible).enumerate() {
            let mut props = NodeProps::new()
                .width(Dimension::pct(100.0))
                .height(Dimension::dp(CONSOLE_ROW_HEIGHT))
                .shrink(0.0)
                .font_size(CONSOLE_FONT_SIZE)
                .text_wrap(TextWrap::NoWrap)
                .ellipsis(true)
                .max_lines(1);
            props = if index == selected {
                props
                    .background(SELECTED_BG)
                    .text_color(TEXT_INFO)
                    .font_weight(700)
            } else {
                props.text_color(TEXT_MUTED)
            };
            tree.text(list, format!("  {item}"), props);
        }
        Some(list)
    };

    // ---- input line with caret -------------------------------------------
    let input = tree.view(
        panel,
        NodeProps::new()
            .row()
            .align_items(AlignItems::Center)
            .gap(0.0)
            .width(Dimension::pct(100.0))
            .height(Dimension::dp(CONSOLE_INPUT_HEIGHT))
            .shrink(0.0)
            .padding_xy(6.0, 2.0)
            .background(INPUT_BG)
            .border(PANEL_BORDER, 1.0)
            .clip_children(true),
    );
    tree.text(
        input,
        "> ",
        NodeProps::new()
            .font_size(CONSOLE_FONT_SIZE)
            .font_weight(700)
            .text_color(PROMPT_COLOR)
            .text_wrap(TextWrap::NoWrap),
    );
    let cursor = model.cursor.min(model.input.len());
    let cursor = if model.input.is_char_boundary(cursor) {
        cursor
    } else {
        model
            .input
            .char_indices()
            .map(|(i, _)| i)
            .take_while(|&i| i < cursor)
            .last()
            .unwrap_or(0)
    };
    let before = &model.input[..cursor];
    if !before.is_empty() {
        tree.text(
            input,
            before.to_owned(),
            NodeProps::new()
                .font_size(CONSOLE_FONT_SIZE)
                .text_color(TEXT_INFO)
                .text_wrap(TextWrap::NoWrap),
        );
    }
    let caret = tree.view(
        input,
        NodeProps::new()
            .size(Dimension::dp(2.0), Dimension::dp(16.0))
            .shrink(0.0)
            .background(CURSOR_COLOR),
    );
    let after = &model.input[cursor..];
    if !after.is_empty() {
        tree.text(
            input,
            after.to_owned(),
            NodeProps::new()
                .font_size(CONSOLE_FONT_SIZE)
                .text_color(TEXT_INFO)
                .text_wrap(TextWrap::NoWrap),
        );
    }

    ConsoleNodes {
        panel,
        title,
        log,
        completion,
        input,
        cursor: caret,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_state() -> ConsoleUiState {
        let mut s = ConsoleUiState::new();
        s.open();
        s
    }

    #[test]
    fn toggle_and_escape_change_visibility() {
        let mut s = ConsoleUiState::new();
        assert!(!s.is_visible());
        assert_eq!(s.handle_input(ConsoleInput::Text("x".into())), ConsoleOutcome::Ignored);
        assert_eq!(s.handle_input(ConsoleInput::Toggle), ConsoleOutcome::Changed);
        assert!(s.is_visible());
        assert_eq!(s.handle_input(ConsoleInput::Toggle), ConsoleOutcome::Close);
        assert!(!s.is_visible());
        s.open();
        assert_eq!(s.handle_input(ConsoleInput::Escape), ConsoleOutcome::Close);
        assert!(!s.is_visible());
    }

    #[test]
    fn editing_moves_cursor_inserts_and_deletes() {
        let mut s = open_state();
        s.handle_input(ConsoleInput::Text("set r_exposure 1.5".into()));
        assert_eq!(s.buffer(), "set r_exposure 1.5");
        assert_eq!(s.cursor(), 18);
        s.handle_input(ConsoleInput::Home);
        assert_eq!(s.cursor(), 0);
        s.handle_input(ConsoleInput::Right);
        s.handle_input(ConsoleInput::Right);
        assert_eq!(s.cursor(), 2);
        s.handle_input(ConsoleInput::Backspace);
        assert_eq!(s.buffer(), "st r_exposure 1.5");
        assert_eq!(s.cursor(), 1);
        s.handle_input(ConsoleInput::Delete);
        assert_eq!(s.buffer(), "s r_exposure 1.5");
        s.handle_input(ConsoleInput::End);
        assert_eq!(s.cursor(), s.buffer().len());
        s.handle_input(ConsoleInput::Backspace);
        assert_eq!(s.buffer(), "s r_exposure 1.");
        s.handle_input(ConsoleInput::Backspace);
        s.handle_input(ConsoleInput::Backspace);
        assert_eq!(s.buffer(), "s r_exposure ");
        // Multi-byte characters delete by char, not byte.
        s.handle_input(ConsoleInput::Text("я".into()));
        assert_eq!(s.buffer(), "s r_exposure я");
        s.handle_input(ConsoleInput::Backspace);
        assert_eq!(s.buffer(), "s r_exposure ");
        assert_eq!(s.cursor(), s.buffer().len());
        // Control characters are dropped from text input.
        s.handle_input(ConsoleInput::Text("a\tb\u{7}".into()));
        assert_eq!(s.buffer(), "s r_exposure ab");
        // Left at 0 / Right at end clamp.
        s.handle_input(ConsoleInput::Home);
        s.handle_input(ConsoleInput::Left);
        assert_eq!(s.cursor(), 0);
        s.handle_input(ConsoleInput::End);
        s.handle_input(ConsoleInput::Right);
        assert_eq!(s.cursor(), s.buffer().len());
    }

    #[test]
    fn enter_submits_and_feeds_history() {
        let mut s = open_state();
        assert_eq!(s.handle_input(ConsoleInput::Enter), ConsoleOutcome::Changed);
        s.handle_input(ConsoleInput::Text("  set r_sky 0  ".into()));
        assert_eq!(
            s.handle_input(ConsoleInput::Enter),
            ConsoleOutcome::Submit("set r_sky 0".into())
        );
        assert_eq!(s.buffer(), "");
        assert_eq!(s.cursor(), 0);
        assert_eq!(s.history(), &["set r_sky 0".to_owned()]);
        s.handle_input(ConsoleInput::Text("set r_sky 0".into()));
        s.handle_input(ConsoleInput::Enter);
        assert_eq!(s.history().len(), 1, "consecutive duplicate not pushed");
        // History browsing: Up / Up / Down / Down restores the draft.
        s.handle_input(ConsoleInput::Text("set r_sky 0".into()));
        s.handle_input(ConsoleInput::Enter);
        s.handle_input(ConsoleInput::Text("toggle r_deferred".into()));
        s.handle_input(ConsoleInput::Enter);
        s.handle_input(ConsoleInput::Text("draft".into()));
        s.handle_input(ConsoleInput::Up);
        assert_eq!(s.buffer(), "toggle r_deferred");
        s.handle_input(ConsoleInput::Up);
        assert_eq!(s.buffer(), "set r_sky 0");
        s.handle_input(ConsoleInput::Up);
        assert_eq!(s.buffer(), "set r_sky 0", "clamped at the oldest entry");
        s.handle_input(ConsoleInput::Down);
        assert_eq!(s.buffer(), "toggle r_deferred");
        s.handle_input(ConsoleInput::Down);
        assert_eq!(s.buffer(), "draft", "past the newest -> draft");
        s.handle_input(ConsoleInput::Down);
        assert_eq!(s.buffer(), "draft");
        // History capacity trims the oldest entries.
        let mut s = ConsoleUiState::new();
        s.set_history_limit(2);
        s.load_history(["a", "b", "c", "d"]);
        assert_eq!(s.history(), &["c".to_owned(), "d".to_owned()]);
    }

    #[test]
    fn tab_completion_inserts_and_cycles() {
        let mut s = open_state();
        s.handle_input(ConsoleInput::Text("set r_sk".into()));
        s.set_completions(vec!["r_sky".into(), "r_sky_far".into()]);
        assert_eq!(s.handle_input(ConsoleInput::Tab), ConsoleOutcome::Changed);
        assert_eq!(s.buffer(), "set r_sky");
        assert_eq!(s.cursor(), s.buffer().len());
        assert_eq!(s.completion_index(), 1);
        s.handle_input(ConsoleInput::Tab);
        assert_eq!(s.buffer(), "set r_sky_far");
        assert_eq!(s.completion_index(), 0);
        s.handle_input(ConsoleInput::Tab);
        assert_eq!(s.buffer(), "set r_sky");
        // Token in the middle of a line completes in place.
        s.set_buffer("toggle r_def extra");
        s.handle_input(ConsoleInput::Home);
        for _ in 0..12 {
            s.handle_input(ConsoleInput::Right);
        }
        s.set_completions(vec!["r_deferred".into()]);
        s.handle_input(ConsoleInput::Tab);
        assert_eq!(s.buffer(), "toggle r_deferred extra");
        assert_eq!(s.cursor(), "toggle r_deferred".len());
        // Tab without candidates is a no-op.
        s.clear_completions();
        s.handle_input(ConsoleInput::Tab);
        assert_eq!(s.buffer(), "toggle r_deferred extra");
    }

    #[test]
    fn scroll_and_log_window_clamp() {
        let mut s = open_state();
        assert_eq!(ConsoleUiState::window(0, 10, 0), (0, 0));
        assert_eq!(ConsoleUiState::window(5, 10, 0), (0, 5));
        assert_eq!(ConsoleUiState::window(100, 10, 0), (90, 100));
        assert_eq!(ConsoleUiState::window(100, 10, 3), (87, 97));
        assert_eq!(ConsoleUiState::window(100, 10, 500), (0, 10), "clamped");
        s.scroll_up(4);
        assert_eq!(s.scroll(), 4);
        s.scroll_by(-2);
        assert_eq!(s.scroll(), 2);
        s.scroll_down(100);
        assert_eq!(s.scroll(), 0);
        s.handle_input(ConsoleInput::PageUp);
        assert_eq!(s.scroll(), s.page_lines);
        s.handle_input(ConsoleInput::PageDown);
        assert_eq!(s.scroll(), 0);
        // Submitting a line returns to the tail.
        s.scroll_up(7);
        s.handle_input(ConsoleInput::Text("echo hi".into()));
        s.handle_input(ConsoleInput::Enter);
        assert_eq!(s.scroll(), 0);
    }

    #[test]
    fn copy_and_paste_use_the_internal_clipboard() {
        let mut s = open_state();
        s.handle_input(ConsoleInput::Text("set r_sky 0".into()));
        s.handle_input(ConsoleInput::Copy);
        s.set_buffer("");
        s.handle_input(ConsoleInput::Paste(String::new()));
        assert_eq!(s.buffer(), "set r_sky 0");
        s.handle_input(ConsoleInput::Paste(" 1".into()));
        assert_eq!(s.buffer(), "set r_sky 0 1");
    }

    #[test]
    fn model_height_grows_with_rows_and_completions() {
        let mut model = ConsoleModel {
            title: "GWE console".into(),
            lines: vec![],
            rows: 10,
            input: "set ".into(),
            cursor: 4,
            completions: vec![],
            completion_index: 0,
            hints: "TAB complete".into(),
        };
        let base = model.panel_height();
        model.completions = vec!["r_sky".into(), "r_sky_far".into()];
        assert!(model.panel_height() > base);
        model.rows = 4;
        assert!(model.panel_height() < base + 2.0 * CONSOLE_ROW_HEIGHT + CONSOLE_GAP);
    }
}
