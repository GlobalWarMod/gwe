//! In-game console widget + editing state (plan 40 §2) on `gwe-ui`.
//!
//! * [`ConsoleUiState`] — plain editing state: input buffer + cursor, command
//!   history ring (Up/Down), suggestion popup (Tab; Up/Down once the player
//!   typed something), log scroll offset (PageUp/PageDown, wheel) and a small
//!   internal clipboard (Ctrl+C / Ctrl+V). [`ConsoleUiState::handle_input`]
//!   maps [`ConsoleInput`] events to [`ConsoleOutcome`]s; it never touches
//!   the game, CVars or files — `gwe-app`'s `console_app` feeds it.
//! * [`build_console`] — the retained-layout panel: bottom-anchored,
//!   translucent, full width (~`panel_height`), log lines coloured by
//!   [`ConsoleLineKind`], suggestion popup (candidate + detail tag), input
//!   line with a caret and a hint row. Closed console = nothing built (zero
//!   work).
//!
//! All sizes derive from [`ConsoleMetrics`] (`con_font_scale` × the base `dp`
//! values: font 14 dp, row 18 dp, ...) so the cvar scales the font, the rows
//! and the panel chrome together.
//!
//! # Up / Down / Tab / Enter rules
//!
//! * **History mode** — the input line is empty (only whitespace) or the
//!   player is browsing history (`history_index` is `Some`, i.e. recalled a
//!   line and did not edit it): Up/Down walk the command history as before,
//!   restoring the draft past the newest entry.
//! * **Suggestion mode** — the player typed something (buffer non-empty and
//!   not a recalled-history line): Up/Down move the popup highlight through
//!   the suggestion list (`arrow_selected` = true), the buffer text stays
//!   unchanged; the highlight wraps (Up from the first wraps to the last,
//!   Down from the last wraps to the first). Typing any character resets the
//!   highlight to the first row and leaves suggestion mode.
//! * **Tab** — replaces the word before the cursor with the highlighted
//!   suggestion and advances the highlight (cycling over the list). When the
//!   list is empty Tab is a no-op.
//! * **Enter** — when a suggestion was highlighted with Up/Down
//!   (`arrow_selected`), it is applied to the line first (same replacement as
//!   Tab, without advancing) and the resulting line is submitted; otherwise
//!   the typed line is submitted verbatim.
//! * **Escape** closes the console; `open` / `close` reset the suggestion
//!   selection.

use crate::style::{Color, TextWrap};
use crate::tree::{AlignItems, Anchor, AnchorH, AnchorV, NodeId, NodeProps, UiTree};
use crate::units::Dimension;

/// Base font size of every console text node at `con_font_scale = 1.0` in `dp`.
pub const CONSOLE_FONT_SIZE: f32 = 14.0;
/// Base height of one log / completion row at scale 1.0 in `dp`.
pub const CONSOLE_ROW_HEIGHT: f32 = 18.0;
/// Base header (title + hints) height at scale 1.0 in `dp`.
pub const CONSOLE_HEADER_HEIGHT: f32 = 20.0;
/// Base input line height at scale 1.0 in `dp`.
pub const CONSOLE_INPUT_HEIGHT: f32 = 26.0;
/// Base hint line height at scale 1.0 in `dp`.
pub const CONSOLE_HINT_HEIGHT: f32 = 18.0;
/// Base panel inner padding at scale 1.0 in `dp`.
pub const CONSOLE_PADDING: f32 = 10.0;
/// Base gap between panel rows at scale 1.0 in `dp`.
pub const CONSOLE_GAP: f32 = 4.0;
/// Smallest accepted `con_font_scale` (0.6).
pub const MIN_CONSOLE_FONT_SCALE: f32 = 0.6;
/// Largest accepted `con_font_scale` (2.5).
pub const MAX_CONSOLE_FONT_SCALE: f32 = 2.5;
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

/// One completion candidate: the text Tab inserts and a short detail tag
/// shown next to it in the popup (kind / range / current value / command
/// help).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Suggestion {
    /// Candidate text inserted by Tab / Enter.
    pub text: String,
    /// One-line detail tag (may be empty).
    pub detail: String,
}

impl Suggestion {
    /// Candidate with its detail tag.
    pub fn new(text: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            detail: detail.into(),
        }
    }
}

