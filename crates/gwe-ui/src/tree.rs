//! Retained UI tree: nodes, layout properties, authoring builders, hit-test
//! and keyboard/gamepad focus traversal.

use crate::layout::UiLayout;
use crate::style::{Border, Color, EdgeInsets, State, StyleOverride, TextAlign, TextWrap, Theme};
use crate::units::{Dimension, Rect};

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
    pub children: Vec<NodeId>,
    pub parent: Option<NodeId>,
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
            _ => None,
        }
    }
}

/// Retained UI tree. Nodes live in a flat arena; children are created in
/// parent-first order, which layout and draw passes rely on.
#[derive(Clone, Debug)]
pub struct UiTree {
    nodes: Vec<UiNode>,
    theme: Theme,
    revision: u64,
    root: NodeId,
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
            children: Vec::new(),
            parent: None,
        };
        Self {
            nodes: vec![root],
            theme,
            revision: 1,
            root: NodeId(0),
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

    /// Mark the tree as changed so layout/draw caches are invalidated.
    pub fn mark_dirty(&mut self) {
        self.revision = self.revision.wrapping_add(1);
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
        self.mark_dirty();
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
            children: Vec::new(),
            parent: Some(parent),
        };
        self.nodes.push(node);
        self.nodes[parent.index()].children.push(id);
        self.mark_dirty();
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

    pub fn set_state(&mut self, id: NodeId, state: State) {
        let node = &mut self.nodes[id.index()];
        if node.state != state {
            node.state = state;
            self.mark_dirty();
        }
    }

    pub fn set_state_style(&mut self, id: NodeId, state: State, patch: StyleOverride) {
        let node = &mut self.nodes[id.index()];
        node.state_styles.push((state, patch));
        self.mark_dirty();
    }

    pub fn set_style(&mut self, id: NodeId, patch: StyleOverride) {
        self.nodes[id.index()].style = patch;
        self.mark_dirty();
    }

    pub fn set_when(&mut self, id: NodeId, when: Option<When>) {
        self.nodes[id.index()].when = when;
        self.mark_dirty();
    }

    pub fn set_flex(&mut self, id: NodeId, flex: FlexProps) {
        self.nodes[id.index()].flex = flex;
        self.mark_dirty();
    }

    pub fn flex_mut(&mut self, id: NodeId) -> &mut FlexProps {
        self.mark_dirty();
        &mut self.nodes[id.index()].flex
    }

    pub fn set_text(&mut self, id: NodeId, text: impl Into<String>) {
        let node = &mut self.nodes[id.index()];
        match &mut node.kind {
            NodeKind::Text(t) | NodeKind::Button(t) => *t = text.into(),
            _ => return,
        }
        self.mark_dirty();
    }

    /// Deepest visible node accepting pointer events at `point` (topmost,
    /// i.e. last in tree order, wins). Clip/scroll is not implemented yet.
    pub fn hit_test(&self, layout: &UiLayout, point: [f32; 2]) -> Option<NodeId> {
        if !point[0].is_finite() || !point[1].is_finite() {
            return None;
        }
        self.hit_rec(self.root, layout, point)
    }

    fn hit_rec(&self, id: NodeId, layout: &UiLayout, point: [f32; 2]) -> Option<NodeId> {
        if !layout.is_visible(id) {
            return None;
        }
        let node = &self.nodes[id.index()];
        if !layout.rect(id).contains(point) {
            return None;
        }
        // Later siblings are on top: iterate children in reverse.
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
        self.focus_walk(self.root, layout, &mut order);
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

    fn focus_walk(&self, id: NodeId, layout: &UiLayout, out: &mut Vec<NodeId>) {
        if !layout.is_visible(id) {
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
        self.focus_walk(self.root, layout, &mut order);
        order.first().copied()
    }

    /// All focusable nodes in tree order (debug/tests helper).
    pub fn focus_order(&self, layout: &UiLayout) -> Vec<NodeId> {
        let mut order = Vec::new();
        self.focus_walk(self.root, layout, &mut order);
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
