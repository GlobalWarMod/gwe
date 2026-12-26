//! Styles, design tokens, themes and interaction states.
//!
//! Authoring types (`StyleOverride`, `Style`) carry owned values; the layout
//! and draw passes use [`Theme::resolve`], which returns a borrowed
//! [`ResolvedStyle`] so hot paths stay allocation-free.

/// Straight RGBA colour, components in `0..=1`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Default for Color {
    fn default() -> Self {
        Self::TRANSPARENT
    }
}

impl Color {
    pub const TRANSPARENT: Self = Self {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };
    pub const WHITE: Self = Self {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };
    pub const BLACK: Self = Self {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };

    pub const fn rgba(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    pub const fn rgb(r: f32, g: f32, b: f32) -> Self {
        Self { r, g, b, a: 1.0 }
    }

    pub const fn from_rgba8(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self {
            r: r as f32 / 255.0,
            g: g as f32 / 255.0,
            b: b as f32 / 255.0,
            a: a as f32 / 255.0,
        }
    }

    pub const fn from_rgb8(r: u8, g: u8, b: u8) -> Self {
        Self::from_rgba8(r, g, b, 255)
    }

    #[inline]
    pub const fn to_array(self) -> [f32; 4] {
        [self.r, self.g, self.b, self.a]
    }

    pub fn with_alpha(mut self, a: f32) -> Self {
        self.a = a.clamp(0.0, 1.0);
        self
    }

    #[inline]
    pub fn is_transparent(&self) -> bool {
        self.a <= 0.0
    }
}

/// Insets in design units (`dp`).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct EdgeInsets {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl EdgeInsets {
    pub const fn zero() -> Self {
        Self {
            left: 0.0,
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
        }
    }
    pub const fn all(v: f32) -> Self {
        Self {
            left: v,
            top: v,
            right: v,
            bottom: v,
        }
    }
    pub const fn xy(x: f32, y: f32) -> Self {
        Self {
            left: x,
            top: y,
            right: x,
            bottom: y,
        }
    }
    pub const fn ltrb(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Border {
    pub color: Color,
    /// Width in design units (`dp`).
    pub width: f32,
}

impl Border {
    pub const fn new(color: Color, width: f32) -> Self {
        Self { color, width }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TextWrap {
    #[default]
    NoWrap,
    Wrap,
}

/// Text properties, authored in `dp`.
#[derive(Clone, Debug, PartialEq)]
pub struct TextStyle {
    /// `None` = theme default family.
    pub family: Option<String>,
    /// Font size in `dp`.
    pub size: f32,
    pub weight: u32,
    pub color: Color,
    pub align: TextAlign,
    pub wrap: TextWrap,
    /// Append `…` when the text does not fit.
    pub ellipsis: bool,
    /// Maximum number of lines (`0` = unlimited, only meaningful with wrap).
    pub max_lines: u32,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            family: None,
            size: 16.0,
            weight: 400,
            color: Color::WHITE,
            align: TextAlign::Left,
            wrap: TextWrap::NoWrap,
            ellipsis: false,
            max_lines: 0,
        }
    }
}

/// Fully resolved style description (owned).
#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    pub background: Option<Color>,
    pub border: Option<Border>,
    /// Corner radius in `dp` (carried to vertices for the SDF render path).
    pub radius: f32,
    pub padding: EdgeInsets,
    pub text: TextStyle,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            background: None,
            border: None,
            radius: 0.0,
            padding: EdgeInsets::zero(),
            text: TextStyle::default(),
        }
    }
}

/// Inline / state overrides applied on top of a base style.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StyleOverride {
    pub background: Option<Color>,
    pub border: Option<Border>,
    pub radius: Option<f32>,
    pub padding: Option<EdgeInsets>,
    pub family: Option<String>,
    pub font_size: Option<f32>,
    pub font_weight: Option<u32>,
    pub text_color: Option<Color>,
    pub text_align: Option<TextAlign>,
    pub line_wrap: Option<TextWrap>,
    pub ellipsis: Option<bool>,
    pub max_lines: Option<u32>,
}

