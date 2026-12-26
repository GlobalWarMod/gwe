//! Widget data models plus input/action types for the UI-3 widget layer.
//!
//! Everything here is plain POD/data: widget state lives on [`UiTree`]
//! nodes (see `tree::NodeKind`), while events ([`UiEvent`]) and actions
//! ([`UiAction`]) are the application-facing contract (no `gwe-platform`
//! dependency; `gwe-app` maps platform input onto [`UiEvent`]).
//!
//! [`UiTree`]: crate::tree::UiTree

use crate::fields::TextInput;
use crate::style::Color;
use crate::tree::NodeId;
use crate::units::Rect;

/// Mouse button carried by pointer events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
}

/// Keyboard keys understood by the UI input layer.
///
/// `BackTab` is emitted for Shift+Tab (avoids a modifier field on the
/// event so the event stays POD/copyable).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiKey {
    Tab,
    BackTab,
    Enter,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Space,
}

/// Input event fed to [`UiTree::handle_event`](crate::tree::UiTree::handle_event).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UiEvent {
    /// Pointer position in physical pixels (top-left origin).
    PointerMove { x: f32, y: f32 },
    PointerDown { button: PointerButton },
    PointerUp { button: PointerButton },
    /// Wheel delta in design units (`dp`); positive scrolls down.
    Wheel { delta_y: f32 },
    Key { key: UiKey, pressed: bool },
    /// Text-editing input for the focused `EditBox` node: typed characters and
    /// editing keys that have no [`UiKey`] equivalent (Backspace, Delete,
    /// Home, End, Clear). See [`TextInput`].
    Text(TextInput),
    /// Window/app lost focus: clears hover/pressed/focus.
    FocusLost,
}
/// Outcome of feeding one [`UiEvent`] into
/// [`UiTree::handle_event`](crate::tree::UiTree::handle_event) (plan 54 UI1).
///
/// `consumed` is decided by the tree from its own input state (hit-test,
/// focus, modal stack) and never from the number of listeners or whether a
/// callback succeeded: while it is `true` the host must not fall through to
/// gameplay, cursor-capture changes or the explicit exit path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiEventResult {
    /// The UI layer handled the event: a widget received the press/release,
    /// the pointer is over a widget, focus moved, a popup closed, an
    /// `EditBox` was cancelled/submitted, or a modal was dismissed.
    pub consumed: bool,
    /// Actions queued by this event (drained by `take_actions`).
    pub actions: usize,
    /// Widget events queued by this event (drained by `take_widget_events`).
    pub widget_events: usize,
}

/// Action emitted by the tree while handling events.
///
/// Drained with [`UiTree::take_actions`](crate::tree::UiTree::take_actions)
/// or inspected via [`UiTree::actions`](crate::tree::UiTree::actions).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UiAction {
    /// Button clicked (pointer release inside, Enter or Space on focus).
    Click(NodeId),
    /// Slider value or other numeric value changed.
    ValueChanged(NodeId, f32),
    /// Checkbox toggled.
    Checked(NodeId, bool),
    /// Tabs active index changed.
    TabChanged(NodeId, u32),
    /// Scroll container / virtual list scrolled.
    Scrolled(NodeId),
    /// Keyboard focus moved (or cleared).
    FocusChanged(Option<NodeId>),
    /// Virtual list row activated (click / Enter).
    RowClicked(NodeId, u32),
    /// Escape pressed while a modal was open (app should close it).
    Dismiss(NodeId),
}

/// Scroll container data. Children are clipped to the node rect, shifted by
/// `offset` (vertical) or `offset_x` (when `horizontal`) and a thin
/// scrollbar is drawn when content overflows; the scrollbar thumb can be
/// dragged with the pointer (see `dragging` / `drag_grab` /
/// `drag_start_offset`).
#[derive(Clone, Debug, PartialEq)]
pub struct ScrollData {
    /// Vertical offset in design units (`dp`), clamped to the content range
    /// by the layout pass.
    pub offset: f32,
    /// Horizontal offset in design units (`dp`), used when `horizontal` is
    /// set (clamped to the content width by the layout pass).
    pub offset_x: f32,
    /// Draw a thin scrollbar when content is larger than the viewport.
    pub scrollbar: bool,
    /// Scroll along X instead of Y: the layout measures content width and
    /// the `Wheel` event scrolls `offset_x`.
    pub horizontal: bool,
    /// True while the pointer drags the scrollbar thumb / track.
    pub dragging: bool,
    /// Pointer offset from the thumb centre at drag start (physical pixels).
    pub drag_grab: f32,
    /// Scroll offset (`dp`) captured at drag start.
    pub drag_start_offset: f32,
}

impl Default for ScrollData {
    fn default() -> Self {
        Self {
            offset: 0.0,
            offset_x: 0.0,
            scrollbar: true,
            horizontal: false,
            dragging: false,
            drag_grab: 0.0,
            drag_start_offset: 0.0,
        }
    }
}

