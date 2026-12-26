//! Layout engine: converts [`UiTree`] into a `taffy` tree, computes flex/grid
//! layout in physical pixels and caches the result by dirty revision,
//! viewport and user scale.

use std::time::Instant;

use taffy::style_helpers;
use taffy::{
    AlignContent, AlignItems as TAlignItems, AvailableSpace, Dimension as TDimension,
    Display as TDisplay, FlexDirection as TFlexDirection, FlexWrap, GridTemplateComponent,
    LengthPercentage, LengthPercentageAuto, Position as TPosition, Rect as TRect, Size as TSize,
    Style as TStyle, TaffyTree, TrackSizingFunction,
};

use crate::style::{ResolvedStyle, TextWrap};
use crate::text::{ShapeRequest, TextShaper};
use crate::tree::{
    AlignItems, Anchor, AnchorH, AnchorV, Display, FlexDirection, JustifyContent, NodeId,
    NodeKind, UiNode, UiTree, When,
};
use crate::units::{Dimension, Rect, UiScale};

/// Result of one layout pass, indexed by [`NodeId`].
#[derive(Clone, Debug)]
pub struct UiLayout {
    pub rects: Vec<Rect>,
    /// Effective visibility (user flag + breakpoint condition + ancestors).
    pub visible: Vec<bool>,
    /// Content height (pixels) of each `Scroll` node (0 for other nodes).
    pub scroll_content: Vec<f32>,
    /// Clamped scroll offset actually applied (pixels) per `Scroll` node.
    pub scroll_offsets: Vec<f32>,
    /// Content width (pixels) of each horizontal `Scroll` node.
    pub scroll_content_x: Vec<f32>,
    /// Clamped horizontal scroll offset applied (pixels) per `Scroll` node.
    pub scroll_offsets_x: Vec<f32>,
    /// Physical viewport size in pixels.
    pub viewport: [f32; 2],
    pub scale: UiScale,
}

impl Default for UiLayout {
    fn default() -> Self {
        Self {
            rects: Vec::new(),
            visible: Vec::new(),
            scroll_content: Vec::new(),
            scroll_offsets: Vec::new(),
            scroll_content_x: Vec::new(),
            scroll_offsets_x: Vec::new(),
            viewport: [0.0, 0.0],
            scale: UiScale::from_viewport([UiScale::BASE_WIDTH, UiScale::BASE_HEIGHT], 1.0),
        }
    }
}

impl UiLayout {
    #[inline]
    pub fn rect(&self, id: NodeId) -> Rect {
        self.rects
            .get(id.index())
            .copied()
            .unwrap_or(Rect::default())
    }

    #[inline]
    pub fn is_visible(&self, id: NodeId) -> bool {
        self.visible.get(id.index()).copied().unwrap_or(false)
    }

    /// Content height in pixels of a `Scroll` node.
    #[inline]
    pub fn scroll_content(&self, id: NodeId) -> f32 {
        self.scroll_content
            .get(id.index())
            .copied()
            .unwrap_or(0.0)
    }

    /// Applied (clamped) scroll offset in pixels.
    #[inline]
    pub fn scroll_offset(&self, id: NodeId) -> f32 {
        self.scroll_offsets
            .get(id.index())
            .copied()
            .unwrap_or(0.0)
    }

    /// Maximum scroll offset (`content - viewport`) in pixels.
    #[inline]
    pub fn scroll_max(&self, id: NodeId) -> f32 {
        (self.scroll_content(id) - self.rect(id).h).max(0.0)
    }

    /// Content width in pixels of a horizontal `Scroll` node.
    #[inline]
    pub fn scroll_content_x(&self, id: NodeId) -> f32 {
        self.scroll_content_x
            .get(id.index())
            .copied()
            .unwrap_or(0.0)
    }

    /// Applied horizontal scroll offset in pixels.
    #[inline]
    pub fn scroll_offset_x(&self, id: NodeId) -> f32 {
        self.scroll_offsets_x
            .get(id.index())
            .copied()
            .unwrap_or(0.0)
    }