impl StyleOverride {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Apply all set fields onto `style`.
    pub fn apply(&self, style: &mut Style) {
        if let Some(v) = self.background {
            style.background = Some(v);
        }
        if let Some(v) = self.border {
            style.border = Some(v);
        }
        if let Some(v) = self.radius {
            style.radius = v;
        }
        if let Some(v) = self.padding {
            style.padding = v;
        }
        if let Some(v) = &self.family {
            style.text.family = Some(v.clone());
        }
        if let Some(v) = self.font_size {
            style.text.size = v;
        }
        if let Some(v) = self.font_weight {
            style.text.weight = v;
        }
        if let Some(v) = self.text_color {
            style.text.color = v;
        }
        if let Some(v) = self.text_align {
            style.text.align = v;
        }
        if let Some(v) = self.line_wrap {
            style.text.wrap = v;
        }
        if let Some(v) = self.ellipsis {
            style.text.ellipsis = v;
        }
        if let Some(v) = self.max_lines {
            style.text.max_lines = v;
        }
    }
}

/// Interaction state of a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum State {
    #[default]
    Normal,
    Hover,
    Pressed,
    Focus,
    Disabled,
}

impl State {
    pub const COUNT: usize = 5;
    pub const ALL: [State; Self::COUNT] = [
        State::Normal,
        State::Hover,
        State::Pressed,
        State::Focus,
        State::Disabled,
    ];

    #[inline]
    pub const fn index(self) -> usize {
        match self {
            State::Normal => 0,
            State::Hover => 1,
            State::Pressed => 2,
            State::Focus => 3,
            State::Disabled => 4,
        }
    }
}

/// Design tokens of a [`Theme`].
#[derive(Clone, Debug)]
pub struct Tokens {
    pub background: Color,
    pub surface: Color,
    pub surface_alt: Color,
    pub primary: Color,
    pub primary_hover: Color,
    pub primary_pressed: Color,
    pub text: Color,
    pub text_muted: Color,
    pub border: Color,
    pub accent: Color,
    pub focus_ring: Color,
    pub disabled_bg: Color,
    pub disabled_text: Color,
    pub font_family: String,
    pub font_size_small: f32,
    pub font_size_body: f32,
    pub font_size_title: f32,
    pub spacing_xs: f32,
    pub spacing_sm: f32,
    pub spacing_md: f32,
    pub spacing_lg: f32,
    pub radius_small: f32,
    pub radius_medium: f32,
    pub radius_large: f32,
}

impl Default for Tokens {
    fn default() -> Self {
        Self {
            background: Color::from_rgb8(14, 16, 22),
            surface: Color::from_rgb8(24, 28, 36),
            surface_alt: Color::from_rgb8(38, 44, 58),
            primary: Color::from_rgb8(198, 152, 62),
            primary_hover: Color::from_rgb8(224, 178, 84),
            primary_pressed: Color::from_rgb8(160, 120, 46),
            text: Color::from_rgb8(230, 234, 240),
            text_muted: Color::from_rgb8(148, 156, 170),
            border: Color::from_rgb8(76, 86, 106),
            accent: Color::from_rgb8(86, 156, 214),
            focus_ring: Color::from_rgb8(122, 180, 240),
            disabled_bg: Color::from_rgb8(48, 52, 60),
            disabled_text: Color::from_rgb8(110, 116, 128),
            font_family: "DroidSans".to_string(),
            font_size_small: 12.0,
            font_size_body: 16.0,
            font_size_title: 24.0,
            spacing_xs: 4.0,
            spacing_sm: 8.0,
            spacing_md: 12.0,
            spacing_lg: 16.0,
            radius_small: 4.0,
            radius_medium: 8.0,
            radius_large: 12.0,
        }
    }
}

/// Theme: design tokens plus default widget styling rules.
#[derive(Clone, Debug, Default)]
pub struct Theme {
    pub tokens: Tokens,
}

impl Theme {
    pub fn new(tokens: Tokens) -> Self {
        Self { tokens }
    }

    /// Default style of a button in the given state.
    pub fn button_style(&self, state: State) -> Style {
        let t = &self.tokens;
        let (bg, fg, border) = match state {
            State::Normal => (t.surface_alt, t.text, t.border),
            State::Hover => (t.primary_hover, t.background, t.primary),
            State::Pressed => (t.primary_pressed, t.background, t.primary_pressed),
            State::Focus => (t.surface_alt, t.text, t.focus_ring),
            State::Disabled => (t.disabled_bg, t.disabled_text, t.disabled_bg),
        };
        Style {
            background: Some(bg),
            border: Some(Border::new(border, 1.0)),
            radius: t.radius_small,
            padding: EdgeInsets::xy(t.spacing_md, t.spacing_sm),
            text: TextStyle {
                family: None,
                size: t.font_size_body,
                weight: 400,
                color: fg,
                align: TextAlign::Center,
                wrap: TextWrap::NoWrap,
                ellipsis: false,
                max_lines: 0,
            },
        }
    }