/// Scaled panel metrics derived from `con_font_scale` (base `dp` values ×
/// scale, clamped to [`MIN_CONSOLE_FONT_SCALE`]`..=[`MAX_CONSOLE_FONT_SCALE`]`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ConsoleMetrics {
    /// Effective scale (`0.6..=2.5`; `1.0` for invalid/zero input).
    pub scale: f32,
    /// Text font size in `dp` (`14 × scale`).
    pub font_size: f32,
    /// Log / completion row height in `dp` (`18 × scale`).
    pub row_height: f32,
    /// Header height in `dp` (`20 × scale`).
    pub header_height: f32,
    /// Command input line height in `dp` (`26 × scale`).
    pub input_height: f32,
    /// Hint / footer line height in `dp` (`18 × scale`).
    pub hint_height: f32,
    /// Panel inner padding in `dp` (`10 × scale`).
    pub padding: f32,
    /// Row gap in `dp` (`4 × scale`).
    pub gap: f32,
}

impl ConsoleMetrics {
    /// Clamps a raw `con_font_scale` value (`NaN`/`<= 0` → `1.0`).
    pub fn sanitize_scale(scale: f32) -> f32 {
        if !scale.is_finite() || scale <= 0.0 {
            1.0
        } else {
            scale.clamp(MIN_CONSOLE_FONT_SCALE, MAX_CONSOLE_FONT_SCALE)
        }
    }

    /// Metrics for a raw `con_font_scale` value.
    pub fn from_font_scale(scale: f32) -> Self {
        let scale = Self::sanitize_scale(scale);
        Self {
            scale,
            font_size: CONSOLE_FONT_SIZE * scale,
            row_height: CONSOLE_ROW_HEIGHT * scale,
            header_height: CONSOLE_HEADER_HEIGHT * scale,
            input_height: CONSOLE_INPUT_HEIGHT * scale,
            hint_height: CONSOLE_HINT_HEIGHT * scale,
            padding: CONSOLE_PADDING * scale,
            gap: CONSOLE_GAP * scale,
        }
    }

    /// Vertical chrome of the command console in `dp` (everything except the
    /// log rows and the completion popup): padding + header + input + hint +
    /// 3 gaps.
    pub fn command_chrome(&self) -> f32 {
        self.padding * 2.0 + self.header_height + self.input_height + self.hint_height + 3.0 * self.gap
    }