impl ScrollData {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn offset(mut self, dp: f32) -> Self {
        self.offset = dp;
        self
    }
    /// Horizontal scroll offset in `dp` (used with [`ScrollData::horizontal`]).
    pub fn offset_x(mut self, dp: f32) -> Self {
        self.offset_x = dp;
        self
    }
    pub fn scrollbar(mut self, on: bool) -> Self {
        self.scrollbar = on;
        self
    }
    /// Horizontal scrolling container (`offset_x` + content width).
    pub fn horizontal(mut self, on: bool) -> Self {
        self.horizontal = on;
        self
    }
    /// Offset that applies on the active axis (`offset_x` for horizontal,
    /// `offset` otherwise).
    #[inline]
    pub fn active_offset(&self) -> f32 {
        if self.horizontal {
            self.offset_x
        } else {
            self.offset
        }
    }
    /// Mutable active-axis offset (`offset_x` for horizontal, `offset`
    /// otherwise).
    #[inline]
    pub fn active_offset_mut(&mut self) -> &mut f32 {
        if self.horizontal {
            &mut self.offset_x
        } else {
            &mut self.offset
        }
    }
}

/// Metrics of one [`VirtualListData`] at a given rect/scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VirtualListMetrics {
    /// Row height in physical pixels.
    pub row_height_px: f32,
    /// Clamped scroll offset in physical pixels.
    pub offset_px: f32,
    /// Maximum scroll offset (`content - viewport`), pixels.
    pub max_offset_px: f32,
    /// Total content height in pixels (`rows * row_height`).
    pub content_px: f32,
    /// First row rendered (including overscan).
    pub first_row: usize,
    /// One-past-last row rendered (including overscan, exclusive).
    pub last_row: usize,
    /// Total number of rows in the model.
    pub total_rows: usize,
}

/// Virtualised list: only rows visible in the viewport (plus `overscan`) are
/// laid out/drawn; the model is a `Vec<String>` (owned by the node).
#[derive(Clone, Debug, PartialEq)]
pub struct VirtualListData {
    pub items: Vec<String>,
    /// Fixed row height in `dp`.
    pub row_height: f32,
    /// Vertical scroll offset in `dp`.
    pub offset: f32,
    /// Selected row index.
    pub selected: Option<u32>,
    /// Extra rows drawn above/below the viewport.
    pub overscan: u32,
    /// Row under the pointer (maintained by pointer events).
    pub hover: Option<u32>,
    /// Row label font size in `dp`.
    pub font_size: f32,
}

impl VirtualListData {
    pub fn new(items: Vec<String>, row_height: f32) -> Self {
        Self {
            items,
            row_height,
            offset: 0.0,
            selected: None,
            overscan: 0,
            hover: None,
            font_size: 14.0,
        }
    }

    pub fn row_height(mut self, dp: f32) -> Self {
        self.row_height = dp;
        self
    }
    pub fn offset(mut self, dp: f32) -> Self {
        self.offset = dp;
        self
    }
    pub fn selected(mut self, row: Option<u32>) -> Self {
        self.selected = row;
        self
    }
    pub fn overscan(mut self, rows: u32) -> Self {
        self.overscan = rows;
        self
    }
    pub fn font_size(mut self, dp: f32) -> Self {
        self.font_size = dp;
        self
    }

    /// Compute visible row range and clamped offset for `rect`/`scale`.
    pub fn metrics(&self, rect: Rect, scale: f32) -> VirtualListMetrics {
        let row_px = (self.row_height.max(0.5)) * scale;
        let total = self.items.len();
        let content_px = total as f32 * row_px;
        let max_offset_px = (content_px - rect.h).max(0.0);
        let offset_px = (self.offset.max(0.0) * scale).min(max_offset_px);
        if total == 0 || rect.h <= 0.0 {
            return VirtualListMetrics {
                row_height_px: row_px,
                offset_px,
                max_offset_px,
                content_px,
                first_row: 0,
                last_row: 0,
                total_rows: total,
            };
        }
        let first = ((offset_px / row_px).floor() as usize).min(total);
        let last = (((offset_px + rect.h) / row_px).ceil() as usize).min(total);
        let over = self.overscan as usize;
        VirtualListMetrics {
            row_height_px: row_px,
            offset_px,
            max_offset_px,
            content_px,
            first_row: first.saturating_sub(over),
            last_row: (last + over).min(total),
            total_rows: total,
        }
    }

    /// Row index under a pointer y coordinate (physical pixels).
    pub fn row_at(&self, rect: Rect, scale: f32, y: f32) -> Option<u32> {
        let m = self.metrics(rect, scale);
        if m.total_rows == 0 || y < rect.y || y >= rect.bottom() || m.row_height_px <= 0.0 {
            return None;
        }
        let local = y - rect.y + m.offset_px;
        let row = (local / m.row_height_px).floor();
        if row < 0.0 {
            return None;
        }
        let row = row as usize;
        if row < m.total_rows {
            Some(row as u32)
        } else {
            None
        }
    }
}

