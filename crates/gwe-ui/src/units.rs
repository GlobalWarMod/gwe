//! Units, DPI scaling and geometry primitives for the GWE UI core.
//!
//! Layout is authored in `dp` against a 1080p reference (`1920x1080`). The
//! adaptive factor is `min(width / 1920, height / 1080)`; a user multiplier
//! (clamped to `0.75..=2.0`) scales the whole UI on top of it.

/// A size/offset authored in design units.
///
/// * `Dp(v)` - design (logical) units, multiplied by [`UiScale::scale`].
/// * `Percent(v)` - percentage of the parent's content box (`0..=100`).
/// * `Vw(v)` / `Vh(v)` - percentage of the viewport width / height.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum Dimension {
    #[default]
    Auto,
    Dp(f32),
    Percent(f32),
    Vw(f32),
    Vh(f32),
}

impl Dimension {
    pub const fn auto() -> Self {
        Self::Auto
    }
    pub const fn dp(v: f32) -> Self {
        Self::Dp(v)
    }
    pub const fn pct(v: f32) -> Self {
        Self::Percent(v)
    }
    pub const fn vw(v: f32) -> Self {
        Self::Vw(v)
    }
    pub const fn vh(v: f32) -> Self {
        Self::Vh(v)
    }
    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// DPI / resolution scaling state for one layout pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiScale {
    /// Effective factor: `adaptive * user_scale`.
    pub scale: f32,
    /// User multiplier (clamped to `0.75..=2.0`).
    pub user_scale: f32,
    /// Physical viewport size in pixels.
    pub viewport: [f32; 2],
}

impl UiScale {
    pub const BASE_WIDTH: f32 = 1920.0;
    pub const BASE_HEIGHT: f32 = 1080.0;
    pub const MIN_USER_SCALE: f32 = 0.75;
    pub const MAX_USER_SCALE: f32 = 2.0;

    /// Build the scale for a physical viewport and user multiplier.
    pub fn from_viewport(viewport: [f32; 2], user_scale: f32) -> Self {
        let user = if user_scale.is_finite() {
            user_scale.clamp(Self::MIN_USER_SCALE, Self::MAX_USER_SCALE)
        } else {
            1.0
        };
        let w = viewport[0].max(1.0);
        let h = viewport[1].max(1.0);
        let adaptive = (w / Self::BASE_WIDTH).min(h / Self::BASE_HEIGHT).max(0.1);
        let mut scale = adaptive * user;
        if !scale.is_finite() || scale <= 0.0 {
            scale = 1.0;
        }
        Self {
            scale,
            user_scale: user,
            viewport: [w, h],
        }
    }

    /// Convert design units into physical pixels.
    #[inline]
    pub fn dp(&self, dp: f32) -> f32 {
        dp * self.scale
    }

    /// Physical pixels pass through unchanged.
    #[inline]
    pub fn px(&self, px: f32) -> f32 {
        px
    }

    #[inline]
    pub fn vw(&self, vw: f32) -> f32 {
        self.viewport[0] * vw / 100.0
    }

    #[inline]
    pub fn vh(&self, vh: f32) -> f32 {
        self.viewport[1] * vh / 100.0
    }

    /// Resolve a [`Dimension`] to a physical-pixel length. `Auto` yields `None`.
    pub fn resolve(&self, dim: Dimension) -> Option<f32> {
        match dim {
            Dimension::Auto => None,
            Dimension::Dp(v) => Some(self.dp(v)),
            Dimension::Percent(_) => None, // resolved by the layout engine against the parent
            Dimension::Vw(v) => Some(self.vw(v)),
            Dimension::Vh(v) => Some(self.vh(v)),
        }
    }
}

/// Axis-aligned rectangle in physical pixels (origin top-left).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    #[inline]
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    #[inline]
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    #[inline]
    pub fn center(&self) -> [f32; 2] {
        [self.x + self.w * 0.5, self.y + self.h * 0.5]
    }

    #[inline]
    pub fn contains(&self, point: [f32; 2]) -> bool {
        point[0] >= self.x
            && point[1] >= self.y
            && point[0] < self.x + self.w
            && point[1] < self.y + self.h
    }

    /// Shrink the rectangle by physical-pixel insets.
    #[inline]
    pub fn inset(&self, left: f32, top: f32, right: f32, bottom: f32) -> Rect {
        Rect {
            x: self.x + left,
            y: self.y + top,
            w: (self.w - left - right).max(0.0),
            h: (self.h - top - bottom).max(0.0),
        }
    }

    /// Intersection of two rectangles; `None` when they do not overlap.
    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 > x0 && y1 > y0 {
            Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
        } else {
            None
        }
    }

    #[inline]
    pub fn is_finite(&self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.w.is_finite() && self.h.is_finite()
    }

    #[inline]
    pub fn translate(&mut self, dx: f32, dy: f32) {
        self.x += dx;
        self.y += dy;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_reference_resolutions() {
        let s = UiScale::from_viewport([1920.0, 1080.0], 1.0);
        assert!((s.scale - 1.0).abs() < 1e-6);
        let s = UiScale::from_viewport([1280.0, 720.0], 1.0);
        assert!((s.scale - 2.0 / 3.0).abs() < 1e-6);
        let s = UiScale::from_viewport([2560.0, 1080.0], 1.0);
        assert!((s.scale - 1.0).abs() < 1e-6);
        let s = UiScale::from_viewport([3840.0, 2160.0], 1.0);
        assert!((s.scale - 2.0).abs() < 1e-6);
    }

    #[test]
    fn user_scale_clamps() {
        let s = UiScale::from_viewport([1920.0, 1080.0], 5.0);
        assert!((s.user_scale - 2.0).abs() < 1e-6);
        assert!((s.scale - 2.0).abs() < 1e-6);
        let s = UiScale::from_viewport([1920.0, 1080.0], 0.1);
        assert!((s.user_scale - 0.75).abs() < 1e-6);
        assert!((s.scale - 0.75).abs() < 1e-6);
    }
}