    /// Vertical chrome of the read-only log window in `dp` (padding +
    /// header + 1 gap).
    pub fn log_chrome(&self) -> f32 {
        self.padding * 2.0 + self.header_height + self.gap
    }
}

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
    completions: Vec<Suggestion>,
    completion_index: usize,
    /// A suggestion was explicitly highlighted with Up/Down (Enter applies
    /// it to the line first).
    arrow_selected: bool,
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
            arrow_selected: false,
            clipboard: String::new(),
            page_lines: CONSOLE_PAGE_LINES,
        }
    }

    /// Whether the console is open (closed = zero work).
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Opens the console (clears the scroll offset and suggestion selection).
    pub fn open(&mut self) {
        self.visible = true;
        self.scroll = 0;
        self.completion_index = 0;
        self.arrow_selected = false;
    }

    /// Closes the console and clears transient popup state.
    pub fn close(&mut self) {
        self.visible = false;
        self.completions.clear();
        self.completion_index = 0;
        self.arrow_selected = false;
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

    /// Current suggestion candidates (text + detail tag).
    pub fn completions(&self) -> &[Suggestion] {
        &self.completions
    }

    /// Index of the highlighted candidate (the one the next Tab inserts).
    pub fn completion_index(&self) -> usize {
        self.completion_index
    }

    /// Whether a suggestion was explicitly highlighted with Up/Down (Enter
    /// applies it to the line before submitting).
    pub fn suggestion_selected(&self) -> bool {
        self.arrow_selected
    }

    /// Replaces the input line and puts the cursor at the end.
    pub fn set_buffer(&mut self, text: &str) {
        self.buffer = text.chars().filter(|c| !c.is_control()).collect();
        self.cursor = self.buffer.len();
        self.history_index = None;
        self.completions.clear();
        self.completion_index = 0;
        self.arrow_selected = false;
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

    /// Sets the suggestion candidates (resets the highlight to the first row
    /// and leaves Up/Down suggestion mode).
    pub fn set_completions(&mut self, items: Vec<Suggestion>) {
        self.completions = items;
        self.completion_index = 0;
        self.arrow_selected = false;
    }

    /// Drops the suggestion popup (and its selection).
    pub fn clear_completions(&mut self) {
        self.completions.clear();
        self.completion_index = 0;
        self.arrow_selected = false;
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
        // Typing leaves suggestion mode and resets the highlight.
        self.completion_index = 0;
        self.arrow_selected = false;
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
        self.arrow_selected = false;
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
        self.arrow_selected = false;
    }

    /// Start of the word before the cursor (for Tab completion): the byte
    /// index right after the last Unicode whitespace of `buffer[..cursor]`.
    /// The search walks characters backwards and advances by the whitespace
    /// character's own UTF-8 length, so the index is a valid char boundary
    /// even for multi-byte whitespace (U+00A0, U+2003, ...); `None` for a
    /// cursor that is out of range or not on a char boundary.
    fn token_start(&self) -> Option<usize> {
        if self.cursor > self.buffer.len() || !self.buffer.is_char_boundary(self.cursor) {
            return None;
        }
        Some(
            self.buffer[..self.cursor]
                .char_indices()
                .rev()
                .find(|(_, ch)| ch.is_whitespace())
                .map(|(i, ch)| i + ch.len_utf8())
                .unwrap_or(0),
        )
    }

    /// Replaces the word before the cursor with `completions[index]`; returns
    /// `true` when a candidate was applied.
    fn apply_completion(&mut self, index: usize) -> bool {
        if self.completions.is_empty() {
            return false;
        }
        let index = index % self.completions.len();
        let candidate = self.completions[index].text.clone();
        let Some(start) = self.token_start() else {
            return false;
        };
        self.buffer.replace_range(start..self.cursor, &candidate);
        self.cursor = start + candidate.len();
        self.history_index = None;
        true
    }

    /// Replaces the word before the cursor with the highlighted suggestion
    /// and advances the highlight for the next Tab (cycles through
    /// candidates); leaves Up/Down suggestion mode.
    fn tab_complete(&mut self) {
        let index = self.completion_index % self.completions.len().max(1);
        if self.apply_completion(index) {
            self.completion_index = (index + 1) % self.completions.len();
            self.arrow_selected = false;
        }
    }

    /// Whether Up/Down should walk the history rather than the suggestions:
    /// the buffer is empty (only whitespace) or a history line is being
    /// browsed without edits.
    fn in_history_mode(&self) -> bool {
        self.history_index.is_some() || self.buffer.trim().is_empty()
    }

    /// Up/Down in suggestion mode: moves the highlight with wrap-around
    /// (`step = -1` up, `+1` down), the buffer text stays unchanged.
    fn move_suggestion(&mut self, step: i32) {
        let len = self.completions.len();
        if len == 0 {
            return;
        }
        let index = if !self.arrow_selected {
            self.arrow_selected = true;
            if step < 0 {
                len - 1
            } else {
                0
            }
        } else {
            let current = self.completion_index % len;
            if step < 0 {
                (current + len - 1) % len
            } else {
                (current + 1) % len
            }
        };
        self.completion_index = index;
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
                // A suggestion highlighted with Up/Down is applied to the
                // line first (same replacement as Tab, no advance), then the
                // resulting line is submitted.
                if self.arrow_selected && !self.completions.is_empty() {
                    let index = self.completion_index % self.completions.len();
                    let _ = self.apply_completion(index);
                }
                let line = self.buffer.trim().to_owned();
                self.buffer.clear();
                self.cursor = 0;
                self.history_index = None;
                self.draft.clear();
                self.completions.clear();
                self.completion_index = 0;
                self.arrow_selected = false;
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
                self.completion_index = 0;
                self.arrow_selected = false;
                ConsoleOutcome::Changed
            }
            ConsoleInput::Delete => {
                if self.cursor < self.buffer.len() {
                    let next = self.next_boundary();
                    self.buffer.replace_range(self.cursor..next, "");
                    self.history_index = None;
                }
                self.completion_index = 0;
                self.arrow_selected = false;
                ConsoleOutcome::Changed
            }
            ConsoleInput::Left => {
                self.cursor = self.prev_boundary();
                self.completion_index = 0;
                self.arrow_selected = false;
                ConsoleOutcome::Changed
            }
            ConsoleInput::Right => {
                self.cursor = self.next_boundary();
                self.completion_index = 0;
                self.arrow_selected = false;
                ConsoleOutcome::Changed
            }
            ConsoleInput::Home => {
                self.cursor = 0;
                self.completion_index = 0;
                self.arrow_selected = false;
                ConsoleOutcome::Changed
            }
            ConsoleInput::End => {
                self.cursor = self.buffer.len();
                self.completion_index = 0;
                self.arrow_selected = false;
                ConsoleOutcome::Changed
            }
            ConsoleInput::Up => {
                // History when the line is empty / browsing history,
                // suggestion highlight otherwise (buffer unchanged).
                if self.in_history_mode() {
                    self.history_prev();
                } else {
                    self.move_suggestion(-1);
                }
                ConsoleOutcome::Changed
            }
            ConsoleInput::Down => {
                if self.in_history_mode() {
                    self.history_next();
                } else {
                    self.move_suggestion(1);
                }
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
                self.arrow_selected = false;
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
    /// Suggestion candidates (empty = no popup).
    pub completions: Vec<Suggestion>,
    /// Highlighted suggestion index.
    pub completion_index: usize,
    /// Hint row caption.
    pub hints: String,
    /// Raw `con_font_scale` (sanitized by [`ConsoleMetrics::sanitize_scale`];
    /// `0.0` / non-finite behaves as `1.0`).
    pub font_scale: f32,
}

impl ConsoleModel {
    /// Scaled panel metrics (`con_font_scale`).
    pub fn metrics(&self) -> ConsoleMetrics {
        ConsoleMetrics::from_font_scale(self.font_scale)
    }

    /// Text font size in `dp` (`CONSOLE_FONT_SIZE × clamped scale`).
    pub fn font_size(&self) -> f32 {
        self.metrics().font_size
    }

    /// Log row height in `dp` (`CONSOLE_ROW_HEIGHT × clamped scale`).
    pub fn row_height(&self) -> f32 {
        self.metrics().row_height
    }

    /// Panel height in `dp` for the log rows and suggestion popup.
    pub fn panel_height(&self) -> f32 {
        let m = self.metrics();
        let popup_rows = self.completions.len().min(CONSOLE_MAX_COMPLETIONS);
        let popup = if popup_rows == 0 {
            0.0
        } else {
            popup_rows as f32 * m.row_height + m.gap
        };
        m.command_chrome() + self.rows as f32 * m.row_height + popup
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
    let m = model.metrics();
    let panel = tree.view(
        parent,
        NodeProps::new()
            .anchor(Anchor::new(AnchorH::Left, AnchorV::Bottom))
            .size(Dimension::pct(100.0), Dimension::dp(model.panel_height()))
            .column()
            .gap(m.gap)
            .padding(m.padding)
            .background(PANEL_BG)
            .border(PANEL_BORDER, 1.0),
    );

    // ---- header: title + key hints ---------------------------------------
    let header = tree.view(
        panel,
        NodeProps::new()
            .row()
            .gap(12.0 * m.scale)
            .align_items(AlignItems::Center)
            .width(Dimension::pct(100.0))
            .height(Dimension::dp(m.header_height))
            .shrink(0.0),
    );
    let title = tree.text(
        header,
        model.title.clone(),
        NodeProps::new()
            .font_size(m.font_size)
            .font_weight(700)
            .text_color(TITLE_COLOR)
            .text_wrap(TextWrap::NoWrap),
    );
    tree.text(
        header,
        model.hints.clone(),
        NodeProps::new()
            .grow(1.0)
            .font_size(m.font_size)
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
                .height(Dimension::dp(m.row_height))
                .shrink(0.0)
                .font_size(m.font_size)
                .text_color(line.kind.color())
                .ellipsis(true)
                .max_lines(1)
                .text_wrap(TextWrap::NoWrap),
        );
    }

    // ---- suggestion popup -------------------------------------------------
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
                .height(Dimension::dp(visible as f32 * m.row_height))
                .shrink(0.0)
                .background(POPUP_BG)
                .border(PANEL_BORDER, 1.0)
                .clip_children(true),
        );
        for (index, item) in model.completions.iter().take(visible).enumerate() {
            let mut props = NodeProps::new()
                .width(Dimension::pct(100.0))
                .height(Dimension::dp(m.row_height))
                .shrink(0.0)
                .font_size(m.font_size)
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
            let label = if item.detail.is_empty() {
                format!("  {}", item.text)
            } else {
                format!("  {}  {}", item.text, item.detail)
            };
            tree.text(list, label, props);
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
            .height(Dimension::dp(m.input_height))
            .shrink(0.0)
            .padding_xy(6.0 * m.scale, 2.0 * m.scale)
            .background(INPUT_BG)
            .border(PANEL_BORDER, 1.0)
            .clip_children(true),
    );
    tree.text(
        input,
        "> ",
        NodeProps::new()
            .font_size(m.font_size)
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
                .font_size(m.font_size)
                .text_color(TEXT_INFO)
                .text_wrap(TextWrap::NoWrap),
        );
    }
    let caret = tree.view(
        input,
        NodeProps::new()
            .size(Dimension::dp(2.0 * m.scale), Dimension::dp(16.0 * m.scale))
            .shrink(0.0)
            .background(CURSOR_COLOR),
    );
    let after = &model.input[cursor..];
    if !after.is_empty() {
        tree.text(
            input,
            after.to_owned(),
            NodeProps::new()
                .font_size(m.font_size)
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
