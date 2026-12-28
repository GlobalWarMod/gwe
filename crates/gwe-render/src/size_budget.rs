//! Final render-size validation (plan 94 D2).
//!
//! One place that checks the effective window / primary size after every
//! source (CLI, cvar, scaling, resize and the computed sizes of the extra
//! views) and the sizes of every frame texture against the real device limits
//! (`Capabilities`: `max_texture_dimension_2d`, layers, mip chain, copy row
//! alignment and `max_buffer_size`), all with checked arithmetic.

use crate::scene::{DEPTH_FORMAT, OFFSCREEN_COLOR_FORMAT};
use crate::view::{default_views, primary_view, RenderView};
use gwe_rhi::{Capabilities, Format, RhiError};

/// Highest multisample count modelled by the target plan (MSAA).
pub const MAX_SAMPLE_COUNT: u32 = 4;

/// Bounds of the primary window / render size (pixels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolutionBounds {
    pub min_width: u32,
    pub min_height: u32,
    pub max_width: u32,
    pub max_height: u32,
}

impl ResolutionBounds {
    /// Interactive window: the `--resolution` domain, 320..=7680 x 240..=4320.
    pub const WINDOW: Self = Self {
        min_width: 320,
        min_height: 240,
        max_width: 7680,
        max_height: 4320,
    };
    /// Diagnostic `--test-scene` mode: the procedural scene needs no HUD, so
    /// its agreed minimum is 64x64; the upper bounds match the window.
    pub const TEST_SCENE: Self = Self {
        min_width: 64,
        min_height: 64,
        max_width: 7680,
        max_height: 4320,
    };

    pub const fn for_test_scene(test_scene: bool) -> Self {
        if test_scene {
            Self::TEST_SCENE
        } else {
            Self::WINDOW
        }
    }

    /// Validates one final `width x height` pair (after every source).
    pub fn validate(&self, label: &str, width: u32, height: u32) -> Result<(), SizeLimitError> {
        if width == 0 || height == 0 {
            return Err(SizeLimitError::Zero {
                label: label.to_string(),
            });
        }
        if width < self.min_width || height < self.min_height {
            return Err(SizeLimitError::BelowMinimum {
                label: label.to_string(),
                width,
                height,
                min_width: self.min_width,
                min_height: self.min_height,
            });
        }
        if width > self.max_width || height > self.max_height {
            return Err(SizeLimitError::AboveMaximum {
                label: label.to_string(),
                width,
                height,
                max_width: self.max_width,
                max_height: self.max_height,
            });
        }
        Ok(())
    }
}

/// Why a size was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SizeLimitError {
    Zero {
        label: String,
    },
    BelowMinimum {
        label: String,
        width: u32,
        height: u32,
        min_width: u32,
        min_height: u32,
    },
    AboveMaximum {
        label: String,
        width: u32,
        height: u32,
        max_width: u32,
        max_height: u32,
    },
    /// The device limit check (`Capabilities`) refused a texture or copy.
    DeviceLimit {
        label: String,
        detail: String,
    },
    /// Sample count is not a power of two within `1..=MAX_SAMPLE_COUNT`.
    Samples {
        label: String,
        samples: u32,
    },
    /// Checked arithmetic overflowed while sizing a target or a copy.
    Overflow {
        label: String,
    },
    /// The cumulative target footprint exceeds the configured budget while
    /// every individual axis is still within the device limit.
    Budget {
        bytes: u64,
        limit: u64,
    },
}