    /// Maximum horizontal scroll offset (`content - viewport`) in pixels.
    #[inline]
    pub fn scroll_max_x(&self, id: NodeId) -> f32 {
        (self.scroll_content_x(id) - self.rect(id).w).max(0.0)
    }

    pub fn viewport_rect(&self) -> Rect {
        Rect::new(0.0, 0.0, self.viewport[0], self.viewport[1])
    }
}

#[derive(Clone, Copy, PartialEq)]
struct CacheKey {
    revision: u64,
    viewport: [u32; 2],
    user_scale: u32,
}

/// Cached layout engine. Buffers (taffy tree, rects, visibility) are reused
/// between recomputations.
pub struct LayoutEngine {
    taffy: TaffyTree<NodeId>,
    mapping: Vec<taffy::NodeId>,
    cache_key: Option<CacheKey>,
    cache: UiLayout,
    /// Total full layout computations.
    pub layout_count: u64,
    /// Number of `layout()` calls served from the cache.
    pub cache_hits: u64,
    /// Duration of the last full layout in microseconds.
    pub last_layout_us: f32,
    /// Duration of the last cache-hit call in microseconds.
    pub last_hit_us: f32,
}

impl Default for LayoutEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl LayoutEngine {
    pub fn new() -> Self {
        Self {
            taffy: TaffyTree::new(),
            mapping: Vec::new(),
            cache_key: None,
            cache: UiLayout::default(),
            layout_count: 0,
            cache_hits: 0,
            last_layout_us: 0.0,
            last_hit_us: 0.0,
        }
    }

    /// Drop the cached result; the next `layout()` recomputes.
    pub fn invalidate(&mut self) {
        self.cache_key = None;
    }

    pub fn layout_cache(&self) -> &UiLayout {
        &self.cache
    }

    /// Lay out `tree` for a physical `viewport` and user scale multiplier.
    /// Returns the cached result without recomputation when nothing changed.
    pub fn layout(
        &mut self,
        tree: &UiTree,
        shaper: &mut TextShaper,
        viewport: [f32; 2],
        user_scale: f32,
    ) -> &UiLayout {
        let vw = if viewport[0].is_finite() {
            viewport[0].max(1.0)
        } else {
            1.0
        };
        let vh = if viewport[1].is_finite() {
            viewport[1].max(1.0)
        } else {
            1.0
        };
        let scale = UiScale::from_viewport([vw, vh], user_scale);
        let key = CacheKey {
            revision: tree.revision(),
            viewport: [vw.to_bits(), vh.to_bits()],
            user_scale: scale.user_scale.to_bits(),
        };
        if self.cache_key == Some(key) {
            self.cache_hits += 1;
            return &self.cache;
        }
        let started = Instant::now();
        self.recompute(tree, shaper, [vw, vh], scale);
        self.last_layout_us = started.elapsed().as_secs_f32() * 1e6;
        self.cache_key = Some(key);
        self.layout_count += 1;
        &self.cache
    }