/// Slider: `value` in `min..=max`, dragged with the pointer or adjusted with
/// arrow keys while focused.
#[derive(Clone, Debug, PartialEq)]
pub struct SliderData {
    pub min: f32,
    pub max: f32,
    pub value: f32,
    /// Quantisation step (`0` = continuous).
    pub step: f32,
    /// True while the pointer drags the thumb.
    pub dragging: bool,
}

impl SliderData {
    pub fn new(min: f32, max: f32, value: f32) -> Self {
        let (min, max) = if min <= max { (min, max) } else { (max, min) };
        let mut s = Self {
            min,
            max,
            value,
            step: 0.0,
            dragging: false,
        };
        s.value = s.clamp(value);
        s
    }
    pub fn step(mut self, step: f32) -> Self {
        self.step = step.max(0.0);
        self
    }

    /// Clamp and quantise a candidate value.
    pub fn clamp(&self, v: f32) -> f32 {
        if !v.is_finite() {
            return self.value.clamp(self.min, self.max);
        }
        let mut v = v.clamp(self.min, self.max);
        if self.step > 0.0 {
            let steps = ((v - self.min) / self.step).round();
            v = (self.min + steps * self.step).clamp(self.min, self.max);
        }
        v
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
}

/// Checkbox with an inline label.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckboxData {
    pub label: String,
    pub checked: bool,
}

impl CheckboxData {
    pub fn new(label: impl Into<String>, checked: bool) -> Self {
        Self {
            label: label.into(),
            checked,
        }
    }
}

/// Row of tab headers. The active tab is highlighted; clicking a tab (or
/// Left/Right while focused) switches `active`.
#[derive(Clone, Debug, PartialEq)]
pub struct TabsData {
    pub tabs: Vec<String>,
    pub active: u32,
    /// Tab bar height in `dp` (intrinsic height when the flex height is auto).
    pub tab_height: f32,
    /// Tab under the pointer (maintained by pointer events).
    pub hover: Option<u32>,
}

impl TabsData {
    pub fn new(tabs: Vec<String>, active: u32) -> Self {
        let active = if tabs.is_empty() {
            0
        } else {
            active.min(tabs.len() as u32 - 1)
        };
        Self {
            tabs,
            active,
            tab_height: 32.0,
            hover: None,
        }
    }
    pub fn tab_height(mut self, dp: f32) -> Self {
        self.tab_height = dp;
        self
    }

    /// Tab index under pointer x (physical pixels).
    pub fn tab_at(&self, rect: Rect, x: f32) -> Option<u32> {
        let n = self.tabs.len();
        if n == 0 || rect.w <= 0.0 || x < rect.x || x >= rect.right() {
            return None;
        }
        let w = rect.w / n as f32;
        let idx = ((x - rect.x) / w).floor();
        if idx < 0.0 {
            return None;
        }
        let idx = idx as usize;
        if idx < n {
            Some(idx as u32)
        } else {
            None
        }
    }
}

/// Modal/overlay layer: paints a backdrop over everything below, draws its
/// subtree on top and intercepts all pointer input while `open`.
#[derive(Clone, Debug, PartialEq)]
pub struct ModalData {
    pub open: bool,
    /// Backdrop colour (alpha = darkness); default black 60%.
    pub backdrop: Color,
    /// When true the backdrop fades in via [`UiTree::advance`] (0 -> 1 over
    /// ~0.12 s); when false it is drawn at full alpha immediately.
    pub animated: bool,
    /// Emit [`UiAction::Dismiss`] when the backdrop itself is clicked.
    pub close_on_backdrop: bool,
}

impl Default for ModalData {
    fn default() -> Self {
        Self {
            open: false,
            backdrop: Color::rgba(0.0, 0.0, 0.0, 0.6),
            animated: false,
            close_on_backdrop: false,
        }
    }
}

impl ModalData {
    pub fn new(open: bool) -> Self {
        Self {
            open,
            ..Default::default()
        }
    }
    pub fn backdrop(mut self, color: Color) -> Self {
        self.backdrop = color;
        self
    }
    pub fn animated(mut self, on: bool) -> Self {
        self.animated = on;
        self
    }
    pub fn close_on_backdrop(mut self, on: bool) -> Self {
        self.close_on_backdrop = on;
        self
    }
}

/// Minimal tooltip: a padded panel with a single line of text, drawn on the
/// overlay layer. With `delay > 0` visibility is driven by hovering the
/// tooltip's parent node and [`UiTree::advance`]; with `delay == 0` it is
/// controlled by the `visible` flag.
#[derive(Clone, Debug, PartialEq)]
pub struct TooltipData {
    pub text: String,
    pub visible: bool,
    /// Hover delay in seconds (`0` = flag-controlled).
    pub delay: f32,
    /// Seconds the pointer has been hovering the parent (internal).
    pub hover_time: f32,
}

impl TooltipData {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            visible: false,
            delay: 0.0,
            hover_time: 0.0,
        }
    }
    pub fn visible(mut self, on: bool) -> Self {
        self.visible = on;
        self
    }
    pub fn delay(mut self, secs: f32) -> Self {
        self.delay = secs.max(0.0);
        self
    }
}