impl std::fmt::Display for SizeLimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SizeLimitError::Zero { label } => {
                write!(f, "{label}: size must be greater than zero")
            }
            SizeLimitError::BelowMinimum {
                label,
                width,
                height,
                min_width,
                min_height,
            } => write!(
                f,
                "{label}: {width}x{height} is below the minimum {min_width}x{min_height}"
            ),
            SizeLimitError::AboveMaximum {
                label,
                width,
                height,
                max_width,
                max_height,
            } => write!(
                f,
                "{label}: {width}x{height} is above the maximum {max_width}x{max_height}"
            ),
            SizeLimitError::DeviceLimit { label, detail } => {
                write!(f, "{label}: {detail}")
            }
            SizeLimitError::Samples { label, samples } => write!(
                f,
                "{label}: sample count {samples} is not a power of two in 1..={MAX_SAMPLE_COUNT}"
            ),
            SizeLimitError::Overflow { label } => {
                write!(f, "{label}: size arithmetic overflows")
            }
            SizeLimitError::Budget { bytes, limit } => write!(
                f,
                "target budget exhausted: {bytes} bytes exceed {limit} bytes \
                 while every axis is within the device limit"
            ),
        }
    }
}

impl SizeLimitError {
    /// Wraps the error as a named RHI `Unsupported` error for the renderer.
    pub fn into_rhi(self, context: &str) -> RhiError {
        RhiError::Unsupported(format!("{context}: {self}"))
    }
}

/// Outcome of a native window resize: a zero axis means the window is
/// minimised / iconified — a pause, not an invalid size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowSize {
    Paused,
    Active { width: u32, height: u32 },
}

/// Classifies a window resize against the size bounds and the device texture
/// limit (`max_texture_dimension_2d`, `0` = not reported). `0 x n` / `n x 0`
/// is a pause; an over-limit or out-of-bounds size is refused.
pub fn classify_window_size(
    width: u32,
    height: u32,
    bounds: ResolutionBounds,
    max_texture_dimension_2d: u32,
) -> Result<WindowSize, SizeLimitError> {
    if width == 0 || height == 0 {
        return Ok(WindowSize::Paused);
    }
    bounds.validate("window", width, height)?;
    if max_texture_dimension_2d > 0
        && (width > max_texture_dimension_2d || height > max_texture_dimension_2d)
    {
        return Err(SizeLimitError::DeviceLimit {
            label: "window".to_string(),
            detail: format!(
                "{width}x{height} exceeds the device limit \
                 max_texture_dimension_2d = {max_texture_dimension_2d}"
            ),
        });
    }
    Ok(WindowSize::Active { width, height })
}

/// One texture a frame needs at the requested primary size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetSize {
    pub label: String,
    pub width: u32,
    pub height: u32,
    pub layers: u32,
    pub mip_levels: u32,
    pub samples: u32,
    pub format: Format,
}

/// What the frame will allocate for a primary size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetPlanOptions {
    pub width: u32,
    pub height: u32,
    /// Default demo views (`ScopeLens`, `RearView`) instead of primary only.
    pub demo_views: bool,
    /// Fixed-size scope and rear glass targets during gameplay.
    pub optic_views: bool,
    pub hdr: bool,
    /// Deferred-lite G-buffer (3 colour targets + depth per view).
    pub deferred: bool,
    /// `Some((resolution, cascades))` when shadow maps are allocated.
    pub shadow: Option<(u32, u32)>,
    /// Multisample count (`1` = off).
    pub msaa_samples: u32,
    /// Extra full-resolution history targets (`0` = none).
    pub history_targets: u32,
    /// Cumulative render-target byte budget (`None` = no cumulative cap;
    /// every individual target is still checked against the device limits).
    pub budget_bytes: Option<u64>,
}

impl Default for TargetPlanOptions {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            demo_views: true,
            optic_views: false,
            hdr: true,
            deferred: false,
            shadow: None,
            msaa_samples: 1,
            history_targets: 0,
            budget_bytes: None,
        }
    }
}

impl TargetPlanOptions {
    fn views(&self) -> Vec<RenderView> {
        let primary = (self.width.max(1), self.height.max(1));
        if self.optic_views {
            crate::view::optic_views(primary)
        } else if self.demo_views {
            default_views(primary)
        } else {
            vec![primary_view()]
        }
    }