    fn recompute(&mut self, tree: &UiTree, shaper: &mut TextShaper, viewport: [f32; 2], scale: UiScale) {
        let nodes = tree.nodes();
        let n = nodes.len();
        self.taffy.clear();
        self.mapping.clear();
        self.mapping.reserve(n);
        for (i, node) in nodes.iter().enumerate() {
            let when_ok = node.when.map(|w| w.matches(viewport)).unwrap_or(true);
            let visible = node.visible && when_ok && kind_visible(&node.kind);
            let extra = when_extra(node, viewport);
            let resolved = tree.theme().resolve_with(node, extra);
            let mut style = build_taffy_style(node, &resolved, &scale, visible);
            // Direct children of a `Scroll` container keep their height
            // instead of shrinking to the viewport (content overflows and is
            // scrolled/clipped instead).
            if let Some(p) = node.parent {
                if matches!(nodes[p.index()].kind, NodeKind::Scroll(_)) {
                    style.flex_shrink = 0.0;
                }
            }
            let taffy_id = self
                .taffy
                .new_leaf_with_context(style, NodeId(i as u32))
                .expect("taffy leaf allocation");
            self.mapping.push(taffy_id);
        }
        // Attach children (parents always precede children in the arena).
        for node in nodes {
            if node.children.is_empty() {
                continue;
            }
            let children: Vec<taffy::NodeId> = node
                .children
                .iter()
                .map(|c| self.mapping[c.index()])
                .collect();
            let parent_t = self.mapping[node.id.index()];
            self.taffy
                .set_children(parent_t, &children)
                .expect("taffy set_children");
        }

        let root_t = self.mapping[0];
        let tree_ref = tree;
        let shaper_ref = shaper;
        let taffy = &mut self.taffy;
        let _ = taffy.compute_layout_with_measure(
            root_t,
            TSize {
                width: AvailableSpace::Definite(viewport[0]),
                height: AvailableSpace::Definite(viewport[1]),
            },
            |inputs, _node, ctx, style| {
                let Some(our_id) = ctx.copied() else {
                    return taffy::compute_leaf_layout(inputs, style, |_, _| 0.0, |_, _| TSize::ZERO);
                };
                let node = &tree_ref.nodes()[our_id.index()];
                taffy::compute_leaf_layout(inputs, style, |_, _| 0.0, |known, avail| {
                    measure_leaf(node, tree_ref, shaper_ref, &scale, known, avail)
                })
            },
        );

        // Extract absolute rectangles.
        let cache = &mut self.cache;
        cache.viewport = viewport;
        cache.scale = scale;
        cache.rects.clear();
        cache.rects.resize(n, Rect::default());
        cache.visible.clear();
        cache.visible.resize(n, false);
        cache.scroll_content.clear();
        cache.scroll_content.resize(n, 0.0);
        cache.scroll_offsets.clear();
        cache.scroll_offsets.resize(n, 0.0);
        cache.scroll_content_x.clear();
        cache.scroll_content_x.resize(n, 0.0);
        cache.scroll_offsets_x.clear();
        cache.scroll_offsets_x.resize(n, 0.0);
        for (i, node) in nodes.iter().enumerate() {
            let layout = self.taffy.layout(self.mapping[i]).copied().unwrap_or_default();
            let (mut x, mut y) = (layout.location.x, layout.location.y);
            if let Some(parent) = node.parent {
                let pr = cache.rects[parent.index()];
                x += pr.x;
                y += pr.y;
            }
            let w = layout.size.width;
            let h = layout.size.height;
            cache.rects[i] = Rect::new(
                sanitize(x),
                sanitize(y),
                sanitize(w).max(0.0),
                sanitize(h).max(0.0),
            );
            let parent_visible = node.parent.map(|p| cache.visible[p.index()]).unwrap_or(true);
            let when_ok = node.when.map(|w| w.matches(viewport)).unwrap_or(true);
            cache.visible[i] = node.visible && when_ok && kind_visible(&node.kind) && parent_visible;
        }

        // Anchor post-pass: position anchored nodes inside their parent rect
        // and shift their subtrees.
        for (i, node) in nodes.iter().enumerate() {
            let Some(anchor) = node.anchor else { continue };
            if !cache.visible[i] {
                continue;
            }
            let parent_rect = match node.parent {
                Some(p) => cache.rects[p.index()],
                None => Rect::new(0.0, 0.0, viewport[0], viewport[1]),
            };
            let r = cache.rects[i];
            let off_x = scale.dp(anchor.offset[0]);
            let off_y = scale.dp(anchor.offset[1]);
            let nx = match anchor.h {
                AnchorH::Left => parent_rect.x + off_x,
                AnchorH::Right => parent_rect.right() - r.w - off_x,
                AnchorH::Center => parent_rect.x + (parent_rect.w - r.w) * 0.5 + off_x,
                AnchorH::Stretch => parent_rect.x + off_x,
            };
            let ny = match anchor.v {
                AnchorV::Top => parent_rect.y + off_y,
                AnchorV::Bottom => parent_rect.bottom() - r.h - off_y,
                AnchorV::Center => parent_rect.y + (parent_rect.h - r.h) * 0.5 + off_y,
                AnchorV::Stretch => parent_rect.y + off_y,
            };
            let dx = nx - r.x;
            let dy = ny - r.y;
            if dx != 0.0 || dy != 0.0 {
                shift_subtree(&mut cache.rects, tree, NodeId(i as u32), dx, dy);
            }
        }

        // Scroll post-pass: measure content of every `Scroll` node (height
        // for vertical, width for horizontal), clamp its offset and shift
        // its children by the applied offset. Processed in reverse tree
        // order so nested scrolls are shifted before their parents measure
        // them.
        for i in (0..n).rev() {
            if !cache.visible[i] {
                continue;
            }
            let node = &nodes[i];
            let (offset_dp, horizontal) = match &node.kind {
                NodeKind::Scroll(s) => (s.active_offset(), s.horizontal),
                _ => continue,
            };
            let rect = cache.rects[i];
            if horizontal {
                let mut content_right = 0.0f32;
                for &child in &node.children {
                    let cr = cache.rects[child.index()];
                    content_right = content_right.max(cr.right() - rect.x);
                }
                let content_w = content_right.max(rect.w).max(0.0);
                let max_off = (content_w - rect.w).max(0.0);
                let off = (offset_dp.max(0.0) * scale.scale).min(max_off);
                cache.scroll_content_x[i] = content_w;
                cache.scroll_offsets_x[i] = off;
                cache.scroll_content[i] = rect.h;
                if off != 0.0 {
                    for &child in &node.children {
                        shift_subtree(&mut cache.rects, tree, child, -off, 0.0);
                    }
                }
            } else {
                let mut content_bottom = 0.0f32;
                for &child in &node.children {
                    let cr = cache.rects[child.index()];
                    content_bottom = content_bottom.max(cr.bottom() - rect.y);
                }
                let content_h = content_bottom.max(rect.h).max(0.0);
                let max_off = (content_h - rect.h).max(0.0);
                let off = (offset_dp.max(0.0) * scale.scale).min(max_off);
                cache.scroll_content[i] = content_h;
                cache.scroll_offsets[i] = off;
                cache.scroll_content_x[i] = rect.w;
                if off != 0.0 {
                    for &child in &node.children {
                        shift_subtree(&mut cache.rects, tree, child, 0.0, -off);
                    }
                }
            }
        }

        // Tooltip post-pass: clamp visible tooltips into the viewport so they
        // never stick out at the edges (multi-line tooltips included).
        for i in 0..n {
            if !cache.visible[i] {
                continue;
            }
            if !matches!(nodes[i].kind, NodeKind::Tooltip(_)) {
                continue;
            }
            let r = cache.rects[i];
            if r.w <= 0.0 || r.h <= 0.0 {
                continue;
            }
            let mut dx = 0.0f32;
            let mut dy = 0.0f32;
            if r.w >= viewport[0] {
                dx = -r.x;
            } else if r.x < 0.0 {
                dx = -r.x;
            } else if r.right() > viewport[0] {
                dx = viewport[0] - r.right();
            }
            if r.h >= viewport[1] {
                dy = -r.y;
            } else if r.y < 0.0 {
                dy = -r.y;
            } else if r.bottom() > viewport[1] {
                dy = viewport[1] - r.bottom();
            }
            if dx != 0.0 || dy != 0.0 {
                shift_subtree(&mut cache.rects, tree, NodeId(i as u32), dx, dy);
            }
        }
    }
}

