//! Retained UI tree: nodes, layout properties, authoring builders, hit-test,
//! widget state, event handling and keyboard/gamepad focus traversal.

use crate::layout::UiLayout;
use crate::style::{Border, Color, EdgeInsets, State, StyleOverride, TextAlign, TextWrap, Theme};
use crate::text::TextRun;
use crate::units::{Dimension, Rect};
use crate::fields::*;
use crate::widgets::*;

/// Index of a node in the [`UiTree`] arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u32);

impl NodeId {
    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FlexDirection {
    Row,
    #[default]
    Column,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AlignItems {
    #[default]
    Stretch,
    Start,
    Center,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum JustifyContent {
    #[default]
    Start,
    Center,
    End,
    SpaceBetween,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Display {
    #[default]
    Flex,
    Grid,
}

/// Flex/grid container and item properties (authored in `dp`).
#[derive(Clone, Debug, PartialEq)]
pub struct FlexProps {
    pub display: Display,
    pub direction: FlexDirection,
    pub wrap: bool,
    /// Main-axis gap in `dp`.
    pub gap: f32,
    pub align_items: AlignItems,
    pub justify_content: JustifyContent,
    pub width: Dimension,
    pub height: Dimension,
    pub min_width: Dimension,
    pub max_width: Dimension,
    pub min_height: Dimension,
    pub max_height: Dimension,
    pub grow: f32,
    pub shrink: f32,
    pub aspect_ratio: Option<f32>,
    /// Fixed/percent grid column tracks (used when `display == Grid`).
    pub grid_columns: Vec<Dimension>,
    /// Fixed/percent grid row tracks (optional).
    pub grid_rows: Vec<Dimension>,
}

impl Default for FlexProps {
    fn default() -> Self {
        Self {
            display: Display::Flex,
            direction: FlexDirection::Column,
            wrap: false,
            gap: 0.0,
            align_items: AlignItems::Stretch,
            justify_content: JustifyContent::Start,
            width: Dimension::Auto,
            height: Dimension::Auto,
            min_width: Dimension::Auto,
            max_width: Dimension::Auto,
            min_height: Dimension::Auto,
            max_height: Dimension::Auto,
            grow: 0.0,
            shrink: 1.0,
            aspect_ratio: None,
            grid_columns: Vec::new(),
            grid_rows: Vec::new(),
        }
    }
}

/// Horizontal anchoring of an absolutely positioned node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorH {
    Left,
    Right,
    Center,
    /// Stretch between the left and right edges minus `offset[0]` on both sides.
    Stretch,
}

/// Vertical anchoring of an absolutely positioned node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorV {
    Top,
    Bottom,
    Center,
    /// Stretch between the top and bottom edges minus `offset[1]` on both sides.
    Stretch,
}

/// Anchor within the parent rectangle. Offsets are in `dp`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anchor {
    pub h: AnchorH,
    pub v: AnchorV,
    pub offset: [f32; 2],
}

impl Anchor {
    pub const fn new(h: AnchorH, v: AnchorV) -> Self {
        Self {
            h,
            v,
            offset: [0.0, 0.0],
        }
    }
    pub const fn top_left() -> Self {
        Self::new(AnchorH::Left, AnchorV::Top)
    }
    pub const fn top_right() -> Self {
        Self::new(AnchorH::Right, AnchorV::Top)
    }
    pub const fn bottom_left() -> Self {
        Self::new(AnchorH::Left, AnchorV::Bottom)
    }
    pub const fn bottom_right() -> Self {
        Self::new(AnchorH::Right, AnchorV::Bottom)
    }
    pub const fn center() -> Self {
        Self::new(AnchorH::Center, AnchorV::Center)
    }
    pub const fn with_offset(mut self, x: f32, y: f32) -> Self {
        self.offset = [x, y];
        self
    }
}

/// Breakpoint condition evaluated against the physical viewport in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum When {
    MinWidth(f32),
    MaxWidth(f32),
    MinHeight(f32),
    MaxHeight(f32),
}