    /// View target sizes after `resolution_scale` for the primary size.
    pub fn view_sizes(&self) -> Vec<(String, u32, u32)> {
        let primary = (self.width.max(1), self.height.max(1));
        self.views()
            .iter()
            .enumerate()
            .map(|(i, view)| {
                let (w, h) = if i == 0 {
                    primary
                } else {
                    view.render_size(primary)
                };
                (view.name.clone(), w.max(1), h.max(1))
            })
            .collect()
    }

    /// Every texture the frame allocates for this primary size (plan 94 D2:
    /// view targets with their scales, LDR output, G-buffer, history, MSAA
    /// and shadow maps).
    pub fn required_targets(&self) -> Vec<TargetSize> {
        let primary = (self.width.max(1), self.height.max(1));
        let samples = self.msaa_samples.max(1);
        let scene_format = if self.hdr {
            Format::Rgba16Float
        } else {
            OFFSCREEN_COLOR_FORMAT
        };
        let mut targets = Vec::new();
        let sizes = self.view_sizes();
        for (i, (name, w, h)) in sizes.iter().enumerate() {
            targets.push(TargetSize {
                label: format!("view-{name}-target"),
                width: *w,
                height: *h,
                layers: 1,
                mip_levels: 1,
                samples,
                format: scene_format,
            });
            if self.deferred {
                for (suffix, format) in [
                    ("g0", Format::Rgba8UnormSrgb),
                    ("g1", Format::Rgba16Float),
                    ("g2", Format::Rgba16Float),
                    ("depth", DEPTH_FORMAT),
                ] {
                    targets.push(TargetSize {
                        label: format!("gbuffer-v{i}-{suffix}"),
                        width: *w,
                        height: *h,
                        layers: 1,
                        mip_levels: 1,
                        samples: 1,
                        format,
                    });
                }
            }
        }
        if self.hdr {
            targets.push(TargetSize {
                label: "primary-ldr".to_string(),
                width: primary.0,
                height: primary.1,
                layers: 1,
                mip_levels: 1,
                samples: 1,
                format: OFFSCREEN_COLOR_FORMAT,
            });
        }
        for h in 0..self.history_targets {
            targets.push(TargetSize {
                label: format!("history-{h}"),
                width: primary.0,
                height: primary.1,
                layers: 1,
                mip_levels: 1,
                samples: 1,
                format: Format::Rgba16Float,
            });
        }
        if let Some((resolution, cascades)) = self.shadow {
            let res = resolution.max(1);
            for c in 0..cascades.max(1) {
                targets.push(TargetSize {
                    label: format!("shadow-c{c}"),
                    width: res,
                    height: res,
                    layers: 1,
                    mip_levels: 1,
                    samples: 1,
                    format: DEPTH_FORMAT,
                });
            }
        }
        targets
    }
}

/// Cost summary of a validated plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanSummary {
    pub targets: Vec<TargetSize>,
    /// Sum of `width * height * samples * bytes_per_pixel` (checked).
    pub total_bytes: u64,
    /// Largest 256-byte-aligned readback / copy staging buffer (checked).
    pub max_staging_bytes: u64,
}