/// Widget kinds whose visibility is driven by their own data flags.
fn kind_visible(kind: &NodeKind) -> bool {
    match kind {
        NodeKind::Modal(m) => m.open,
        NodeKind::Tooltip(t) => t.visible,
        _ => true,
    }
}

#[inline]
fn sanitize(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

fn when_patch(node: &UiNode, viewport: [f32; 2]) -> Option<&crate::style::StyleOverride> {
    match node.when {
        Some(w) if w.matches(viewport) => node.when_style.as_ref(),
        _ => None,
    }
}

fn when_extra(node: &UiNode, viewport: [f32; 2]) -> Option<&crate::style::StyleOverride> {
    when_patch(node, viewport)
}

fn shift_subtree(rects: &mut [Rect], tree: &UiTree, id: NodeId, dx: f32, dy: f32) {
    let idx = id.index();
    if idx >= rects.len() {
        return;
    }
    rects[idx].translate(dx, dy);
    for &child in &tree.nodes()[idx].children {
        shift_subtree(rects, tree, child, dx, dy);
    }
}

fn dim(d: Dimension, scale: &UiScale) -> TDimension {
    match d {
        Dimension::Auto => TDimension::auto(),
        Dimension::Dp(v) => TDimension::length(scale.dp(v)),
        Dimension::Percent(v) => TDimension::percent(v / 100.0),
        Dimension::Vw(v) => TDimension::length(scale.vw(v)),
        Dimension::Vh(v) => TDimension::length(scale.vh(v)),
    }
}

fn dim_lpa(d: Dimension, scale: &UiScale) -> LengthPercentageAuto {
    match d {
        Dimension::Auto => LengthPercentageAuto::auto(),
        Dimension::Dp(v) => LengthPercentageAuto::length(scale.dp(v)),
        Dimension::Percent(v) => LengthPercentageAuto::percent(v / 100.0),
        Dimension::Vw(v) => LengthPercentageAuto::length(scale.vw(v)),
        Dimension::Vh(v) => LengthPercentageAuto::length(scale.vh(v)),
    }
}

fn grid_track(d: Dimension, scale: &UiScale) -> GridTemplateComponent<String> {
    match d {
        Dimension::Auto => GridTemplateComponent::Single(TrackSizingFunction {
            min: taffy::MinTrackSizingFunction::auto(),
            max: taffy::MaxTrackSizingFunction::auto(),
        }),
        Dimension::Dp(_) | Dimension::Vw(_) | Dimension::Vh(_) | Dimension::Percent(_) => {
            match d {
                Dimension::Percent(v) => {
                    let track: TrackSizingFunction =
                        style_helpers::percent::<f32, TrackSizingFunction>(v / 100.0);
                    GridTemplateComponent::Single(track)
                }
                other => {
                    let px = match other {
                        Dimension::Dp(v) => scale.dp(v),
                        Dimension::Vw(v) => scale.vw(v),
                        Dimension::Vh(v) => scale.vh(v),
                        _ => 0.0,
                    };
                    let track: TrackSizingFunction =
                        style_helpers::length::<f32, TrackSizingFunction>(px);
                    GridTemplateComponent::Single(track)
                }
            }
        }
    }
}

fn build_taffy_style(
    node: &UiNode,
    resolved: &ResolvedStyle<'_>,
    scale: &UiScale,
    visible: bool,
) -> TStyle {
    let mut s = TStyle::default();
    s.display = if visible {
        match node.flex.display {
            Display::Flex => TDisplay::Flex,
            Display::Grid => TDisplay::Grid,
        }
    } else {
        TDisplay::None
    };
    s.box_sizing = taffy::BoxSizing::BorderBox;
    s.flex_direction = match node.flex.direction {
        FlexDirection::Row => TFlexDirection::Row,
        FlexDirection::Column => TFlexDirection::Column,
    };
    s.flex_wrap = if node.flex.wrap {
        FlexWrap::Wrap
    } else {
        FlexWrap::NoWrap
    };
    s.align_items = match node.flex.align_items {
        AlignItems::Stretch => TAlignItems::STRETCH,
        AlignItems::Start => TAlignItems::FLEX_START,
        AlignItems::Center => TAlignItems::CENTER,
        AlignItems::End => TAlignItems::FLEX_END,
    };
    s.justify_content = match node.flex.justify_content {
        JustifyContent::Start => AlignContent::FLEX_START,
        JustifyContent::Center => AlignContent::CENTER,
        JustifyContent::End => AlignContent::FLEX_END,
        JustifyContent::SpaceBetween => AlignContent::SPACE_BETWEEN,
    };
    let gap = LengthPercentage::length(scale.dp(node.flex.gap.max(0.0)));
    s.gap = TSize {
        width: gap,
        height: gap,
    };
    s.size = TSize {
        width: dim(node.flex.width, scale),
        height: dim(node.flex.height, scale),
    };
    s.min_size = TSize {
        width: dim_lpa(node.flex.min_width, scale),
        height: dim_lpa(node.flex.min_height, scale),
    };
    s.max_size = TSize {
        width: dim_lpa(node.flex.max_width, scale),
        height: dim_lpa(node.flex.max_height, scale),
    };
    s.flex_grow = node.flex.grow.max(0.0);
    s.flex_shrink = node.flex.shrink.max(0.0);
    s.aspect_ratio = node.flex.aspect_ratio;

    let pad = resolved.padding;
    s.padding = TRect {
        left: LengthPercentage::length(scale.dp(pad.left.max(0.0))),
        right: LengthPercentage::length(scale.dp(pad.right.max(0.0))),
        top: LengthPercentage::length(scale.dp(pad.top.max(0.0))),
        bottom: LengthPercentage::length(scale.dp(pad.bottom.max(0.0))),
    };
    let bw = resolved
        .border
        .map(|b| scale.dp(b.width.max(0.0)))
        .unwrap_or(0.0);
    s.border = TRect {
        left: LengthPercentage::length(bw),
        right: LengthPercentage::length(bw),
        top: LengthPercentage::length(bw),
        bottom: LengthPercentage::length(bw),
    };

    s.position = if node.anchor.is_some() {
        TPosition::Absolute
    } else {
        TPosition::Relative
    };
    let mut inset = TRect {
        left: LengthPercentageAuto::auto(),
        right: LengthPercentageAuto::auto(),
        top: LengthPercentageAuto::auto(),
        bottom: LengthPercentageAuto::auto(),
    };
    if let Some(anchor) = node.anchor {
        let ox = scale.dp(anchor.offset[0]);
        let oy = scale.dp(anchor.offset[1]);
        if anchor.h == AnchorH::Stretch && node.flex.width.is_auto() {
            inset.left = LengthPercentageAuto::length(ox);
            inset.right = LengthPercentageAuto::length(ox);
        } else {
            inset.left = LengthPercentageAuto::length(0.0);
        }
        if anchor.v == AnchorV::Stretch && node.flex.height.is_auto() {
            inset.top = LengthPercentageAuto::length(oy);
            inset.bottom = LengthPercentageAuto::length(oy);
        } else {
            inset.top = LengthPercentageAuto::length(0.0);
        }
    }
    s.inset = inset;

    if matches!(node.flex.display, Display::Grid) {
        if !node.flex.grid_columns.is_empty() {
            s.grid_template_columns = node
                .flex
                .grid_columns
                .iter()
                .map(|d| grid_track(*d, scale))
                .collect();
        }
        if !node.flex.grid_rows.is_empty() {
            s.grid_template_rows = node
                .flex
                .grid_rows
                .iter()
                .map(|d| grid_track(*d, scale))
                .collect();
        }
    }
    s
}

fn measure_leaf(
    node: &UiNode,
    tree: &UiTree,
    shaper: &mut TextShaper,
    scale: &UiScale,
    known: TSize<Option<f32>>,
    avail: TSize<AvailableSpace>,
) -> TSize<f32> {
    let text = match (&node.kind, node.children.is_empty()) {
        (NodeKind::Text(t), _) => Some(t.as_str()),
        (NodeKind::Button(t), true) => Some(t.as_str()),
        (NodeKind::Tooltip(t), _) => Some(t.text.as_str()),
        (NodeKind::Checkbox(c), _) => Some(c.label.as_str()),
        _ => None,
    };
    if let Some(text) = text {
        if !text.is_empty() {
            let extra = when_patch(node, scale.viewport);
            let style = tree.theme().resolve_with(node, extra);
            let px = scale.dp(style.font_size);
            let avail_w = known.width.or(match avail.width {
                AvailableSpace::Definite(w) => Some(w),
                _ => None,
            });
            let wrap = style.line_wrap == TextWrap::Wrap;
            let max_width = if wrap || style.ellipsis {
                avail_w.filter(|w| w.is_finite() && *w > 0.0)
            } else {
                None
            };
            let req = ShapeRequest {
                text,
                family: style.family,
                px,
                weight: style.font_weight,
                wrap,
                max_width,
                ellipsis: style.ellipsis,
                max_lines: style.max_lines,
            };
            let runs: &[crate::text::TextRun] = if matches!(
                node.kind,
                NodeKind::Text(_) | NodeKind::Button(_)
            ) {
                &node.runs
            } else {
                &[]
            };
            let id = if runs.is_empty() {
                shaper.shape(&req)
            } else {
                shaper.shape_runs(&req, runs)
            };
            let shaped = shaper.shaped(id);
            let mut w = sanitize(shaped.width).max(0.0);
            let mut h = sanitize(shaped.height).max(0.0);
            if matches!(node.kind, NodeKind::Checkbox(_)) {
                // Box + gap + label.
                w += scale.dp(18.0) + scale.dp(8.0);
                h = h.max(scale.dp(18.0));
            }
            return TSize { width: w, height: h };
        }
        if matches!(node.kind, NodeKind::Checkbox(_)) {
            return TSize {
                width: scale.dp(18.0),
                height: scale.dp(18.0),
            };
        }
    }
    match &node.kind {
        NodeKind::Tabs(t) => TSize {
            width: 0.0,
            height: scale.dp(t.tab_height.max(1.0)),
        },
        NodeKind::Slider(_) => TSize {
            width: 0.0,
            height: scale.dp(24.0),
        },
        NodeKind::EditBox(d) => {
            let extra = when_patch(node, scale.viewport);
            let style = tree.theme().resolve_with(node, extra);
            let px = scale.dp(style.font_size);
            let mut w = 0.0f32;
            let mut h = 0.0f32;
            for text in [d.text.as_str(), d.placeholder.as_str()] {
                if text.is_empty() {
                    continue;
                }
                let id = shaper.shape(&ShapeRequest {
                    text,
                    family: style.family,
                    px,
                    weight: style.font_weight,
                    wrap: false,
                    max_width: None,
                    ellipsis: false,
                    max_lines: 0,
                });
                let shaped = shaper.shaped(id);
                if shaped.width.is_finite() {
                    w = w.max(shaped.width.max(0.0));
                }
                if shaped.height.is_finite() {
                    h = h.max(shaped.height.max(0.0));
                }
            }
            if h <= 0.0 {
                h = px * 1.2;
            }
            TSize {
                width: w + scale.dp(2.0),
                height: h,
            }
        }
        NodeKind::ComboBox(c) => {
            let extra = when_patch(node, scale.viewport);
            let style = tree.theme().resolve_with(node, extra);
            let px = scale.dp(style.font_size);
            let mut w = scale.dp(24.0);
            if let Some(text) = c.selected_text() {
                if !text.is_empty() {
                    let id = shaper.shape(&ShapeRequest {
                        text,
                        family: style.family,
                        px,
                        weight: style.font_weight,
                        wrap: false,
                        max_width: None,
                        ellipsis: false,
                        max_lines: 0,
                    });
                    let tw = shaper.shaped(id).width;
                    if tw.is_finite() {
                        w += tw.max(0.0);
                    }
                }
            }
            TSize {
                width: w,
                // The box height is `row_height` including the border.
                height: (scale.dp(c.row_height.max(1.0))
                    - style
                        .border
                        .map(|b| scale.dp(b.width.max(0.0)) * 2.0)
                        .unwrap_or(0.0))
                    .max(0.0),
            }
        }
        NodeKind::ProgressBar(p) => TSize {
            width: 0.0,
            height: scale.dp(p.thickness.max(1.0)),
        },
        _ => TSize::ZERO,
    }
}

/// Evaluate a [`When`] condition directly (used by tests and tooling).
pub fn when_matches(when: &When, viewport: [f32; 2]) -> bool {
    when.matches(viewport)
}

/// Resolved node style for draw/hit purposes, including active breakpoint
/// style overrides.
pub fn resolved_style<'a>(
    tree: &'a UiTree,
    node: &'a UiNode,
    layout: &UiLayout,
) -> ResolvedStyle<'a> {
    let extra = match node.when {
        Some(w) if w.matches(layout.viewport) => node.when_style.as_ref(),
        _ => None,
    };
    tree.theme().resolve_with(node, extra)
}

#[allow(dead_code)]
fn _anchor_reference(_: Anchor) {}
