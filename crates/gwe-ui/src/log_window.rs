//! Read-only log window widget + state (Shift+Backquote) on `gwe-ui`.
//!
//! * [`LogWindowState`] — plain state: visible, scroll offset (lines up from
//!   the tail), PageUp/PageDown step. No editing: the window only displays
//!   the engine's captured log records (see `gwe-app::console_app` and
//!   `log_capture`).
//! * [`build_log_window`] — retained-layout panel with the same geometry and
//!   colours as the command console ([`crate::console`]): bottom-anchored,
//!   translucent, full width, title `Log`, lines coloured by
//!   [`LogLineKind`], hint row in the header. Closed = nothing built.
//!
//! Sizes scale with `con_font_scale` through [`ConsoleMetrics`].

use crate::console::{ConsoleMetrics, ConsoleUiState};
use crate::style::{Color, TextWrap};
use crate::tree::{AlignItems, Anchor, AnchorH, AnchorV, NodeId, NodeProps, UiTree};
use crate::units::Dimension;

/// Window title of the read-only log window.
pub const LOG_WINDOW_TITLE: &str = "Log";
/// Default PageUp/PageDown step in log lines.
pub const LOG_WINDOW_PAGE_LINES: usize = 10;

const PANEL_BG: Color = Color::from_rgba8(8, 10, 14, 224);
const PANEL_BORDER: Color = Color::from_rgba8(70, 80, 96, 255);
const TITLE_COLOR: Color = Color::from_rgba8(224, 192, 96, 255);
const TEXT_INFO: Color = Color::from_rgba8(200, 206, 216, 255);
const TEXT_MUTED: Color = Color::from_rgba8(148, 156, 170, 255);
const TEXT_DEBUG: Color = Color::from_rgba8(124, 134, 152, 255);
const TEXT_WARN: Color = Color::from_rgba8(236, 188, 90, 255);
const TEXT_ERROR: Color = Color::from_rgba8(238, 110, 110, 255);

/// Severity of a log window line (selects the text colour).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLineKind {
    /// `log::Level::Error` / panics — red.
    Error,
    /// `log::Level::Warn` — amber.
    Warn,
    /// `log::Level::Info` — normal text colour.
    Info,
    /// `log::Level::Debug` — muted.
    Debug,
    /// `log::Level::Trace` — dimmer.
    Trace,
}

impl LogLineKind {
    /// Text colour of the line.
    pub fn color(self) -> Color {
        match self {
            LogLineKind::Error => TEXT_ERROR,
            LogLineKind::Warn => TEXT_WARN,
            LogLineKind::Info => TEXT_INFO,
            LogLineKind::Debug => TEXT_DEBUG,
            LogLineKind::Trace => TEXT_MUTED,
        }
    }

    /// Upper-case level tag (`ERROR`, `WARN`, `INFO`, `DEBUG`, `TRACE`).
    pub fn label(self) -> &'static str {
        match self {
            LogLineKind::Error => "ERROR",
            LogLineKind::Warn => "WARN",
            LogLineKind::Info => "INFO",
            LogLineKind::Debug => "DEBUG",
            LogLineKind::Trace => "TRACE",
        }
    }
}

/// One line of the log window (a single physical line of a log record;
/// multi-line messages are split by the capture sink).
#[derive(Clone, Debug, PartialEq)]
pub struct LogWindowLine {
    /// Full display text (already includes time / level / target prefix).
    pub text: String,
    /// Severity / colour.
    pub kind: LogLineKind,
}

impl LogWindowLine {
    /// Builds a line.
    pub fn new(text: impl Into<String>, kind: LogLineKind) -> Self {
        Self {
            text: text.into(),
            kind,
        }
    }
}

/// State of the read-only log window.
#[derive(Clone, Debug)]
pub struct LogWindowState {
    visible: bool,
    scroll: usize,
    /// PageUp/PageDown step in lines.
    pub page_lines: usize,
}

impl Default for LogWindowState {
    fn default() -> Self {
        Self::new()
    }
}

impl LogWindowState {
    /// Closed log window.
    pub fn new() -> Self {
        Self {
            visible: false,
            scroll: 0,
            page_lines: LOG_WINDOW_PAGE_LINES,
        }
    }

    /// Whether the log window is open.
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Opens the log window (follows the tail).
    pub fn open(&mut self) {
        self.visible = true;
        self.scroll = 0;
    }

    /// Closes the log window.
    pub fn close(&mut self) {
        self.visible = false;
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

    /// Lines scrolled up from the tail (`0` = follow newest).
    pub fn scroll(&self) -> usize {
        self.scroll
    }

    /// Scrolls up (towards older lines) by `n` lines.
    pub fn scroll_up(&mut self, n: usize) {
        self.scroll = self.scroll.saturating_add(n);
    }

    /// Scrolls down (towards newer lines) by `n` lines, clamped at the tail.
    pub fn scroll_down(&mut self, n: usize) {
        self.scroll = self.scroll.saturating_sub(n);
    }

    /// Scrolls by `delta` lines (positive = older lines).
    pub fn scroll_by(&mut self, delta: i32) {
        if delta >= 0 {
            self.scroll_up(delta as usize);
        } else {
            self.scroll_down(delta.unsigned_abs() as usize);
        }
    }

    /// Scrolls to the oldest visible page (`total` lines, `rows` visible).
    pub fn scroll_to_top(&mut self, total: usize, rows: usize) {
        self.scroll = total.saturating_sub(rows);
    }

    /// Scrolls back to the newest line.
    pub fn scroll_to_bottom(&mut self) {
        self.scroll = 0;
    }

    /// Byte-free line range `(start, end)` of the window to draw (same
    /// clamping as the command console log).
    pub fn window(&self, total: usize, rows: usize) -> (usize, usize) {
        ConsoleUiState::window(total, rows, self.scroll)
    }
}

/// Log window model passed to [`build_log_window`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LogWindowModel {
    /// Panel title (`"Log"`).
    pub title: String,
    /// Lines to draw (already windowed to `rows`, oldest first).
    pub lines: Vec<LogWindowLine>,
    /// Visible rows.
    pub rows: usize,
    /// Header hint caption (line count / key hints).
    pub hints: String,
    /// Raw `con_font_scale` (sanitized by [`ConsoleMetrics::sanitize_scale`]).
    pub font_scale: f32,
}

impl LogWindowModel {
    /// Scaled panel metrics (`con_font_scale`).
    pub fn metrics(&self) -> ConsoleMetrics {
        ConsoleMetrics::from_font_scale(self.font_scale)
    }

    /// Text font size in `dp`.
    pub fn font_size(&self) -> f32 {
        self.metrics().font_size
    }

    /// Log row height in `dp`.
    pub fn row_height(&self) -> f32 {
        self.metrics().row_height
    }

    /// Panel height in `dp` (chrome + visible log rows).
    pub fn panel_height(&self) -> f32 {
        let m = self.metrics();
        m.log_chrome() + self.rows as f32 * m.row_height
    }
}

/// Node ids created by [`build_log_window`].
#[derive(Clone, Debug, PartialEq)]
pub struct LogWindowNodes {
    pub panel: NodeId,
    pub title: NodeId,
    pub log: NodeId,
}

/// Builds the log window into `parent` (normally `tree.root()`): same panel
/// geometry/style as `build_console` (bottom anchored, full width,
/// translucent), read-only lines coloured by level.
pub fn build_log_window(
    tree: &mut UiTree,
    parent: NodeId,
    model: &LogWindowModel,
) -> LogWindowNodes {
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
    LogWindowNodes { panel, title, log }
}