    /// Resolve the effective style of a node (borrowing family names, so the
    /// hot path performs no allocations).
    pub fn resolve<'a>(&'a self, node: &'a crate::tree::UiNode) -> ResolvedStyle<'a> {
        self.resolve_with(node, None)
    }

    /// Like [`Theme::resolve`], with an extra patch applied after inline
    /// style and before node state overrides (used for breakpoint `when_style`).
    pub fn resolve_with<'a>(
        &'a self,
        node: &'a crate::tree::UiNode,
        extra: Option<&'a StyleOverride>,
    ) -> ResolvedStyle<'a> {
        let is_button = matches!(node.kind, crate::tree::NodeKind::Button(_));
        // Base style from the theme.
        let mut background = None;
        let mut border = None;
        let mut radius = 0.0f32;
        let mut padding = EdgeInsets::zero();
        let mut family: Option<&'a str> = None;
        let mut font_size = self.tokens.font_size_body;
        let mut font_weight = 400u32;
        let mut text_color = self.tokens.text;
        let mut text_align = TextAlign::Left;
        let mut line_wrap = TextWrap::NoWrap;
        let mut ellipsis = false;
        let mut max_lines = 0u32;

        if is_button {
            let base = self.button_style(State::Normal);
            background = base.background;
            border = base.border;
            radius = base.radius;
            padding = base.padding;
            font_size = base.text.size;
            font_weight = base.text.weight;
            text_color = base.text.color;
            text_align = base.text.align;
            line_wrap = base.text.wrap;
            ellipsis = base.text.ellipsis;
            max_lines = base.text.max_lines;
            if node.state != State::Normal {
                let st = self.button_style(node.state);
                if let Some(v) = st.background {
                    background = Some(v);
                }
                if let Some(v) = st.border {
                    border = Some(v);
                }
                text_color = st.text.color;
            }
        } else {
            // Default styles for UI-3 widgets (state-aware tokens; inline
            // style overrides and state patches still win below).
            use crate::tree::NodeKind;
            let t = &self.tokens;
            let focus_border = node.state == State::Focus;
            let disabled = node.state == State::Disabled;
            match &node.kind {
                NodeKind::Scroll(_) | NodeKind::VirtualList(_) => {
                    background = Some(if disabled { t.disabled_bg } else { t.surface });
                    border = Some(if focus_border {
                        Border::new(t.focus_ring, 2.0)
                    } else {
                        Border::new(t.border, 1.0)
                    });
                    radius = t.radius_small;
                    padding = EdgeInsets::zero();
                    text_color = if disabled { t.disabled_text } else { t.text };
                    font_size = t.font_size_small;
                    font_weight = 400;
                }
                NodeKind::Slider(_) => {
                    radius = t.radius_small;
                    if focus_border {
                        border = Some(Border::new(t.focus_ring, 2.0));
                    }
                    text_color = if disabled { t.disabled_text } else { t.text };
                }
                NodeKind::Checkbox(_) => {
                    if focus_border {
                        border = Some(Border::new(t.focus_ring, 2.0));
                    }
                    font_size = t.font_size_body;
                    text_color = if disabled { t.disabled_text } else { t.text };
                }
                NodeKind::Tabs(_) => {
                    radius = t.radius_small;
                    if focus_border {
                        border = Some(Border::new(t.focus_ring, 2.0));
                    }
                    font_size = t.font_size_small;
                    text_color = if disabled { t.disabled_text } else { t.text };
                }
                NodeKind::Tooltip(_) => {
                    background = Some(t.surface_alt);
                    border = Some(Border::new(t.border, 1.0));
                    radius = t.radius_small;
                    padding = EdgeInsets::xy(t.spacing_sm, t.spacing_xs);
                    font_size = t.font_size_small;
                    text_color = t.text;
                }
                NodeKind::EditBox(_) => {
                    background = Some(if disabled { t.disabled_bg } else { t.surface });
                    border = Some(if focus_border {
                        Border::new(t.focus_ring, 2.0)
                    } else {
                        Border::new(t.border, 1.0)
                    });
                    radius = t.radius_small;
                    padding = EdgeInsets::xy(t.spacing_sm, t.spacing_xs);
                    font_size = t.font_size_body;
                    font_weight = 400;
                    text_color = if disabled { t.disabled_text } else { t.text };
                }
                NodeKind::ComboBox(_) => {
                    background = Some(if disabled { t.disabled_bg } else { t.surface_alt });
                    border = Some(if focus_border {
                        Border::new(t.focus_ring, 2.0)
                    } else {
                        Border::new(t.border, 1.0)
                    });
                    radius = t.radius_small;
                    padding = EdgeInsets::xy(t.spacing_sm, 0.0);
                    font_size = t.font_size_body;
                    font_weight = 400;
                    text_color = if disabled { t.disabled_text } else { t.text };
                }
                NodeKind::ProgressBar(_) => {
                    radius = t.radius_small;
                    font_size = t.font_size_small;
                    text_color = if disabled { t.disabled_text } else { t.text };
                }
                _ => {}
            }
        }

        // Inline style of the node overrides theme defaults.
        let ov = &node.style;
        if let Some(v) = ov.background {
            background = Some(v);
        }
        if let Some(v) = ov.border {
            border = Some(v);
        }
        if let Some(v) = ov.radius {
            radius = v;
        }
        if let Some(v) = ov.padding {
            padding = v;
        }
        if let Some(v) = ov.family.as_deref() {
            family = Some(v);
        }
        if let Some(v) = ov.font_size {
            font_size = v;
        }
        if let Some(v) = ov.font_weight {
            font_weight = v;
        }
        if let Some(v) = ov.text_color {
            text_color = v;
        }
        if let Some(v) = ov.text_align {
            text_align = v;
        }
        if let Some(v) = ov.line_wrap {
            line_wrap = v;
        }
        if let Some(v) = ov.ellipsis {
            ellipsis = v;
        }
        if let Some(v) = ov.max_lines {
            max_lines = v;
        }

        if let Some(patch) = extra {
            if let Some(v) = patch.background {
                background = Some(v);
            }
            if let Some(v) = patch.border {
                border = Some(v);
            }
            if let Some(v) = patch.radius {
                radius = v;
            }
            if let Some(v) = patch.padding {
                padding = v;
            }
            if let Some(v) = patch.family.as_deref() {
                family = Some(v);
            }
            if let Some(v) = patch.font_size {
                font_size = v;
            }
            if let Some(v) = patch.font_weight {
                font_weight = v;
            }
            if let Some(v) = patch.text_color {
                text_color = v;
            }
            if let Some(v) = patch.text_align {
                text_align = v;
            }
            if let Some(v) = patch.line_wrap {
                line_wrap = v;
            }
            if let Some(v) = patch.ellipsis {
                ellipsis = v;
            }
            if let Some(v) = patch.max_lines {
                max_lines = v;
            }
        }
        // Node-level state override wins over everything.
        if let Some(patch) = node.state_patch(node.state) {
            if let Some(v) = patch.background {
                background = Some(v);
            }
            if let Some(v) = patch.border {
                border = Some(v);
            }
            if let Some(v) = patch.radius {
                radius = v;
            }
            if let Some(v) = patch.padding {
                padding = v;
            }
            if let Some(v) = patch.family.as_deref() {
                family = Some(v);
            }
            if let Some(v) = patch.font_size {
                font_size = v;
            }
            if let Some(v) = patch.font_weight {
                font_weight = v;
            }
            if let Some(v) = patch.text_color {
                text_color = v;
            }
            if let Some(v) = patch.text_align {
                text_align = v;
            }
            if let Some(v) = patch.line_wrap {
                line_wrap = v;
            }
            if let Some(v) = patch.ellipsis {
                ellipsis = v;
            }
            if let Some(v) = patch.max_lines {
                max_lines = v;
            }
        }

        ResolvedStyle {
            background,
            border,
            radius,
            padding,
            family: family.unwrap_or(&self.tokens.font_family),
            font_size,
            font_weight,
            text_color,
            text_align,
            line_wrap,
            ellipsis,
            max_lines,
        }
    }
}

/// Borrowed resolved style used by layout and draw passes.
#[derive(Clone, Copy, Debug)]
pub struct ResolvedStyle<'a> {
    pub background: Option<Color>,
    pub border: Option<Border>,
    /// Radius in `dp`.
    pub radius: f32,
    /// Padding in `dp`.
    pub padding: EdgeInsets,
    pub family: &'a str,
    /// Font size in `dp`.
    pub font_size: f32,
    pub font_weight: u32,
    pub text_color: Color,
    pub text_align: TextAlign,
    pub line_wrap: TextWrap,
    pub ellipsis: bool,
    pub max_lines: u32,
}