/// Validates every frame texture of the plan against the real device limits:
/// size per axis, layers, mip chain, sample count, checked products and the
/// aligned copy staging size against `max_buffer_size`.
pub fn validate_plan(
    caps: &Capabilities,
    opts: &TargetPlanOptions,
) -> Result<PlanSummary, SizeLimitError> {
    if opts.width == 0 || opts.height == 0 {
        return Err(SizeLimitError::Zero {
            label: "primary".to_string(),
        });
    }
    let targets = opts.required_targets();
    let mut total_bytes: u64 = 0;
    let mut max_staging_bytes: u64 = 0;
    for t in &targets {
        if t.samples == 0
            || t.samples > MAX_SAMPLE_COUNT
            || !t.samples.is_power_of_two()
        {
            return Err(SizeLimitError::Samples {
                label: t.label.clone(),
                samples: t.samples,
            });
        }
        caps.check_texture_size(&t.label, t.width, t.height, t.layers, t.mip_levels)
            .map_err(|e| SizeLimitError::DeviceLimit {
                label: t.label.clone(),
                detail: e.to_string(),
            })?;
        let staging = caps
            .check_copy_staging(&t.label, t.width, t.height, t.format)
            .map_err(|e| SizeLimitError::DeviceLimit {
                label: t.label.clone(),
                detail: e.to_string(),
            })?;
        max_staging_bytes = max_staging_bytes.max(staging);
        let bpp = t.format.bytes_per_pixel() as u64;
        let bytes = (t.width as u64)
            .checked_mul(t.height as u64)
            .and_then(|v| v.checked_mul(t.samples as u64))
            .and_then(|v| v.checked_mul(bpp))
            .ok_or_else(|| SizeLimitError::Overflow {
                label: t.label.clone(),
            })?;
        total_bytes = total_bytes
            .checked_add(bytes)
            .ok_or_else(|| SizeLimitError::Overflow {
                label: "total".to_string(),
            })?;
    }
    if let Some(limit) = opts.budget_bytes {
        if total_bytes > limit {
            return Err(SizeLimitError::Budget {
                bytes: total_bytes,
                limit,
            });
        }
    }
    Ok(PlanSummary {
        targets,
        total_bytes,
        max_staging_bytes,
    })
}