impl When {
    #[inline]
    pub fn matches(&self, viewport: [f32; 2]) -> bool {
        match *self {
            When::MinWidth(v) => viewport[0] >= v,
            When::MaxWidth(v) => viewport[0] <= v,
            When::MinHeight(v) => viewport[1] >= v,
            When::MaxHeight(v) => viewport[1] <= v,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ImageData {
    pub texture: String,
    /// Source texture size in pixels (used to derive 9-slice UV margins).
    pub texture_size: [f32; 2],
    /// Destination margins in `dp`: left, top, right, bottom. All zero = plain quad.
    pub nine_slice: [f32; 4],
    pub tint: Option<Color>,
}

#[derive(Clone, Debug)]
pub enum NodeKind {
    View,
    Text(String),
    Image(ImageData),
    Button(String),
    Spacer,
    /// Clipping scroll container (children shifted by `offset`).
    Scroll(ScrollData),
    /// Virtualised list of rows (only visible rows are drawn).
    VirtualList(VirtualListData),
    /// Slider (`min..=max`, drag / arrow keys).
    Slider(SliderData),
    /// Checkbox with label.
    Checkbox(CheckboxData),
    /// Row of tab headers.
    Tabs(TabsData),
    /// Modal overlay layer (backdrop, input capture).
    Modal(ModalData),
    /// Tooltip overlay (flag or hover-with-delay).
    Tooltip(TooltipData),
    /// Single-line text box (`text`, caret, placeholder, blink).
    EditBox(EditBoxData),
    /// Drop-down list (options, selected index, popup).
    ComboBox(ComboBoxData),
    /// Progress bar (`min..=max`, `value`), draw-only.
    ProgressBar(ProgressBarData),
}

impl NodeKind {
    /// Overlay kinds are emitted after the normal layers and are skipped by
    /// the normal tree walk.
    #[inline]
    pub fn is_overlay(&self) -> bool {
        matches!(self, NodeKind::Modal(_) | NodeKind::Tooltip(_))
    }
}

/// Authoring properties shared by all node kinds. Builders mutate and return
/// `self` for chaining.
#[derive(Clone, Debug)]
pub struct NodeProps {
    pub flex: FlexProps,
    pub style: StyleOverride,
    pub anchor: Option<Anchor>,
    pub when: Option<When>,
    pub when_style: Option<StyleOverride>,
    pub focusable: bool,
    pub pointer_events: bool,
    pub visible: bool,
    /// Clip descendant drawing (and hit-testing) to this node's rect.
    pub clip_children: bool,
    /// Image-only fields.
    pub texture_size: [f32; 2],
    pub nine_slice: [f32; 4],
    pub tint: Option<Color>,
}

impl Default for NodeProps {
    fn default() -> Self {
        Self {
            flex: FlexProps::default(),
            style: StyleOverride::default(),
            anchor: None,
            when: None,
            when_style: None,
            focusable: false,
            pointer_events: true,
            visible: true,
            clip_children: false,
            texture_size: [0.0, 0.0],
            nine_slice: [0.0; 4],
            tint: None,
        }
    }
}

impl NodeProps {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn width(mut self, v: Dimension) -> Self {
        self.flex.width = v;
        self
    }
    pub fn height(mut self, v: Dimension) -> Self {
        self.flex.height = v;
        self
    }
    pub fn min_width(mut self, v: Dimension) -> Self {
        self.flex.min_width = v;
        self
    }
    pub fn max_width(mut self, v: Dimension) -> Self {
        self.flex.max_width = v;
        self
    }
    pub fn min_height(mut self, v: Dimension) -> Self {
        self.flex.min_height = v;
        self
    }
    pub fn max_height(mut self, v: Dimension) -> Self {
        self.flex.max_height = v;
        self
    }
    pub fn size(mut self, w: Dimension, h: Dimension) -> Self {
        self.flex.width = w;
        self.flex.height = h;
        self
    }
    pub fn row(mut self) -> Self {
        self.flex.direction = FlexDirection::Row;
        self
    }
    pub fn column(mut self) -> Self {
        self.flex.direction = FlexDirection::Column;
        self
    }
    pub fn gap(mut self, dp: f32) -> Self {
        self.flex.gap = dp;
        self
    }
    pub fn wrap_flex(mut self) -> Self {
        self.flex.wrap = true;
        self
    }
    pub fn align_items(mut self, v: AlignItems) -> Self {
        self.flex.align_items = v;
        self
    }
    pub fn justify_content(mut self, v: JustifyContent) -> Self {
        self.flex.justify_content = v;
        self
    }
    pub fn grow(mut self, v: f32) -> Self {
        self.flex.grow = v;
        self
    }
    pub fn shrink(mut self, v: f32) -> Self {
        self.flex.shrink = v;
        self
    }
    pub fn grid(mut self, columns: Vec<Dimension>, rows: Vec<Dimension>) -> Self {
        self.flex.display = Display::Grid;
        self.flex.grid_columns = columns;
        self.flex.grid_rows = rows;
        self
    }
    pub fn padding(mut self, dp: f32) -> Self {
        self.style.padding = Some(EdgeInsets::all(dp));
        self
    }
    pub fn padding_xy(mut self, x: f32, y: f32) -> Self {
        self.style.padding = Some(EdgeInsets::xy(x, y));
        self
    }
    pub fn padding_ltrb(mut self, l: f32, t: f32, r: f32, b: f32) -> Self {
        self.style.padding = Some(EdgeInsets::ltrb(l, t, r, b));
        self
    }
    pub fn background(mut self, color: Color) -> Self {
        self.style.background = Some(color);
        self
    }
    pub fn border(mut self, color: Color, width_dp: f32) -> Self {
        self.style.border = Some(Border::new(color, width_dp));
        self
    }
    pub fn radius(mut self, dp: f32) -> Self {
        self.style.radius = Some(dp);
        self
    }
    pub fn font_family(mut self, family: &str) -> Self {
        self.style.family = Some(family.to_string());
        self
    }
    pub fn font_size(mut self, dp: f32) -> Self {
        self.style.font_size = Some(dp);
        self
    }
    pub fn font_weight(mut self, w: u32) -> Self {
        self.style.font_weight = Some(w);
        self
    }
    pub fn text_color(mut self, color: Color) -> Self {
        self.style.text_color = Some(color);
        self
    }
    pub fn text_align(mut self, v: TextAlign) -> Self {
        self.style.text_align = Some(v);
        self
    }
    pub fn text_wrap(mut self, v: TextWrap) -> Self {
        self.style.line_wrap = Some(v);
        self
    }
    pub fn ellipsis(mut self, on: bool) -> Self {
        self.style.ellipsis = Some(on);
        self
    }
    pub fn max_lines(mut self, n: u32) -> Self {
        self.style.max_lines = Some(n);
        self
    }
    pub fn anchor(mut self, anchor: Anchor) -> Self {
        self.anchor = Some(anchor);
        self
    }
    pub fn when(mut self, when: When) -> Self {
        self.when = Some(when);
        self
    }
    pub fn when_style(mut self, patch: StyleOverride) -> Self {
        self.when_style = Some(patch);
        self
    }
    pub fn focusable(mut self, on: bool) -> Self {
        self.focusable = on;
        self
    }
    pub fn pointer_events(mut self, on: bool) -> Self {
        self.pointer_events = on;
        self
    }
    pub fn visible(mut self, on: bool) -> Self {
        self.visible = on;
        self
    }
    /// Clip descendants of this node to its rect (overflow hidden).
    pub fn clip_children(mut self, on: bool) -> Self {
        self.clip_children = on;
        self
    }
    pub fn texture_size(mut self, w: f32, h: f32) -> Self {
        self.texture_size = [w, h];
        self
    }
    pub fn nine_slice(mut self, margins_dp: [f32; 4]) -> Self {
        self.nine_slice = margins_dp;
        self
    }
    pub fn tint(mut self, color: Color) -> Self {
        self.tint = Some(color);
        self
    }
    pub fn style(mut self, patch: StyleOverride) -> Self {
        self.style = patch;
        self
    }
}

#[derive(Clone, Debug)]
pub struct UiNode {
    pub id: NodeId,
    pub kind: NodeKind,
    pub flex: FlexProps,
    pub style: StyleOverride,
    pub anchor: Option<Anchor>,
    pub when: Option<When>,
    pub when_style: Option<StyleOverride>,
    pub state: State,
    pub state_styles: Vec<(State, StyleOverride)>,
    pub focusable: bool,
    pub pointer_events: bool,
    pub visible: bool,
    pub clip_children: bool,
    /// Animation phase `0..=1` (hover highlight fade; modal backdrop fade).
    pub anim_t: f32,
    pub children: Vec<NodeId>,
    pub parent: Option<NodeId>,
    /// Rich-text spans of a `Text`/`Button` node. Empty = plain single-style
    /// text; when non-empty the concatenation of the run texts equals the
    /// node's plain text (`NodeKind::Text(String)`/`Button(String)`).
    pub runs: Vec<TextRun>,
}

impl UiNode {
    pub fn state_patch(&self, state: State) -> Option<&StyleOverride> {
        self.state_styles
            .iter()
            .rev()
            .find(|(s, _)| *s == state)
            .map(|(_, p)| p)
    }

    pub fn image(&self) -> Option<&ImageData> {
        match &self.kind {
            NodeKind::Image(img) => Some(img),
            _ => None,
        }
    }

    pub fn text(&self) -> Option<&str> {
        match &self.kind {
            NodeKind::Text(t) | NodeKind::Button(t) => Some(t),
            NodeKind::Checkbox(c) => Some(&c.label),
            NodeKind::Tooltip(t) => Some(&t.text),
            _ => None,
        }
    }

    pub fn slider(&self) -> Option<&SliderData> {
        match &self.kind {
            NodeKind::Slider(d) => Some(d),
            _ => None,
        }
    }
    pub fn checkbox(&self) -> Option<&CheckboxData> {
        match &self.kind {
            NodeKind::Checkbox(d) => Some(d),
            _ => None,
        }
    }
    pub fn tabs(&self) -> Option<&TabsData> {
        match &self.kind {
            NodeKind::Tabs(d) => Some(d),
            _ => None,
        }
    }
    pub fn scroll(&self) -> Option<&ScrollData> {
        match &self.kind {
            NodeKind::Scroll(d) => Some(d),
            _ => None,
        }
    }
    pub fn virtual_list(&self) -> Option<&VirtualListData> {
        match &self.kind {
            NodeKind::VirtualList(d) => Some(d),
            _ => None,
        }
    }
    pub fn modal(&self) -> Option<&ModalData> {
        match &self.kind {
            NodeKind::Modal(d) => Some(d),
            _ => None,
        }
    }
    pub fn tooltip(&self) -> Option<&TooltipData> {
        match &self.kind {
            NodeKind::Tooltip(d) => Some(d),
            _ => None,
        }
    }

    /// `EditBox` data of a text-box node.
    pub fn edit_box(&self) -> Option<&EditBoxData> {
        match &self.kind {
            NodeKind::EditBox(d) => Some(d),
            _ => None,
        }
    }
    /// `ComboBox` data of a drop-down node.
    pub fn combo_box(&self) -> Option<&ComboBoxData> {
        match &self.kind {
            NodeKind::ComboBox(d) => Some(d),
            _ => None,
        }
    }
    /// `ProgressBar` data of a progress-bar node.
    pub fn progress_bar(&self) -> Option<&ProgressBarData> {
        match &self.kind {
            NodeKind::ProgressBar(d) => Some(d),
            _ => None,
        }
    }
}

/// Default transient state refresh: Disabled > Pressed > Hover > Focus > Normal.
fn slider_value_at(d: &SliderData, rect: Rect, scale: f32, x: f32) -> f32 {
    let thumb = scale * 9.0;
    let x0 = rect.x + thumb;
    let x1 = rect.right() - thumb;
    let t = if x1 > x0 {
        ((x - x0) / (x1 - x0)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    d.clamp(d.min + (d.max - d.min) * t)
}

/// Retained UI tree. Nodes live in a flat arena; children are created in
/// parent-first order, which layout and draw passes rely on.
#[derive(Clone, Debug)]
pub struct UiTree {
    nodes: Vec<UiNode>,
    theme: Theme,
    revision: u64,
    visual_revision: u64,
    root: NodeId,
    // Input state (UI-3).
    hovered: Option<NodeId>,
    pressed: Option<NodeId>,
    pressed_button: Option<PointerButton>,
    focused: Option<NodeId>,
    pointer: [f32; 2],
    actions: Vec<UiAction>,
    // Dirty tracking (per-node diagnostics; revision gates the caches).
    dirty_flags: Vec<bool>,
    dirty_list: Vec<u32>,
    /// Open `Modal` nodes in open order (last = topmost).
    modal_stack: Vec<NodeId>,
    // Parallel to modal_stack. Arena IDs live only within this tree.
    return_focus: Vec<Option<NodeId>>,
    /// Pending widget events (text / combo payloads) queued by input handling.
    widget_events: Vec<UiWidgetEvent>,
}

impl UiTree {
    /// Create a tree with a full-viewport root container.
    pub fn new(theme: Theme) -> Self {
        let root = UiNode {
            id: NodeId(0),
            kind: NodeKind::View,
            flex: FlexProps {
                width: Dimension::Percent(100.0),
                height: Dimension::Percent(100.0),
                ..FlexProps::default()
            },
            style: StyleOverride::default(),
            anchor: None,
            when: None,
            when_style: None,
            state: State::Normal,
            state_styles: Vec::new(),
            focusable: false,
            pointer_events: false,
            visible: true,
            clip_children: false,
            anim_t: 0.0,
            children: Vec::new(),
            parent: None,
            runs: Vec::new(),
        };
        Self {
            nodes: vec![root],
            theme,
            revision: 1,
            visual_revision: 1,
            root: NodeId(0),
            hovered: None,
            pressed: None,
            pressed_button: None,
            focused: None,
            pointer: [f32::NAN, f32::NAN],
            actions: Vec::new(),
            dirty_flags: vec![true],
            dirty_list: vec![0],
            modal_stack: Vec::new(),
            return_focus: Vec::new(),
            widget_events: Vec::new(),
        }
    }

    pub fn root(&self) -> NodeId {
        self.root
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        self.mark_dirty();
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Revision bumped by changes that affect drawing but not layout
    /// (animation phase, virtual-list scroll/hover). Used by the draw cache.
    pub fn visual_revision(&self) -> u64 {
        self.visual_revision
    }

    /// Mark the tree as changed so layout/draw caches are invalidated.
    pub fn mark_dirty(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// Mark one node dirty (bumps the tree revision and records the node).
    fn touch(&mut self, id: NodeId) {
        let idx = id.index();
        if idx < self.dirty_flags.len() && !self.dirty_flags[idx] {
            self.dirty_flags[idx] = true;
            self.dirty_list.push(idx as u32);
        }
        self.revision = self.revision.wrapping_add(1);
    }

    fn bump_visual(&mut self) {
        self.visual_revision = self.visual_revision.wrapping_add(1);
    }

    /// Nodes changed since the last [`UiTree::clear_dirty`].
    pub fn dirty_nodes(&self) -> Vec<NodeId> {
        self.dirty_list.iter().map(|&i| NodeId(i)).collect()
    }

    pub fn dirty_count(&self) -> usize {
        self.dirty_list.len()
    }

    pub fn is_dirty(&self, id: NodeId) -> bool {
        self.dirty_flags
            .get(id.index())
            .copied()
            .unwrap_or(false)
    }

    /// Clear per-node dirty flags (the revision keeps its value).
    pub fn clear_dirty(&mut self) {
        for &i in &self.dirty_list {
            if let Some(flag) = self.dirty_flags.get_mut(i as usize) {
                *flag = false;
            }
        }
        self.dirty_list.clear();
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn nodes(&self) -> &[UiNode] {
        &self.nodes
    }

    pub fn node(&self, id: NodeId) -> &UiNode {
        &self.nodes[id.index()]
    }

    pub fn node_mut(&mut self, id: NodeId) -> &mut UiNode {
        self.touch(id);
        &mut self.nodes[id.index()]
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.nodes[id.index()].parent
    }

    fn alloc(&mut self, parent: NodeId, kind: NodeKind, props: NodeProps) -> NodeId {
        let id = NodeId(self.nodes.len() as u32);
        let node = UiNode {
            id,
            kind,
            flex: props.flex,
            style: props.style,
            anchor: props.anchor,
            when: props.when,
            when_style: props.when_style,
            state: State::Normal,
            state_styles: Vec::new(),
            focusable: props.focusable,
            pointer_events: props.pointer_events,
            visible: props.visible,
            clip_children: props.clip_children,
            anim_t: 0.0,
            children: Vec::new(),
            parent: Some(parent),
            runs: Vec::new(),
        };
        self.nodes.push(node);
        self.dirty_flags.push(true);
        self.dirty_list.push(id.0);
        self.nodes[parent.index()].children.push(id);
        self.revision = self.revision.wrapping_add(1);
        id
    }

    pub fn view(&mut self, parent: NodeId, props: NodeProps) -> NodeId {
        self.alloc(parent, NodeKind::View, props)
    }

    pub fn text(&mut self, parent: NodeId, text: impl Into<String>, props: NodeProps) -> NodeId {
        self.alloc(parent, NodeKind::Text(text.into()), props)
    }

    pub fn image(&mut self, parent: NodeId, texture: &str, props: NodeProps) -> NodeId {
        let data = ImageData {
            texture: texture.to_string(),
            texture_size: props.texture_size,
            nine_slice: props.nine_slice,
            tint: props.tint,
        };
        self.alloc(parent, NodeKind::Image(data), props)
    }

    pub fn button(&mut self, parent: NodeId, label: impl Into<String>, props: NodeProps) -> NodeId {
        let mut props = props;
        props.focusable = true;
        self.alloc(parent, NodeKind::Button(label.into()), props)
    }

    pub fn spacer(&mut self, parent: NodeId, props: NodeProps) -> NodeId {
        self.alloc(parent, NodeKind::Spacer, props)
    }

    // ---- UI-3 widget builders ----

    pub fn scroll(&mut self, parent: NodeId, data: ScrollData, props: NodeProps) -> NodeId {
        self.alloc(parent, NodeKind::Scroll(data), props)
    }

    pub fn virtual_list(
        &mut self,
        parent: NodeId,
        data: VirtualListData,
        props: NodeProps,
    ) -> NodeId {
        let mut props = props;
        props.focusable = true;
        self.alloc(parent, NodeKind::VirtualList(data), props)
    }

    pub fn slider(&mut self, parent: NodeId, data: SliderData, props: NodeProps) -> NodeId {
        let mut props = props;
        props.focusable = true;
        self.alloc(parent, NodeKind::Slider(data), props)
    }

    pub fn checkbox(&mut self, parent: NodeId, data: CheckboxData, props: NodeProps) -> NodeId {
        let mut props = props;
        props.focusable = true;
        self.alloc(parent, NodeKind::Checkbox(data), props)
    }

    pub fn tabs(&mut self, parent: NodeId, data: TabsData, props: NodeProps) -> NodeId {
        let mut props = props;
        props.focusable = true;
        self.alloc(parent, NodeKind::Tabs(data), props)
    }

    pub fn modal(&mut self, parent: NodeId, data: ModalData, props: NodeProps) -> NodeId {
        let open = data.open;
        let id = self.alloc(parent, NodeKind::Modal(data), props);
        if open {
            self.push_modal(id);
        }
        id
    }

    pub fn tooltip(&mut self, parent: NodeId, data: TooltipData, props: NodeProps) -> NodeId {
        let mut props = props;
        props.pointer_events = false;
        self.alloc(parent, NodeKind::Tooltip(data), props)
    }
    /// Single-line text box (focusable; caret, text input, submit/cancel).
    pub fn edit_box(&mut self, parent: NodeId, data: EditBoxData, props: NodeProps) -> NodeId {
        let mut props = props;
        props.focusable = true;
        self.alloc(parent, NodeKind::EditBox(data), props)
    }

    /// Drop-down list (focusable; the popup rows are drawn by the node).
    pub fn combo_box(&mut self, parent: NodeId, data: ComboBoxData, props: NodeProps) -> NodeId {
        let mut props = props;
        props.focusable = true;
        self.alloc(parent, NodeKind::ComboBox(data), props)
    }

    /// Progress bar (draw-only, never focusable).
    pub fn progress_bar(
        &mut self,
        parent: NodeId,
        data: ProgressBarData,
        props: NodeProps,
    ) -> NodeId {
        self.alloc(parent, NodeKind::ProgressBar(data), props)
    }

    pub fn set_state(&mut self, id: NodeId, state: State) {
        let node = &mut self.nodes[id.index()];
        if node.state != state {
            node.state = state;
            self.touch(id);
        }
    }

    pub fn set_state_style(&mut self, id: NodeId, state: State, patch: StyleOverride) {
        let node = &mut self.nodes[id.index()];
        node.state_styles.push((state, patch));
        self.touch(id);
    }

    pub fn set_style(&mut self, id: NodeId, patch: StyleOverride) {
        self.nodes[id.index()].style = patch;
        self.touch(id);
    }

    pub fn set_when(&mut self, id: NodeId, when: Option<When>) {
        self.nodes[id.index()].when = when;
        self.touch(id);
    }

    pub fn set_flex(&mut self, id: NodeId, flex: FlexProps) {
        self.nodes[id.index()].flex = flex;
        self.touch(id);
    }

    pub fn flex_mut(&mut self, id: NodeId) -> &mut FlexProps {
        self.touch(id);
        &mut self.nodes[id.index()].flex
    }

    /// Set the text of a text/button/checkbox/tooltip node (marks the node
    /// dirty, so the next layout/measure pass re-runs and the revision
    /// changes even though the tree structure is unchanged). Setting plain
    /// text clears any rich-text `runs` of the node.
    pub fn set_text(&mut self, id: NodeId, text: impl Into<String>) -> bool {
        let node = &mut self.nodes[id.index()];
        let slot = match &mut node.kind {
            NodeKind::Text(t) | NodeKind::Button(t) => Some(t),
            NodeKind::Checkbox(c) => Some(&mut c.label),
            NodeKind::Tooltip(t) => Some(&mut t.text),
            _ => None,
        };
        let Some(slot) = slot else { return false };
        let text = text.into();
        let runs_cleared = !node.runs.is_empty();
        node.runs.clear();
        if *slot == text && !runs_cleared {
            return false;
        }
        *slot = text;
        self.touch(id);
        true
    }

    /// Set rich-text spans on a `Text`/`Button` node. The node's plain text
    /// becomes the concatenation of the run texts (`set_text` clears them).
    /// Returns `true` when the runs/text changed (marks the node dirty).
    pub fn set_runs(&mut self, id: NodeId, runs: Vec<TextRun>) -> bool {
        let joined = TextRun::concat_text(&runs);
        let node = &mut self.nodes[id.index()];
        let slot = match &mut node.kind {
            NodeKind::Text(t) | NodeKind::Button(t) => Some(t),
            _ => None,
        };
        let Some(slot) = slot else { return false };
        if node.runs == runs && *slot == joined {
            return false;
        }
        node.runs = runs;
        *slot = joined;
        self.touch(id);
        true
    }

    /// Rich-text spans of a node (empty = plain text).
    pub fn runs(&self, id: NodeId) -> &[TextRun] {
        &self.nodes[id.index()].runs
    }

    // ---- Runtime value setters (UI-3) ----

    pub fn set_value(&mut self, id: NodeId, value: f32) -> bool {
        let Some(d) = (match &mut self.nodes[id.index()].kind {
            NodeKind::Slider(d) => Some(d),
            _ => None,
        }) else {
            return false;
        };
        let v = d.clamp(value);
        if (v - d.value).abs() <= 1e-6 {
            return false;
        }
        d.value = v;
        self.touch(id);
        true
    }

    pub fn slider_value(&self, id: NodeId) -> Option<f32> {
        self.nodes[id.index()].slider().map(|d| d.value)
    }

    pub fn set_checked(&mut self, id: NodeId, checked: bool) -> bool {
        let Some(c) = (match &mut self.nodes[id.index()].kind {
            NodeKind::Checkbox(c) => Some(c),
            _ => None,
        }) else {
            return false;
        };
        if c.checked == checked {
            return false;
        }
        c.checked = checked;
        self.touch(id);
        true
    }

    pub fn is_checked(&self, id: NodeId) -> Option<bool> {
        self.nodes[id.index()].checkbox().map(|c| c.checked)
    }

    pub fn set_enabled(&mut self, id: NodeId, enabled: bool) -> bool {
        let cur = self.nodes[id.index()].state;
        let changed = if enabled {
            cur == State::Disabled
        } else {
            cur != State::Disabled
        };
        if !changed {
            return false;
        }
        self.nodes[id.index()].state = if enabled {
            State::Normal
        } else {
            State::Disabled
        };
        self.touch(id);
        if enabled {
            self.refresh_visual(id);
        }
        self.validate_targets(None);
        true
    }

    /// Show or hide a node at runtime (affects layout visibility and hit
    /// testing; marks the node dirty so the cached layout recomputes).
    /// Additive helper used by the Lua bindings (`gwe.ui.set_visible`).
    pub fn set_visible(&mut self, id: NodeId, visible: bool) -> bool {
        let node = &mut self.nodes[id.index()];
        if node.visible == visible {
            return false;
        }
        node.visible = visible;
        self.touch(id);
        self.validate_targets(None);
        true
    }


    pub fn set_list_items(&mut self, id: NodeId, items: Vec<String>) -> bool {
        let Some(l) = (match &mut self.nodes[id.index()].kind {
            NodeKind::VirtualList(l) => Some(l),
            _ => None,
        }) else {
            return false;
        };
        if l.items == items {
            return false;
        }
        l.items = items;
        let max_row = l.items.len().saturating_sub(1) as u32;
        if let Some(sel) = l.selected {
            if sel > max_row {
                l.selected = None;
            }
        }
        l.hover = None;
        self.touch(id);
        true
    }

    pub fn set_list_len(&mut self, id: NodeId, len: usize) -> bool {
        let Some(l) = (match &mut self.nodes[id.index()].kind {
            NodeKind::VirtualList(l) => Some(l),
            _ => None,
        }) else {
            return false;
        };
        if l.items.len() == len {
            return false;
        }
        l.items.resize_with(len, String::new);
        if let Some(sel) = l.selected {
            if sel as usize >= len {
                l.selected = None;
            }
        }
        l.hover = None;
        self.touch(id);
        true
    }

    pub fn list_selected(&self, id: NodeId) -> Option<u32> {
        self.nodes[id.index()]
            .virtual_list()
            .and_then(|l| l.selected)
    }

    /// Set the scroll offset (in `dp`) of a `Scroll` or `VirtualList` node.
    /// For a horizontal `Scroll` the offset maps to `offset_x` (active axis).
    pub fn set_offset(&mut self, id: NodeId, offset: f32) -> bool {
        let offset = offset.max(0.0);
        let node = &mut self.nodes[id.index()];
        match &mut node.kind {
            NodeKind::Scroll(s) => {
                let slot = s.active_offset_mut();
                if (*slot - offset).abs() <= 1e-4 {
                    return false;
                }
                *slot = offset;
                self.touch(id);
                true
            }
            NodeKind::VirtualList(l) => {
                if (l.offset - offset).abs() <= 1e-4 {
                    return false;
                }
                l.offset = offset;
                self.bump_visual();
                true
            }
            _ => false,
        }
    }

    /// Set the horizontal scroll offset (in `dp`) of a horizontal `Scroll`
    /// node (`offset_x`).
    pub fn set_offset_x(&mut self, id: NodeId, offset: f32) -> bool {
        let offset = offset.max(0.0);
        let node = &mut self.nodes[id.index()];
        match &mut node.kind {
            NodeKind::Scroll(s) => {
                if (s.offset_x - offset).abs() <= 1e-4 {
                    return false;
                }
                s.offset_x = offset;
                self.touch(id);
                true
            }
            _ => false,
        }
    }

    /// Horizontal scroll offset (`offset_x`) of a `Scroll` node, `dp`.
    pub fn scroll_offset_x(&self, id: NodeId) -> Option<f32> {
        match &self.nodes[id.index()].kind {
            NodeKind::Scroll(s) => Some(s.offset_x),
            _ => None,
        }
    }

    /// Scroll a `Scroll`/`VirtualList` node by `delta` design units (`dp`).
    pub fn scroll_by(&mut self, id: NodeId, delta: f32) -> bool {
        let cur = match &self.nodes[id.index()].kind {
            NodeKind::Scroll(s) => s.active_offset(),
            NodeKind::VirtualList(l) => l.offset,
            _ => return false,
        };
        self.set_offset(id, cur + delta)
    }

    pub fn scroll_offset(&self, id: NodeId) -> Option<f32> {
        match &self.nodes[id.index()].kind {
            NodeKind::Scroll(s) => Some(s.active_offset()),
            NodeKind::VirtualList(l) => Some(l.offset),
            _ => None,
        }
    }

    pub fn set_tabs_active(&mut self, id: NodeId, active: u32) -> bool {
        let Some(t) = (match &mut self.nodes[id.index()].kind {
            NodeKind::Tabs(t) => Some(t),
            _ => None,
        }) else {
            return false;
        };
        if t.tabs.is_empty() {
            return false;
        }
        let active = active.min(t.tabs.len() as u32 - 1);
        if t.active == active {
            return false;
        }
        t.active = active;
        self.touch(id);
        true
    }

    pub fn tabs_active(&self, id: NodeId) -> Option<u32> {
        self.nodes[id.index()].tabs().map(|t| t.active)
    }

    pub fn set_modal_open(&mut self, id: NodeId, open: bool) -> bool {
        let Some(m) = (match &mut self.nodes[id.index()].kind {
            NodeKind::Modal(m) => Some(m),
            _ => None,
        }) else {
            return false;
        };
        if m.open == open {
            return false;
        }
        m.open = open;
        if m.animated {
            self.nodes[id.index()].anim_t = if open { 0.0 } else { 1.0 };
        }
        // Opening pushes the modal on top of the modal stack; closing removes
        // it so the previously opened modal becomes the topmost again.
        if open {
            self.push_modal(id);
        } else if let Some(i) = self.modal_stack.iter().position(|&m| m == id) {
            self.modal_stack.remove(i);
            let restore = self.return_focus.remove(i);
            if i == self.modal_stack.len() {
                self.cancel_pointer();
                self.set_focus(restore.filter(|&n| self.allowed(n, self.input_modal())));
            } else {
                // A lower layer closed out of order. Never restore its children.
                self.return_focus[i] = restore;
            }
        }
        self.validate_targets(None);
        self.touch(id);
        self.bump_visual();
        true
    }

    /// Open modal stack in opening order (last = topmost).
    pub fn modal_stack(&self) -> &[NodeId] {
        &self.modal_stack
    }

    /// Whether any `Modal` node is currently open (does not need a layout).
    pub fn has_open_modal(&self) -> bool {
        self.input_modal().is_some()
    }

    fn push_modal(&mut self, id: NodeId) {
        self.modal_stack.push(id);
        self.return_focus.push(self.focused);
        if self.input_modal() == Some(id) {
            // Require explicit navigation before activating a confirmation.
            self.cancel_pointer();
            self.set_focus(None);
            self.close_open_combos(None);
        }
    }

    fn input_modal(&self) -> Option<NodeId> {
        self.modal_stack.iter().rev().copied().find(|&id| self.allowed(id, None))
    }

    // Layout can lag behind a script change. Check the live ancestors too.
    fn allowed(&self, mut id: NodeId, owner: Option<NodeId>) -> bool {
        let mut inside = owner.is_none();
        loop {
            let Some(node) = self.nodes.get(id.index()) else { return false };
            if !node.visible || node.state == State::Disabled || node.modal().is_some_and(|m| !m.open) {
                return false;
            }
            inside |= Some(id) == owner;
            let Some(parent) = node.parent else { return inside };
            id = parent;
        }
    }

    fn validate_targets(&mut self, layout: Option<&UiLayout>) {
        let modal = self.input_modal();
        let invalid = |id| !self.allowed(id, modal) || layout.is_some_and(|l| !l.is_visible(id));
        let drop_focus = self.focused.is_some_and(invalid);
        if self.pressed.is_some_and(invalid) || self.hovered.is_some_and(invalid) {
            self.cancel_pointer();
        }
        if drop_focus {
            self.set_focus(None);
        }
    }

    /// Whether a keyboard-focus widget owns the pointer: the focused node is
    /// an enabled `EditBox` or `ComboBox`, or any `ComboBox` popup is open.
    ///
    /// Temporary measure of plan 54 UI1 (until text/focus routing lands in
    /// UI2): while this is `true` the window keeps the cursor with the UI and
    /// does not restore gameplay capture, so a click into a field or an open
    /// list cannot resume the game.
    pub fn focus_holds_capture(&self) -> bool {
        if let Some(id) = self.focused {
            if let Some(node) = self.nodes.get(id.index()) {
                if node.state != State::Disabled
                    && matches!(&node.kind, NodeKind::EditBox(_) | NodeKind::ComboBox(_))
                {
                    return true;
                }
            }
        }
        self.nodes
            .iter()
            .any(|n| matches!(&n.kind, NodeKind::ComboBox(c) if c.open) && self.allowed(n.id, self.input_modal()))
    }

    pub fn modal_open(&self, id: NodeId) -> Option<bool> {
        self.nodes[id.index()].modal().map(|m| m.open)
    }

    pub fn set_tooltip_visible(&mut self, id: NodeId, visible: bool) -> bool {
        let Some(t) = (match &mut self.nodes[id.index()].kind {
            NodeKind::Tooltip(t) => Some(t),
            _ => None,
        }) else {
            return false;
        };
        if t.visible == visible {
            return false;
        }
        t.visible = visible;
        self.touch(id);
        true
    }

    pub fn tooltip_visible(&self, id: NodeId) -> Option<bool> {
        self.nodes[id.index()].tooltip().map(|t| t.visible)
    }

    // ---- Form fields: EditBox / ComboBox / ProgressBar ----

    /// Widget events queued so far (not drained): text edits, submits,
    /// cancels, combo selection changes and popup toggles.
    pub fn widget_events(&self) -> &[UiWidgetEvent] {
        &self.widget_events
    }

    /// Drain the pending [`UiWidgetEvent`]s (see [`UiTree::actions`] for the
    /// plain [`UiAction`] queue).
    pub fn take_widget_events(&mut self) -> Vec<UiWidgetEvent> {
        std::mem::take(&mut self.widget_events)
    }

    /// Set the text of an `EditBox` programmatically (truncated to
    /// `max_chars`, caret clamped into the text). No [`UiWidgetEvent`] is
    /// emitted. Returns `true` when the text changed.
    pub fn set_edit_text(&mut self, id: NodeId, text: &str) -> bool {
        let changed = match &mut self.nodes[id.index()].kind {
            NodeKind::EditBox(d) => d.set_text(text),
            _ => return false,
        };
        if changed {
            self.touch(id);
        }
        changed
    }

    /// Text of an `EditBox` node.
    pub fn edit_text(&self, id: NodeId) -> Option<&str> {
        self.nodes[id.index()].edit_box().map(|d| d.text.as_str())
    }

    /// Caret position (byte offset into the text) of an `EditBox` node.
    pub fn edit_cursor(&self, id: NodeId) -> Option<usize> {
        self.nodes[id.index()].edit_box().map(|d| d.cursor)
    }

    /// Move the caret of an `EditBox` (snapped to a char boundary and clamped
    /// into the text). Returns `true` when the caret moved.
    pub fn set_edit_cursor(&mut self, id: NodeId, cursor: usize) -> bool {
        let changed = match &mut self.nodes[id.index()].kind {
            NodeKind::EditBox(d) => {
                // `before` is the caret already clamped into the current text, `after`
                // the requested offset clamped into it: the caret changed only when they
                // differ (an in-text request always moves it and reports `true`).
                let before = d.clamped_cursor();
                d.cursor = cursor;
                let after = d.clamped_cursor();
                d.cursor = after;
                before != after
            }
            _ => return false,
        };
        if changed {
            self.touch(id);
        }
        changed
    }

    /// Send a platform paste to the current field, respecting the modal stack
    /// and the same visibility policy as single-character input.
    pub fn insert_focused(&mut self, layout: &UiLayout, text: &str) -> bool {
        self.validate_targets(Some(layout));
        if let Some(id) = self.focused.filter(|&n| self.node(n).edit_box().is_some()) {
            self.edit_insert(id, text);
            return true;
        }
        self.input_modal().is_some()
    }

    /// Insert `text` at the caret of an `EditBox` (paste path): every
    /// character goes through the box filter and `max_chars`; emits
    /// [`UiWidgetEvent::EditText`] when anything was inserted.
    pub fn edit_insert(&mut self, id: NodeId, text: &str) -> bool {
        let full = match &mut self.nodes[id.index()].kind {
            NodeKind::EditBox(d) => {
                if !d.insert_str(text) {
                    return false;
                }
                d.blink_t = 0.0;
                d.text.clone()
            }
            _ => return false,
        };
        self.touch(id);
        self.widget_events.push(UiWidgetEvent::EditText {
            node: id,
            text: full,
        });
        true
    }

    /// Replace the option list of a `ComboBox` (selection dropped when out of
    /// range, popup window clamped). No event is emitted.
    pub fn set_combo_items(&mut self, id: NodeId, items: Vec<String>) -> bool {
        let changed = match &mut self.nodes[id.index()].kind {
            NodeKind::ComboBox(c) => c.set_items(items),
            _ => return false,
        };
        if changed {
            self.touch(id);
        }
        changed
    }

    /// Select an option of a `ComboBox` (out of range = no selection); the
    /// popup window follows the selection. No event is emitted.
    pub fn set_combo_selected(&mut self, id: NodeId, index: Option<u32>) -> bool {
        let changed = match &mut self.nodes[id.index()].kind {
            NodeKind::ComboBox(c) => c.set_selected(index),
            _ => return false,
        };
        if changed {
            self.touch(id);
        }
        changed
    }

    /// Selected option index of a `ComboBox` (`None` = no selection or not a
    /// combo node).
    pub fn combo_selected(&self, id: NodeId) -> Option<u32> {
        self.nodes[id.index()].combo_box().and_then(|c| c.selected)
    }

    /// Label of the selected option of a `ComboBox`.
    pub fn combo_selected_text(&self, id: NodeId) -> Option<&str> {
        self.nodes[id.index()]
            .combo_box()
            .and_then(|c| c.selected_text())
    }

    /// Open or close the popup of a `ComboBox` (closing drops the hover row).
    /// No event is emitted.
    pub fn set_combo_open(&mut self, id: NodeId, open: bool) -> bool {
        let changed = match &mut self.nodes[id.index()].kind {
            NodeKind::ComboBox(c) => {
                if c.open == open {
                    false
                } else {
                    c.open = open;
                    if open {
                        c.ensure_visible();
                    } else {
                        c.hover = None;
                    }
                    true
                }
            }
            _ => return false,
        };
        if changed {
            self.touch(id);
            self.bump_visual();
        }
        changed
    }

    /// Whether the popup of a `ComboBox` is open.
    pub fn combo_open(&self, id: NodeId) -> Option<bool> {
        self.nodes[id.index()].combo_box().map(|c| c.open)
    }

    /// Set the value of a `ProgressBar`, clamped into `min..=max`. Returns
    /// `true` when the value changed.
    pub fn set_progress(&mut self, id: NodeId, value: f32) -> bool {
        let changed = match &mut self.nodes[id.index()].kind {
            NodeKind::ProgressBar(p) => {
                let v = p.clamp(value);
                if (v - p.value).abs() <= 1e-6 {
                    false
                } else {
                    p.value = v;
                    true
                }
            }
            _ => return false,
        };
        if changed {
            self.touch(id);
        }
        changed
    }

    /// Value of a `ProgressBar` node.
    pub fn progress(&self, id: NodeId) -> Option<f32> {
        self.nodes[id.index()].progress_bar().map(|p| p.value)
    }

    pub fn set_clip_children(&mut self, id: NodeId, on: bool) -> bool {
        let node = &mut self.nodes[id.index()];
        if node.clip_children == on {
            return false;
        }
        node.clip_children = on;
        self.touch(id);
        true
    }

    // ---- Input state / events (UI-3) ----

    pub fn hovered(&self) -> Option<NodeId> {
        self.hovered
    }

    pub fn pressed(&self) -> Option<NodeId> {
        self.pressed
    }

    pub fn focused(&self) -> Option<NodeId> {
        self.focused
    }

    /// Actions emitted so far (not drained).
    pub fn actions(&self) -> &[UiAction] {
        &self.actions
    }

    /// Drain the pending actions.
    pub fn take_actions(&mut self) -> Vec<UiAction> {
        std::mem::take(&mut self.actions)
    }

    /// Programmatically move keyboard focus (no action emitted).
    /// Programmatically move keyboard focus (no action emitted). Losing focus
    /// resets the caret blink of an `EditBox` and closes the popup of a
    /// `ComboBox`; gaining focus shows the caret immediately.
    pub fn set_focus(&mut self, id: Option<NodeId>) -> bool {
        if id.is_some_and(|n| !self.allowed(n, self.input_modal()) || !self.node(n).focusable) {
            return false;
        }
        if self.focused == id {
            return false;
        }
        let old = self.focused;
        self.focused = id;
        if let Some(o) = old {
            self.on_focus_released(o);
            self.refresh_visual(o);
        }
        if let Some(n) = id {
            self.on_focus_gained(n);
            self.refresh_visual(n);
        }
        true
    }

    /// Focus moved away from `id`: reset the caret blink of an `EditBox` and
    /// close the popup of a `ComboBox` (emits [`UiWidgetEvent::ComboOpen`]).
    fn on_focus_released(&mut self, id: NodeId) {
        let mut closed = false;
        match &mut self.nodes[id.index()].kind {
            NodeKind::EditBox(d) => d.blink_t = 0.0,
            NodeKind::ComboBox(c) => {
                if c.open {
                    c.open = false;
                    c.hover = None;
                    closed = true;
                }
            }
            _ => {}
        }
        if closed {
            self.touch(id);
            self.bump_visual();
            self.widget_events
                .push(UiWidgetEvent::ComboOpen { node: id, open: false });
        }
    }

    /// Focus moved to `id`: restart the caret blink of an `EditBox` so the
    /// caret is solid right after focusing.
    fn on_focus_gained(&mut self, id: NodeId) {
        if let NodeKind::EditBox(d) = &mut self.nodes[id.index()].kind {
            d.blink_t = 0.0;
        }
    }

    /// Topmost open, visible modal (input/focus target while open). Follows
    /// the opening order (`modal_stack`), so a second modal opened later
    /// captures input and `Escape`/backdrop only close the top one.
    pub fn top_modal(&self, layout: &UiLayout) -> Option<NodeId> {
        for &id in self.modal_stack.iter().rev() {
            if let Some(node) = self.nodes.get(id.index()) {
                if matches!(&node.kind, NodeKind::Modal(m) if m.open) && layout.is_visible(id) {
                    return Some(id);
                }
            }
        }
        self.nodes.iter().rev().find_map(|n| match &n.kind {
            NodeKind::Modal(m) if m.open && layout.is_visible(n.id) => Some(n.id),
            _ => None,
        })
    }

    /// Recompute the transient visual state of a node from the input flags.
    fn refresh_visual(&mut self, id: NodeId) {
        let idx = id.index();
        let cur = self.nodes[idx].state;
        if cur == State::Disabled {
            return;
        }
        let desired = if self.pressed == Some(id) {
            State::Pressed
        } else if self.hovered == Some(id) {
            State::Hover
        } else if self.focused == Some(id) && self.nodes[idx].focusable {
            State::Focus
        } else {
            State::Normal
        };
        if desired != cur {
            self.nodes[idx].state = desired;
            self.touch(id);
        }
    }

    fn set_focus_internal(&mut self, new: Option<NodeId>) {
        if self.focused == new {
            return;
        }
        if self.set_focus(new) {
            self.actions.push(UiAction::FocusChanged(new));
        }
    }

    fn set_hover(&mut self, new: Option<NodeId>, layout: &UiLayout) {
        let old = self.hovered;
        if old != new {
            self.hovered = new;
            if let Some(o) = old {
                self.clear_pointer_parts(o);
                self.refresh_visual(o);
            }
            if let Some(n) = new {
                self.refresh_visual(n);
            }
        }
        self.update_pointer_parts(new, layout);
    }

    fn update_pointer_parts(&mut self, id: Option<NodeId>, layout: &UiLayout) {
        let Some(id) = id else { return };
        let rect = layout.rect(id);
        let scale = layout.scale.scale;
        let pointer = self.pointer;
        let mut visual = false;
        match &mut self.nodes[id.index()].kind {
            NodeKind::VirtualList(l) => {
                let row = l.row_at(rect, scale, pointer[1]);
                if l.hover != row {
                    l.hover = row;
                    visual = true;
                }
            }
            NodeKind::Tabs(t) => {
                let tab = t.tab_at(rect, pointer[0]);
                if t.hover != tab {
                    t.hover = tab;
                    visual = true;
                }
            }
            NodeKind::ComboBox(c) => {
                let row = if c.open {
                    c.row_at(rect, scale, pointer[1])
                } else {
                    None
                };
                if c.hover != row {
                    c.hover = row;
                    visual = true;
                }
            }
            _ => {}
        }
        if visual {
            self.bump_visual();
        }
    }

    fn clear_pointer_parts(&mut self, id: NodeId) {
        let mut visual = false;
        match &mut self.nodes[id.index()].kind {
            NodeKind::VirtualList(l) => {
                if l.hover.is_some() {
                    l.hover = None;
                    visual = true;
                }
            }
            NodeKind::Tabs(t) => {
                if t.hover.is_some() {
                    t.hover = None;
                    visual = true;
                }
            }
            NodeKind::ComboBox(c) => {
                if c.hover.is_some() {
                    c.hover = None;
                    visual = true;
                }
            }
            _ => {}
        }
        if visual {
            self.bump_visual();
        }
    }

    fn drag_slider_at(&mut self, x: f32, layout: &UiLayout) {
        let Some(pid) = self.pressed else { return };
        let is_drag = matches!(&self.nodes[pid.index()].kind, NodeKind::Slider(d) if d.dragging);
        if !is_drag {
            return;
        }
        let rect = layout.rect(pid);
        let scale = layout.scale.scale;
        let mut new_val = None;
        if let NodeKind::Slider(d) = &mut self.nodes[pid.index()].kind {
            let v = slider_value_at(d, rect, scale, x);
            if (v - d.value).abs() > 1e-6 {
                d.value = v;
                new_val = Some(v);
            }
        }
        if let Some(v) = new_val {
            self.touch(pid);
            self.actions.push(UiAction::ValueChanged(pid, v));
        }
    }

    /// Geometry of a `Scroll` node's scrollbar in physical pixels:
    /// `(track rect, thumb length, max offset px, applied offset px)`.
    fn scrollbar_geometry(layout: &UiLayout, id: NodeId, data: &ScrollData) -> Option<(Rect, f32, f32, f32)> {
        let rect = layout.rect(id);
        let scale = layout.scale.scale;
        if !data.scrollbar || scale <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
            return None;
        }
        let bar = layout.scale.dp(4.0);
        let inset = layout.scale.dp(2.0);
        if data.horizontal {
            let content = layout.scroll_content_x(id);
            if content <= rect.w + 0.5 {
                return None;
            }
            let track_w = (rect.w - inset * 2.0).max(0.0);
            if track_w <= 0.0 {
                return None;
            }
            let frac = (rect.w / content).clamp(0.0, 1.0);
            let thumb = (track_w * frac).max(layout.scale.dp(12.0)).min(track_w);
            let track = Rect::new(rect.x + inset, rect.bottom() - bar - inset, track_w, bar);
            Some((
                track,
                thumb,
                layout.scroll_max_x(id),
                layout.scroll_offset_x(id),
            ))
        } else {
            let content = layout.scroll_content(id);
            if content <= rect.h + 0.5 {
                return None;
            }
            let track_h = (rect.h - inset * 2.0).max(0.0);
            if track_h <= 0.0 {
                return None;
            }
            let frac = (rect.h / content).clamp(0.0, 1.0);
            let thumb = (track_h * frac).max(layout.scale.dp(12.0)).min(track_h);
            let track = Rect::new(rect.right() - bar - inset, rect.y + inset, bar, track_h);
            Some((track, thumb, layout.scroll_max(id), layout.scroll_offset(id)))
        }
    }

    /// `Scroll` node whose scrollbar (track plus a small inner hit margin) is
    /// under `point` (walks ancestors of the hit node, since the bar is drawn
    /// over the scroll content).
    fn scrollbar_at(&self, layout: &UiLayout, point: [f32; 2]) -> Option<NodeId> {
        let mut cur = self.hit_test(layout, point);
        while let Some(id) = cur {
            let node = &self.nodes[id.index()];
            if let NodeKind::Scroll(s) = &node.kind {
                if let Some((track, _thumb, _max, _applied)) =
                    Self::scrollbar_geometry(layout, id, s)
                {
                    let slack = layout.scale.dp(4.0);
                    let hit = if s.horizontal {
                        Rect::new(track.x, track.y - slack, track.w, track.h + slack)
                    } else {
                        Rect::new(track.x - slack, track.y, track.w + slack, track.h)
                    };
                    if hit.contains(point) {
                        return Some(id);
                    }
                }
            }
            cur = node.parent;
        }
        None
    }

    /// While a scrollbar is dragged, map the pointer position onto the scroll
    /// offset (proportional to the thumb travel).
    fn drag_scrollbar_at(&mut self, x: f32, y: f32, layout: &UiLayout) {
        let Some(pid) = self.pressed else { return };
        if !matches!(&self.nodes[pid.index()].kind, NodeKind::Scroll(s) if s.dragging) {
            return;
        }
        let geo = match &self.nodes[pid.index()].kind {
            NodeKind::Scroll(s) => Self::scrollbar_geometry(layout, pid, s),
            _ => None,
        };
        let Some((track, thumb, max_off, _applied)) = geo else {
            return;
        };
        let horizontal = matches!(&self.nodes[pid.index()].kind, NodeKind::Scroll(s) if s.horizontal);
        let scale = layout.scale.scale;
        if scale <= 0.0 {
            return;
        }
        let pointer_pos = if horizontal { x } else { y };
        let mut changed = false;
        if let NodeKind::Scroll(s) = &mut self.nodes[pid.index()].kind {
            let (track_len, track_start) = if horizontal {
                (track.w, track.x)
            } else {
                (track.h, track.y)
            };
            let travel = (track_len - thumb).max(1e-3);
            let thumb_center = pointer_pos - s.drag_grab;
            let t = ((thumb_center - thumb * 0.5 - track_start) / travel).clamp(0.0, 1.0);
            let off_dp = (t * max_off / scale).max(0.0);
            let slot = s.active_offset_mut();
            if (*slot - off_dp).abs() > 1e-4 {
                *slot = off_dp;
                changed = true;
            }
        }
        if changed {
            self.touch(pid);
            self.actions.push(UiAction::Scrolled(pid));
        }
    }

    /// Ends an in-progress scrollbar drag (new press elsewhere / focus loss).
    fn stop_scroll_drag(&mut self) {
        let Some(pid) = self.pressed else { return };
        let mut ended = false;
        if let NodeKind::Scroll(s) = &mut self.nodes[pid.index()].kind {
            if s.dragging {
                s.dragging = false;
                ended = true;
            }
        }
        if ended {
            self.bump_visual();
        }
    }

    /// Feed one input event into the tree. Hover/pressed/focus state is
    /// updated and resulting [`UiAction`]s are queued (see [`UiTree::take_actions`]).
    ///
    /// Returns the explicit [`UiEventResult`]: `consumed` tells the host that
    /// the UI layer handled the event (a widget received the press/release,
    /// focus moved, a popup closed, an `EditBox` was cancelled/submitted, a
    /// modal was dismissed) so it must not fall through to gameplay,
    /// cursor-capture changes or the explicit exit path. It is decided from
    /// the tree's own input state and never from the number of listeners or
    /// whether a callback succeeded (plan 54 UI1).
    pub fn handle_event(&mut self, event: UiEvent, layout: &UiLayout) -> UiEventResult {
        let actions_before = self.actions.len();
        self.validate_targets(Some(layout));
        let modal = self.input_modal();
        let widget_events_before = self.widget_events.len();
        let consumed = match event {
            UiEvent::PointerMove { x, y } => {
                if !x.is_finite() || !y.is_finite() {
                    false
                } else {
                    self.pointer = [x, y];
                    self.drag_slider_at(x, layout);
                    self.drag_scrollbar_at(x, y, layout);
                    let hit = self.hit_test(layout, self.pointer);
                    self.set_hover(hit, layout);
                    // The pointer is over a widget (plain layout panels do not
                    // claim the move).
                    hit.is_some_and(|id| self.claims_pointer(id))
                }
            }
            UiEvent::PointerDown { button } => self.on_pointer_down(button, layout),
            UiEvent::PointerUp { button } => self.on_pointer_up(button, layout),
            UiEvent::Wheel { delta_y } => self.on_wheel(delta_y, layout),
            UiEvent::Key { key, pressed } => {
                if pressed {
                    self.on_key(key, layout)
                } else {
                    false
                }
            }
            UiEvent::Text(input) => self.on_text_input(input),
            UiEvent::FocusLost => self.on_focus_lost(),
        };
        UiEventResult {
            consumed: consumed || modal.is_some(),
            actions: self.actions.len().saturating_sub(actions_before),
            widget_events: self
                .widget_events
                .len()
                .saturating_sub(widget_events_before),
        }
    }

    /// Close every open `ComboBox` popup except `keep`, emitting
    /// [`UiWidgetEvent::ComboOpen`] for each closed popup.
    fn close_open_combos(&mut self, keep: Option<NodeId>) {
        let open: Vec<NodeId> = self
            .nodes
            .iter()
            .filter(|n| matches!(&n.kind, NodeKind::ComboBox(c) if c.open))
            .map(|n| n.id)
            .collect();
        for cid in open {
            if Some(cid) == keep {
                continue;
            }
            if let NodeKind::ComboBox(c) = &mut self.nodes[cid.index()].kind {
                c.open = false;
                c.hover = None;
            }
            self.touch(cid);
            self.bump_visual();
            self.widget_events
                .push(UiWidgetEvent::ComboOpen { node: cid, open: false });
        }
    }

    /// Returns `true` when a node (or a scrollbar drag) received the press:
    /// the press is then consumed by the UI layer and paired with its release.
    fn on_pointer_down(&mut self, button: PointerButton, layout: &UiLayout) -> bool {
        self.pressed_button = Some(button);
        if button != PointerButton::Left {
            return false;
        }
        // A new press ends any scrollbar drag in progress.
        self.stop_scroll_drag();
        // A new press starts a new gesture: drop any stale recipient so every
        // release pairs with its own press.
        self.pressed = None;
        let pointer = self.pointer;
        // Scrollbar thumb / track press: capture the drag on the `Scroll`
        // node (the bar is drawn on top of the scroll content, so it wins
        // over the child under the pointer).
        if let Some(scroll_id) = self.scrollbar_at(layout, pointer) {
            let geo = match &self.nodes[scroll_id.index()].kind {
                NodeKind::Scroll(s) => Self::scrollbar_geometry(layout, scroll_id, s),
                _ => None,
            };
            if let Some((track, thumb, max_off, applied)) = geo {
                let horizontal = matches!(
                    &self.nodes[scroll_id.index()].kind,
                    NodeKind::Scroll(s) if s.horizontal
                );
                self.pressed = Some(scroll_id);
                if let NodeKind::Scroll(s) = &mut self.nodes[scroll_id.index()].kind {
                    let t_off = if max_off > 0.0 {
                        (applied / max_off).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let thumb_pos = if horizontal {
                        track.x + (track.w - thumb) * t_off
                    } else {
                        track.y + (track.h - thumb) * t_off
                    };
                    let pointer_pos = if horizontal { pointer[0] } else { pointer[1] };
                    s.dragging = true;
                    s.drag_grab = pointer_pos - (thumb_pos + thumb * 0.5);
                    s.drag_start_offset = if horizontal { s.offset_x } else { s.offset };
                }
                self.bump_visual();
                return true;
            }
        }
        let Some(id) = self.hit_test(layout, pointer) else {
            return false;
        };
        // A press anywhere but an open `ComboBox` closes its popup first.
        self.close_open_combos(Some(id));
        if self.nodes[id.index()].state == State::Disabled {
            return false;
        }
        let rect = layout.rect(id);
        let scale = layout.scale.scale;
        let focusable = self.nodes[id.index()].focusable;
        if focusable {
            self.set_focus_internal(Some(id));
        }
        self.pressed = Some(id);
        let mut wevents: Vec<UiWidgetEvent> = Vec::new();
        let mut action = None;
        let mut dirty = false;
        let mut visual = false;
        match &mut self.nodes[id.index()].kind {
            NodeKind::Slider(d) => {
                d.dragging = true;
                let v = slider_value_at(d, rect, scale, pointer[0]);
                if (v - d.value).abs() > 1e-6 {
                    d.value = v;
                    action = Some(UiAction::ValueChanged(id, v));
                    dirty = true;
                }
            }
            NodeKind::Tabs(t) => {
                if let Some(tab) = t.tab_at(rect, pointer[0]) {
                    if t.active != tab {
                        t.active = tab;
                        action = Some(UiAction::TabChanged(id, tab));
                        dirty = true;
                    }
                }
            }
            NodeKind::VirtualList(l) => {
                if let Some(row) = l.row_at(rect, scale, pointer[1]) {
                    l.selected = Some(row);
                    visual = true;
                    action = Some(UiAction::RowClicked(id, row));
                }
            }
            NodeKind::Modal(m) => {
                if m.close_on_backdrop {
                    action = Some(UiAction::Dismiss(id));
                }
            }
            NodeKind::EditBox(d) => {
                // A press focuses the box and puts the caret at the end.
                let end = d.text.len();
                if d.cursor != end {
                    d.cursor = end;
                    dirty = true;
                }
                d.blink_t = 0.0;
            }
            NodeKind::ComboBox(c) => {
                if c.open {
                    // A press on a popup row selects it; anywhere else closes
                    // the popup (the box itself toggles it closed).
                    if let Some(row) = c.row_at(rect, scale, pointer[1]) {
                        let changed = c.selected != Some(row);
                        c.selected = Some(row);
                        c.ensure_visible();
                        if changed {
                            wevents.push(UiWidgetEvent::ComboChanged {
                                node: id,
                                index: row,
                            });
                        }
                    }
                    c.open = false;
                    c.hover = None;
                    visual = true;
                    wevents.push(UiWidgetEvent::ComboOpen {
                        node: id,
                        open: false,
                    });
                } else if !c.items.is_empty() {
                    c.open = true;
                    c.ensure_visible();
                    c.hover = None;
                    visual = true;
                    wevents.push(UiWidgetEvent::ComboOpen { node: id, open: true });
                }
            }
            _ => {}
        }
        if dirty {
            self.touch(id);
        }
        if visual {
            self.bump_visual();
        }
        if let Some(a) = action {
            self.actions.push(a);
        }
        for ev in wevents {
            self.widget_events.push(ev);
        }
        self.refresh_visual(id);
        // Only an interactive widget (or a modal) claims the press; a press
        // on a plain layout node stays an "empty" press for the host.
        self.claims_pointer(id)
    }

    /// Whether `id` or one of its ancestors is an interactive widget that
    /// claims pointer input: buttons, toggles, sliders, scrolling
    /// containers, tabs, lists, text fields, drop-down lists and modals.
    /// Plain layout nodes (`View`, `Text`, `Image`, `Spacer`, `ProgressBar`,
    /// `Tooltip`) do not claim a gesture, so a click on the screen background
    /// remains an "empty click" for the host (plan 54 UI1).
    fn claims_pointer(&self, id: NodeId) -> bool {
        let mut cur = Some(id);
        while let Some(node_id) = cur {
            let node = &self.nodes[node_id.index()];
            if matches!(
                &node.kind,
                NodeKind::Button(_)
                    | NodeKind::Checkbox(_)
                    | NodeKind::Slider(_)
                    | NodeKind::Scroll(_)
                    | NodeKind::Tabs(_)
                    | NodeKind::VirtualList(_)
                    | NodeKind::EditBox(_)
                    | NodeKind::ComboBox(_)
                    | NodeKind::Modal(_)
            ) {
                return true;
            }
            cur = node.parent;
        }
        false
    }

    /// Returns `true` when the release belongs to a press that a node
    /// received: the release is delivered to the same recipient as the press
    /// (the pressed node, not whatever is under the pointer now) and is
    /// consumed even when the pointer left the widget.
    fn on_pointer_up(&mut self, button: PointerButton, layout: &UiLayout) -> bool {
        if self.pressed_button != Some(button) {
            return false;
        }
        self.pressed_button = None;
        if button != PointerButton::Left {
            return false;
        }
        let Some(pid) = self.pressed.take() else {
            return false;
        };
        let hit = self.hit_test(layout, self.pointer);
        let inside = hit == Some(pid);
        let mut action = None;
        let mut dirty = false;
        let mut visual_change = false;
        match &mut self.nodes[pid.index()].kind {
            NodeKind::Slider(d) => {
                if d.dragging {
                    d.dragging = false;
                    dirty = true;
                }
            }
            NodeKind::Scroll(s) => {
                if s.dragging {
                    s.dragging = false;
                    visual_change = true;
                }
            }
            NodeKind::Checkbox(c) => {
                if inside {
                    c.checked = !c.checked;
                    action = Some(UiAction::Checked(pid, c.checked));
                    dirty = true;
                }
            }
            NodeKind::Button(_) => {
                if inside {
                    action = Some(UiAction::Click(pid));
                }
            }
            _ => {}
        }
        if dirty {
            self.touch(pid);
        }
        if visual_change {
            self.bump_visual();
        }
        if let Some(a) = action {
            self.actions.push(a);
        }
        self.refresh_visual(pid);
        // The release stays consumed only when the press recipient is an
        // interactive widget (plain layout nodes leave the gesture to the
        // host as an "empty click").
        self.claims_pointer(pid)
    }

    /// Returns `true` when a scroll container, virtual list or open
    /// `ComboBox` popup under the pointer claimed the wheel.
    fn on_wheel(&mut self, delta_y: f32, layout: &UiLayout) -> bool {
        if !delta_y.is_finite() || delta_y == 0.0 {
            return false;
        }
        let Some(hit) = self.hit_test(layout, self.pointer) else {
            return false;
        };
        let mut cur = Some(hit);
        while let Some(id) = cur {
            let kind = &self.nodes[id.index()].kind;
            if matches!(kind, NodeKind::Scroll(_)) {
                let scale = layout.scale.scale;
                let horizontal = matches!(kind, NodeKind::Scroll(s) if s.horizontal);
                let max_px = if horizontal {
                    layout.scroll_max_x(id)
                } else {
                    layout.scroll_max(id)
                };
                let max_dp = if scale > 0.0 { max_px / scale } else { 0.0 };
                let mut changed = false;
                if let NodeKind::Scroll(s) = &mut self.nodes[id.index()].kind {
                    let slot = s.active_offset_mut();
                    let n = (*slot + delta_y).clamp(0.0, max_dp.max(0.0));
                    if (n - *slot).abs() > 1e-4 {
                        *slot = n;
                        changed = true;
                    }
                }
                if changed {
                    self.touch(id);
                    self.actions.push(UiAction::Scrolled(id));
                }
                return true;
            }
            if matches!(kind, NodeKind::VirtualList(_)) {
                let rect = layout.rect(id);
                let scale = layout.scale.scale;
                let mut changed = false;
                if let NodeKind::VirtualList(l) = &mut self.nodes[id.index()].kind {
                    let m = l.metrics(rect, scale);
                    let max_dp = if scale > 0.0 {
                        m.max_offset_px / scale
                    } else {
                        0.0
                    };
                    let n = (l.offset + delta_y).clamp(0.0, max_dp.max(0.0));
                    if (n - l.offset).abs() > 1e-4 {
                        l.offset = n;
                        changed = true;
                    }
                }
                if changed {
                    self.bump_visual();
                    self.actions.push(UiAction::Scrolled(id));
                }
                return true;
            }
            if matches!(kind, NodeKind::ComboBox(c) if c.open) {
                let step = if delta_y > 0.0 { 1 } else { -1 };
                let mut changed = false;
                if let NodeKind::ComboBox(c) = &mut self.nodes[id.index()].kind {
                    changed = c.scroll_rows(step);
                }
                if changed {
                    self.bump_visual();
                }
                return true;
            }
            cur = self.nodes[id.index()].parent;
        }
        false
    }

    /// Returns `true` when the key was handled by the UI layer: focus
    /// traversal, activation of the focused widget, Escape on a focused
    /// `EditBox` / open `ComboBox` / top modal, or arrows consumed by the
    /// focused widget (or moving focus).
    fn on_key(&mut self, key: UiKey, layout: &UiLayout) -> bool {
        match key {
            UiKey::Tab => {
                let next = self.focus_next(layout, self.focused, true);
                if next.is_some() {
                    self.set_focus_internal(next);
                }
                next.is_some()
            }
            UiKey::BackTab => {
                let prev = self.focus_next(layout, self.focused, false);
                if prev.is_some() {
                    self.set_focus_internal(prev);
                }
                prev.is_some()
            }
            UiKey::Enter | UiKey::Space => self.activate_focused(key),
            UiKey::Escape => self.on_escape(layout),
            UiKey::Left | UiKey::Right | UiKey::Up | UiKey::Down => self.on_arrow(key, layout),
        }
    }

    /// Escape: close the focused `ComboBox` popup, cancel the focused
    /// `EditBox` ([`UiWidgetEvent::EditCancel`]) or dismiss the top modal.
    fn on_escape(&mut self, layout: &UiLayout) -> bool {
        if let Some(id) = self.focused {
            let (handled, dirty, wevent) = match &mut self.nodes[id.index()].kind {
                NodeKind::ComboBox(c) if c.open => {
                    c.open = false;
                    c.hover = None;
                    (
                        true,
                        true,
                        Some(UiWidgetEvent::ComboOpen { node: id, open: false }),
                    )
                }
                NodeKind::EditBox(_) => (true, false, Some(UiWidgetEvent::EditCancel { node: id })),
                _ => (false, false, None),
            };
            if handled {
                if dirty {
                    self.touch(id);
                    self.bump_visual();
                }
                if let Some(ev) = wevent {
                    self.widget_events.push(ev);
                }
                return true;
            }
        }
        if let Some(m) = self.top_modal(layout) {
            self.actions.push(UiAction::Dismiss(m));
            return true;
        }
        false
    }

    /// Apply one [`TextInput`] command to the focused `EditBox` (ignored when
    /// the focus is elsewhere or the box is disabled). Text-changing commands
    /// queue [`UiWidgetEvent::EditText`]. Returns `true` whenever an enabled
    /// `EditBox` owns the keyboard, even if the command changed nothing.
    fn on_text_input(&mut self, input: TextInput) -> bool {
        let Some(id) = self.focused else { return false };
        let Some(node) = self.nodes.get(id.index()) else {
            return false;
        };
        if node.state == State::Disabled || !matches!(node.kind, NodeKind::EditBox(_)) {
            return false;
        }
        let mut full = None;
        let changed = match &mut self.nodes[id.index()].kind {
            NodeKind::EditBox(d) => {
                let changed = d.apply(input);
                if changed {
                    d.blink_t = 0.0;
                    if matches!(
                        input,
                        TextInput::Insert(_)
                            | TextInput::Backspace
                            | TextInput::Delete
                            | TextInput::Clear
                    ) {
                        full = Some(d.text.clone());
                    }
                }
                changed
            }
            _ => false,
        };
        if !changed {
            return true;
        }
        self.touch(id);
        if let Some(text) = full {
            self.widget_events.push(UiWidgetEvent::EditText { node: id, text });
        }
        true
    }

    /// Enter / Space on the focused widget. Returns `true` when the focused
    /// widget handled the key (`Button`/`Checkbox`/selected `VirtualList` row,
    /// `EditBox` submit on Enter, `ComboBox` popup toggle); `false` when the
    /// key belongs to the host (no focus, nothing focused, or an empty
    /// `ComboBox` that cannot open).
    fn activate_focused(&mut self, key: UiKey) -> bool {
        let Some(id) = self.focused else { return false };
        if self.nodes[id.index()].state == State::Disabled {
            return false;
        }
        let mut action = None;
        let mut dirty = false;
        let mut wevent = None;
        let mut handled = false;
        match &mut self.nodes[id.index()].kind {
            NodeKind::Button(_) => {
                action = Some(UiAction::Click(id));
                handled = true;
            }
            NodeKind::Checkbox(c) => {
                c.checked = !c.checked;
                action = Some(UiAction::Checked(id, c.checked));
                dirty = true;
                handled = true;
            }
            NodeKind::VirtualList(l) => {
                if let Some(sel) = l.selected {
                    action = Some(UiAction::RowClicked(id, sel));
                    handled = true;
                }
            }
            NodeKind::EditBox(d) => {
                // Enter submits; Space is a character (typed through
                // `UiEvent::Text`) and does nothing on its own.
                if key == UiKey::Enter {
                    wevent = Some(UiWidgetEvent::EditSubmit {
                        node: id,
                        text: d.text.clone(),
                    });
                    handled = true;
                }
            }
            NodeKind::ComboBox(c) => {
                // Enter / Space toggle the popup (an empty list never opens).
                if c.open {
                    c.open = false;
                    c.hover = None;
                    dirty = true;
                    wevent = Some(UiWidgetEvent::ComboOpen { node: id, open: false });
                    handled = true;
                } else if !c.items.is_empty() {
                    c.open = true;
                    c.ensure_visible();
                    c.hover = None;
                    dirty = true;
                    wevent = Some(UiWidgetEvent::ComboOpen { node: id, open: true });
                    handled = true;
                }
            }
            _ => {}
        }
        if dirty {
            self.touch(id);
        }
        if let Some(a) = action {
            self.actions.push(a);
        }
        if let Some(ev) = wevent {
            self.widget_events.push(ev);
        }
        handled
    }

    /// Arrows: the focused widget (slider / tabs / virtual list / `EditBox`
    /// caret / `ComboBox` selection) handles them; otherwise focus moves to
    /// the next focusable node. Returns `true` when the key was handled by
    /// the UI layer.
    fn on_arrow(&mut self, key: UiKey, layout: &UiLayout) -> bool {
        let forward = matches!(key, UiKey::Right | UiKey::Down);
        if let Some(id) = self.focused {
            let rect = layout.rect(id);
            let scale = layout.scale.scale;
            let mut action = None;
            let mut dirty = false;
            let mut visual = false;
            let mut combo_change: Option<u32> = None;
            let mut handled = true;
            match &mut self.nodes[id.index()].kind {
                NodeKind::Slider(d) => {
                    let step = if d.step > 0.0 {
                        d.step
                    } else {
                        let range = d.max - d.min;
                        if range > 0.0 {
                            range / 20.0
                        } else {
                            1.0
                        }
                    };
                    let delta = if forward { step } else { -step };
                    let v = d.clamp(d.value + delta);
                    if (v - d.value).abs() > 1e-6 {
                        d.value = v;
                        action = Some(UiAction::ValueChanged(id, v));
                        dirty = true;
                    }
                }
                NodeKind::Tabs(t) => {
                    if !t.tabs.is_empty() && matches!(key, UiKey::Left | UiKey::Right) {
                        let n = t.tabs.len() as i32;
                        let cur = t.active as i32;
                        let next = (cur + if forward { 1 } else { -1 }).clamp(0, n - 1) as u32;
                        if next != t.active {
                            t.active = next;
                            action = Some(UiAction::TabChanged(id, next));
                            dirty = true;
                        }
                    } else {
                        handled = false;
                    }
                }
                NodeKind::VirtualList(l) => {
                    if matches!(key, UiKey::Up | UiKey::Down) && !l.items.is_empty() {
                        let m = l.metrics(rect, scale);
                        let n = l.items.len() as i32;
                        let cur = l.selected.map(|s| s as i32).unwrap_or(-1);
                        let next = (cur + if forward { 1 } else { -1 }).clamp(0, n - 1) as u32;
                        l.selected = Some(next);
                        visual = true;
                        action = Some(UiAction::RowClicked(id, next));
                        // Keep the selected row inside the viewport.
                        let row_top = next as f32 * m.row_height_px;
                        let row_bot = row_top + m.row_height_px;
                        let mut off = m.offset_px;
                        if row_top < off {
                            off = row_top;
                        }
                        if row_bot > off + rect.h {
                            off = row_bot - rect.h;
                        }
                        off = off.clamp(0.0, m.max_offset_px);
                        if (off - m.offset_px).abs() > 0.01 && scale > 0.0 {
                            l.offset = off / scale;
                        }
                    } else {
                        handled = false;
                    }
                }
                NodeKind::EditBox(d) => match key {
                    UiKey::Left => {
                        dirty = d.move_left();
                        handled = true;
                    }
                    UiKey::Right => {
                        dirty = d.move_right();
                        handled = true;
                    }
                    _ => handled = false,
                },
                NodeKind::ComboBox(c) => match key {
                    UiKey::Up | UiKey::Down => {
                        let n = c.items.len() as i32;
                        if n > 0 {
                            let delta = if key == UiKey::Up { -1 } else { 1 };
                            let cur = match c.selected {
                                Some(s) => s as i32,
                                None if delta > 0 => -1,
                                None => 0,
                            };
                            let next = (cur + delta).clamp(0, n - 1) as u32;
                            if c.selected != Some(next) {
                                c.selected = Some(next);
                                c.ensure_visible();
                                combo_change = Some(next);
                                dirty = true;
                            }
                        }
                        handled = true;
                    }
                    _ => handled = false,
                },
                _ => {
                    handled = false;
                }
            }
            if dirty {
                self.touch(id);
            }
            if visual {
                self.bump_visual();
            }
            if let Some(a) = action {
                self.actions.push(a);
            }
            if let Some(index) = combo_change {
                self.widget_events
                    .push(UiWidgetEvent::ComboChanged { node: id, index });
            }
            if handled {
                return true;
            }
        }
        let next = self.focus_next(layout, self.focused, forward);
        if next.is_some() {
            self.set_focus_internal(next);
            return true;
        }
        false
    }

    /// `FocusLost` clears hover / pressed / focus. Returns `true` when there
    /// was any pointer or keyboard state to clear.
    fn on_focus_lost(&mut self) -> bool {
        let had_state = self.pressed_button.is_some()
            || self.pressed.is_some()
            || self.hovered.is_some()
            || self.focused.is_some();
        self.cancel_pointer();
        self.return_focus.fill(None);
        if self.set_focus(None) {
            self.actions.push(UiAction::FocusChanged(None));
        }
        had_state
    }

    fn cancel_pointer(&mut self) {
        self.pressed_button = None;
        let pressed = self.pressed.take();
        if let Some(pid) = pressed {
            let mut ended_drag = false;
            match &mut self.nodes[pid.index()].kind {
                NodeKind::Slider(d) => d.dragging = false,
                NodeKind::Scroll(s) => {
                    if s.dragging {
                        s.dragging = false;
                        ended_drag = true;
                    }
                }
                _ => {}
            }
            if ended_drag {
                self.bump_visual();
            }
        }
        let old_hover = self.hovered.take();
        if let Some(o) = old_hover {
            self.clear_pointer_parts(o);
            self.refresh_visual(o);
        }
        if let Some(p) = pressed {
            self.refresh_visual(p);
        }
    }

    /// Advance time-driven state (hover highlight fade, modal backdrop fade,
    /// tooltip hover delay). Returns `true` when anything changed; layout is
    /// not invalidated, only the draw revision changes.
    pub fn advance(&mut self, dt: f32) -> bool {
        if !dt.is_finite() || dt <= 0.0 {
            return false;
        }
        const FADE_SECS: f32 = 0.12;
        let focused = self.focused;
        let mut visual = false;
        let mut tooltip_changed: Vec<NodeId> = Vec::new();
        let mut tooltip_dirty: Vec<NodeId> = Vec::new();
        for i in 0..self.nodes.len() {
            let parent_hover = self.nodes[i]
                .parent
                .map(|p| self.nodes[p.index()].state == State::Hover)
                .unwrap_or(false);
            let node = &mut self.nodes[i];
            let target = match &node.kind {
                NodeKind::Modal(m) => {
                    if m.animated {
                        if m.open {
                            1.0
                        } else {
                            0.0
                        }
                    } else {
                        node.anim_t
                    }
                }
                _ => {
                    if node.state == State::Disabled {
                        0.0
                    } else if matches!(node.state, State::Hover | State::Pressed | State::Focus) {
                        1.0
                    } else {
                        0.0
                    }
                }
            };
            if (node.anim_t - target).abs() > 1e-6 {
                let step = dt / FADE_SECS;
                node.anim_t = if target > node.anim_t {
                    (node.anim_t + step).min(target)
                } else {
                    (node.anim_t - step).max(target)
                };
                visual = true;
            }
            if let NodeKind::Tooltip(t) = &mut node.kind {
                if t.delay > 0.0 {
                    if parent_hover {
                        t.hover_time += dt;
                        if !t.visible && t.hover_time >= t.delay {
                            t.visible = true;
                            tooltip_changed.push(NodeId(i as u32));
                        }
                    } else {
                        t.hover_time = 0.0;
                        if t.visible {
                            t.visible = false;
                            tooltip_dirty.push(NodeId(i as u32));
                        }
                    }
                }
            }
            if let NodeKind::EditBox(d) = &mut node.kind {
                if focused == Some(NodeId(i as u32)) && node.state != State::Disabled {
                    let before = d.cursor_visible();
                    let period = if d.blink_period > 0.0 {
                        d.blink_period
                    } else {
                        EDITBOX_BLINK_PERIOD
                    };
                    d.blink_t = (d.blink_t + dt) % period;
                    if d.cursor_visible() != before {
                        visual = true;
                    }
                } else if d.blink_t != 0.0 {
                    d.blink_t = 0.0;
                }
            }
        }
        for id in tooltip_changed.into_iter().chain(tooltip_dirty) {
            self.touch(id);
        }
        if visual {
            self.bump_visual();
        }
        visual
    }

    /// Deepest visible node accepting pointer events at `point` (topmost,
    /// i.e. last in tree order, wins). While a modal is open only the modal
    /// subtree receives hits (a hit on the backdrop returns the modal node).
    pub fn hit_test(&self, layout: &UiLayout, point: [f32; 2]) -> Option<NodeId> {
        if !point[0].is_finite() || !point[1].is_finite() {
            return None;
        }
        if let Some(m) = self.input_modal() {
            if !layout.is_visible(m) {
                return None;
            }
            if let Some(hit) = self.hit_rec(m, layout, point) {
                return Some(hit);
            }
            return if layout.rect(m).contains(point) {
                Some(m)
            } else {
                None
            };
        }
        self.hit_rec(self.root, layout, point)
    }

    fn hit_rec(&self, id: NodeId, layout: &UiLayout, point: [f32; 2]) -> Option<NodeId> {
        if !layout.is_visible(id) {
            return None;
        }
        let node = &self.nodes[id.index()];
        if !node.visible || node.state == State::Disabled || node.modal().is_some_and(|m| !m.open) {
            return None;
        }
        let inside = layout.rect(id).contains(point)
            || combo_popup_contains(node, layout.rect(id), layout.scale.scale, point);
        if !inside {
            return None;
        }
        // Later siblings are on top: iterate children in reverse. Because the
        // point must be inside this node's rect (or the popup of an open
        // `ComboBox`), clipped children (Scroll / clip_children) are
        // automatically excluded outside the viewport.
        for &child in node.children.iter().rev() {
            if let Some(hit) = self.hit_rec(child, layout, point) {
                return Some(hit);
            }
        }
        if node.pointer_events && node.state != State::Disabled {
            Some(id)
        } else {
            None
        }
    }

    #[inline]
    fn focusable(&self, id: NodeId, layout: &UiLayout) -> bool {
        let node = &self.nodes[id.index()];
        node.focusable
            && node.visible
            && node.state != State::Disabled
            && layout.is_visible(id)
    }

    /// Next focusable node in tree (pre-)order, wrapping around. `None` when
    /// nothing is focusable.
    pub fn focus_next(
        &self,
        layout: &UiLayout,
        current: Option<NodeId>,
        forward: bool,
    ) -> Option<NodeId> {
        let mut order: Vec<NodeId> = Vec::new();
        self.focus_walk(self.focus_root(layout), layout, &mut order);
        if order.is_empty() {
            return None;
        }
        let idx = current.and_then(|c| order.iter().position(|&id| id == c));
        let next = match idx {
            Some(i) => {
                if forward {
                    (i + 1) % order.len()
                } else if i == 0 {
                    order.len() - 1
                } else {
                    i - 1
                }
            }
            None => {
                if forward {
                    0
                } else {
                    order.len() - 1
                }
            }
        };
        Some(order[next])
    }

    fn focus_root(&self, layout: &UiLayout) -> NodeId {
        self.input_modal().or_else(|| self.top_modal(layout)).unwrap_or(self.root)
    }

    fn focus_walk(&self, id: NodeId, layout: &UiLayout, out: &mut Vec<NodeId>) {
        if !layout.is_visible(id) || !self.allowed(id, None) {
            return;
        }
        if self.focusable(id, layout) {
            out.push(id);
        }
        for &child in &self.nodes[id.index()].children {
            self.focus_walk(child, layout, out);
        }
    }

    /// First focusable node (in tree order).
    pub fn focus_first(&self, layout: &UiLayout) -> Option<NodeId> {
        let mut order: Vec<NodeId> = Vec::new();
        self.focus_walk(self.focus_root(layout), layout, &mut order);
        order.first().copied()
    }

    /// All focusable nodes in tree order (debug/tests helper).
    pub fn focus_order(&self, layout: &UiLayout) -> Vec<NodeId> {
        let mut order = Vec::new();
        self.focus_walk(self.focus_root(layout), layout, &mut order);
        order
    }
}

/// Convenience for tests/debug: whether `rect` lies inside `viewport` with the
/// given tolerance in pixels.
pub fn rect_inside(rect: Rect, viewport: [f32; 2], eps: f32) -> bool {
    rect.x >= -eps
        && rect.y >= -eps
        && rect.right() <= viewport[0] + eps
        && rect.bottom() <= viewport[1] + eps
}

/// Hit-test helper: an open `ComboBox` also owns the popup rect below its box.
fn combo_popup_contains(node: &UiNode, rect: Rect, scale: f32, point: [f32; 2]) -> bool {
    match &node.kind {
        NodeKind::ComboBox(c) => c.popup_rect(rect, scale).is_some_and(|r| r.contains(point)),
        _ => false,
    }
}