/// Largest primary size `<= (opts.width, opts.height)` (never below the
/// bounds minimum) whose plan satisfies the device limits, as a downscale
/// suggestion. `None` when even the minimum does not fit (e.g. a fixed
/// shadow-map resolution over the limit).
pub fn largest_fitting_size(
    caps: &Capabilities,
    opts: &TargetPlanOptions,
    bounds: ResolutionBounds,
) -> Option<(u32, u32)> {
    let min_w = bounds.min_width.max(1);
    let min_h = bounds.min_height.max(1);
    let mut width = opts.width.clamp(min_w, bounds.max_width.max(min_w));
    let mut height = opts.height.clamp(min_h, bounds.max_height.max(min_h));
    loop {
        let mut candidate = opts.clone();
        candidate.width = width;
        candidate.height = height;
        if validate_plan(caps, &candidate).is_ok() {
            return Some((width, height));
        }
        if width == min_w && height == min_h {
            return None;
        }
        let step = |v: u32, min: u32| -> u32 {
            if v <= min {
                min
            } else {
                ((v as u64 * 9) / 10).max(min as u64) as u32
            }
        };
        let nw = step(width, min_w).min(width);
        let nh = step(height, min_h).min(height);
        width = if width > min_w { nw } else { min_w };
        height = if height > min_h { nh } else { min_h };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(max_dim: u32, max_buffer: u64) -> Capabilities {
        Capabilities {
            max_texture_dimension_2d: max_dim,
            max_texture_array_layers: 4,
            max_buffer_size: max_buffer,
            ..Default::default()
        }
    }

    fn opts(width: u32, height: u32) -> TargetPlanOptions {
        TargetPlanOptions {
            width,
            height,
            demo_views: false,
            optic_views: false,
            hdr: true,
            deferred: false,
            shadow: None,
            msaa_samples: 1,
            history_targets: 0,
            budget_bytes: None,
        }
    }

    #[test]
    fn optic_views_stay_square_after_resize() {
        let mut plan = opts(1280, 720);
        plan.optic_views = true;
        for (w, h) in [(1280, 720), (640, 480)] {
            plan.width = w;
            plan.height = h;
            let sizes = plan.view_sizes();
            assert_eq!(sizes.len(), 3);
            assert_eq!(sizes[0], ("Primary".into(), w, h));
            assert_eq!(sizes[1], ("ScopeLens".into(), 512, 512));
            assert_eq!(sizes[2], ("RearView".into(), 256, 256));
        }
    }

    #[test]
    fn axis_bounds_refuse_values_below_min_and_above_max() {
        let b = ResolutionBounds::WINDOW;
        assert!(b.validate("w", 320, 240).is_ok());
        assert!(b.validate("w", 7680, 4320).is_ok());
        assert!(matches!(
            b.validate("w", 319, 240),
            Err(SizeLimitError::BelowMinimum { .. })
        ));
        assert!(matches!(
            b.validate("w", 320, 239),
            Err(SizeLimitError::BelowMinimum { .. })
        ));
        assert!(matches!(
            b.validate("w", 7681, 240),
            Err(SizeLimitError::AboveMaximum { .. })
        ));
        assert!(matches!(
            b.validate("w", 320, 4321),
            Err(SizeLimitError::AboveMaximum { .. })
        ));
        // 8193x64 is out of both bounds of the parser domain.
        assert!(matches!(
            b.validate("w", 8193, 64),
            Err(SizeLimitError::BelowMinimum { .. })
        ));
        assert!(matches!(
            b.validate("w", 8193, 240),
            Err(SizeLimitError::AboveMaximum { .. })
        ));
        assert!(matches!(
            b.validate("w", 0, 64),
            Err(SizeLimitError::Zero { .. })
        ));
        // The test-scene minimum is agreed separately (64x64).
        let t = ResolutionBounds::for_test_scene(true);
        assert!(t.validate("w", 64, 64).is_ok());
        assert!(t.validate("w", 63, 64).is_err());
        assert_eq!(t.max_width, ResolutionBounds::WINDOW.max_width);
    }

    #[test]
    fn real_device_limit_is_checked_at_plus_or_minus_one() {
        let c = caps(8192, 256 * 1024 * 1024);
        assert!(validate_plan(&c, &opts(8192, 64)).is_ok());
        let err = validate_plan(&c, &opts(8193, 64)).unwrap_err();
        assert!(matches!(err, SizeLimitError::DeviceLimit { .. }), "{err}");
        assert!(err.to_string().contains("max_texture_dimension_2d = 8192"));
        assert!(validate_plan(&c, &opts(64, 8193)).is_err());
    }

    #[test]
    fn resized_window_zero_means_pause_and_limits_are_enforced() {
        let b = ResolutionBounds::WINDOW;
        assert_eq!(
            classify_window_size(0, 0, b, 8192).unwrap(),
            WindowSize::Paused
        );
        assert_eq!(
            classify_window_size(0, 720, b, 8192).unwrap(),
            WindowSize::Paused
        );
        assert_eq!(
            classify_window_size(1600, 900, b, 8192).unwrap(),
            WindowSize::Active {
                width: 1600,
                height: 900
            }
        );
        assert!(classify_window_size(8193, 720, b, 8192).is_err());
        // Without a reported device limit only the bounds apply.
        assert!(classify_window_size(7680, 720, b, 0).is_ok());
        assert!(classify_window_size(7680, 720, b, 4096).is_err());
        assert!(classify_window_size(319, 720, b, 8192).is_err());
    }

    #[test]
    fn view_sizes_after_scaling_are_part_of_the_plan() {
        let mut o = opts(8000, 4000);
        o.demo_views = true;
        let sizes = o.view_sizes();
        assert_eq!(sizes[0], ("Primary".to_string(), 8000, 4000));
        // Offscreen views keep their own logical size; a scaled view grows.
        let mut view = default_views((8000, 4000))[1].clone();
        view.resolution_scale = 2.0;
        assert_eq!(
            (view.render_size((8000, 4000))),
            (640, 640),
            "scale 2.0 doubles the 320x320 scope target"
        );
        let labels: Vec<String> = o.required_targets().into_iter().map(|t| t.label).collect();
        assert!(labels.iter().any(|l| l == "view-Primary-target"));
        assert!(labels.iter().any(|l| l == "view-ScopeLens-target"));
        assert!(labels.iter().any(|l| l == "primary-ldr"));
    }

    #[test]
    fn budget_is_exhausted_with_axes_still_within_the_limit() {
        // 8192 x 4320 is a valid axis pair (<= 8192), but its Rgba16Float copy
        // staging buffer is 65536 * 4320 = 283 115 520 > 256 MiB.
        let c = caps(8192, 256 * 1024 * 1024);
        let err = validate_plan(&c, &opts(8192, 4320)).unwrap_err();
        assert!(matches!(err, SizeLimitError::DeviceLimit { .. }), "{err}");
        assert!(err.to_string().contains("max_buffer_size"), "{err}");
        // Same primary without an HDR scene target (Rgba8) fits the budget.
        let mut ldr = opts(8192, 4320);
        ldr.hdr = false;
        assert!(validate_plan(&c, &ldr).is_ok());
        assert!(validate_plan(&c, &opts(8192, 4000)).is_ok());
    }

    #[test]
    fn expensive_gbuffer_history_and_msaa_set_is_checked_with_valid_axes() {
        // 4096x2160 stays inside every axis limit and the copy budget, but the
        // full deferred set with MSAA and two history targets exceeds the
        // 128 MiB target budget of the device.
        let c = caps(8192, 256 * 1024 * 1024);
        let mut cheap = opts(4096, 2160);
        cheap.budget_bytes = Some(128 * 1024 * 1024);
        let cheap_plan = validate_plan(&c, &cheap).unwrap();
        assert!(cheap_plan.total_bytes < 128 * 1024 * 1024);
        cheap.deferred = true;
        cheap.msaa_samples = 4;
        cheap.history_targets = 2;
        let err = validate_plan(&c, &cheap).unwrap_err();
        assert!(matches!(err, SizeLimitError::Budget { .. }), "{err}");
        assert!(err.to_string().contains("target budget exhausted"), "{err}");
        // Sample counts are validated (3 is not a power of two, 8 too high).
        let mut bad_samples = opts(1920, 1080);
        bad_samples.msaa_samples = 3;
        assert!(matches!(
            validate_plan(&c, &bad_samples),
            Err(SizeLimitError::Samples { .. })
        ));
        bad_samples.msaa_samples = 8;
        assert!(matches!(
            validate_plan(&c, &bad_samples),
            Err(SizeLimitError::Samples { .. })
        ));
        // A fixed shadow map over the limit cannot be fixed by shrinking the
        // window: the plan fails and the fit search finds no size.
        let mut shadow = opts(1920, 1080);
        shadow.shadow = Some((8193, 2));
        assert!(validate_plan(&c, &shadow).is_err());
        assert_eq!(
            largest_fitting_size(&c, &shadow, ResolutionBounds::WINDOW),
            None
        );
    }

    #[test]
    fn fitting_size_suggests_the_largest_downscale_that_fits() {
        // 200 MiB copy budget: 7680x4320 (over the bounds-clamped request)
        // exceeds it; a smaller size fits and is suggested.
        let c = caps(8192, 200 * 1024 * 1024);
        let o = opts(8192, 4320);
        let (w, h) = largest_fitting_size(&c, &o, ResolutionBounds::WINDOW)
            .expect("a smaller 4K-class size fits the budget");
        assert!(w < 7680 && h < 4320, "{w}x{h}");
        assert!(w >= ResolutionBounds::WINDOW.min_width);
        assert!(h >= ResolutionBounds::WINDOW.min_height);
        let mut reduced = o.clone();
        reduced.width = w;
        reduced.height = h;
        assert!(validate_plan(&c, &reduced).is_ok());
        // Within limits the requested size is returned unchanged.
        assert_eq!(
            largest_fitting_size(&c, &opts(1920, 1080), ResolutionBounds::WINDOW),
            Some((1920, 1080))
        );
    }
}
