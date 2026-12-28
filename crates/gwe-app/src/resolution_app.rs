//! Final render-size policy of the application (plan 94 D2).
//!
//! Every source of the window / render size (CLI flags, cvars, archive, DPI
//! scaling, resize events and the computed sizes of the extra views) ends in
//! the same validation of the effective values, and the real device limits
//! are checked after the device exists. In interactive mode an over-limit
//! size suggests the largest fitting downscale with an explicit message; in
//! strict measurement mode it is an error without a silent substitution.

use gwe_render::{ResolutionBounds, TargetPlanOptions, WindowSize};


/// Bounds of the effective window / render size for this run mode
/// (`--test-scene` agrees a separate 64x64 minimum).
pub fn bounds(test_scene: bool) -> ResolutionBounds {
    ResolutionBounds::for_test_scene(test_scene)
}

/// Validates one final `width x height` pair. Returns a user-facing error
/// message naming the bounds.
pub fn validate_final_resolution(
    label: &str,
    width: u32,
    height: u32,
    test_scene: bool,
) -> Result<(), String> {
    bounds(test_scene)
        .validate(label, width, height)
        .map_err(|e| format!("{label} resolution rejected: {e}"))
}

/// Classifies a native resize event: `0 x n` / `n x 0` (minimised) is a pause,
/// otherwise the size must fit the bounds and the device texture limit.
pub fn classify_resize(
    width: u32,
    height: u32,
    test_scene: bool,
    max_texture_dimension_2d: u32,
) -> Result<WindowSize, String> {
    gwe_render::classify_window_size(width, height, bounds(test_scene), max_texture_dimension_2d)
        .map_err(|e| format!("{e}"))
}

/// Target plan of the application's current frame options.
pub fn plan_options(
    width: u32,
    height: u32,
    demo_views: bool,
    hdr: bool,
    deferred: bool,
    shadow: Option<(u32, u32)>,
) -> TargetPlanOptions {
    TargetPlanOptions {
        width,
        height,
        demo_views,
        optic_views: false,
        hdr,
        deferred,
        shadow,
        msaa_samples: 1,
        history_targets: 0,
        budget_bytes: None,
    }
}

/// Outcome of the post-device limit check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceFit {
    /// The requested size fits the device limits.
    Accepted { width: u32, height: u32 },
    /// Interactive mode: the size was reduced to the largest fitting one;
    /// `message` is the explicit notice for the user/log.
    Reduced {
        width: u32,
        height: u32,
        message: String,
    },
}

impl DeviceFit {
    pub fn width(&self) -> u32 {
        match self {
            DeviceFit::Accepted { width, .. } | DeviceFit::Reduced { width, .. } => *width,
        }
    }

    pub fn height(&self) -> u32 {
        match self {
            DeviceFit::Accepted { height, .. } | DeviceFit::Reduced { height, .. } => *height,
        }
    }

    pub fn message(&self) -> Option<&str> {
        match self {
            DeviceFit::Accepted { .. } => None,
            DeviceFit::Reduced { message, .. } => Some(message.as_str()),
        }
    }
}

/// Checks the requested size and every frame target against the real device
/// limits (`capabilities`). In strict measurement mode a mismatch is an error
/// without any resolution substitution; in interactive mode the largest
/// fitting size is suggested/used with an explicit message.
pub fn fit_device_targets(
    caps: &gwe_rhi::Capabilities,
    opts: &TargetPlanOptions,
    bounds: ResolutionBounds,
    strict: bool,
) -> Result<DeviceFit, String> {
    match gwe_render::validate_plan(caps, opts) {
        Ok(_) => Ok(DeviceFit::Accepted {
            width: opts.width,
            height: opts.height,
        }),
        Err(e) => {
            if strict {
                return Err(format!(
                    "strict measurement: {}x{} does not fit the device limits: {e}; \
                     the requested resolution is not substituted",
                    opts.width, opts.height
                ));
            }
            match gwe_render::largest_fitting_size(caps, opts, bounds) {
                Some((w, h)) => Ok(DeviceFit::Reduced {
                    width: w,
                    height: h,
                    message: format!(
                        "warning: {}x{} does not fit the device limits ({e}); \
                         reduced render resolution to {w}x{h} (pass --width/--height to \
                         choose another size)",
                        opts.width, opts.height
                    ),
                }),
                None => Err(format!(
                    "{}x{} does not fit the device limits: {e}; even the minimum \
                     {}x{} is refused",
                    opts.width, opts.height, bounds.min_width, bounds.min_height
                )),
            }
        }
    }
}



#[cfg(test)]
mod tests {
    use super::*;
    use gwe_render::{ResolutionBounds, TargetPlanOptions};

    fn caps(max_dim: u32, max_buffer: u64) -> gwe_rhi::Capabilities {
        gwe_rhi::Capabilities {
            max_texture_dimension_2d: max_dim,
            max_texture_array_layers: 4,
            max_buffer_size: max_buffer,
            ..Default::default()
        }
    }

    fn cli(args: &[&str]) -> crate::Config {
        crate::parse_args_from(args.iter().map(|s| s.to_string()), None)
            .unwrap_or_else(|e| panic!("parse {args:?}: {e}"))
    }

    fn cvar_cfg(root: &str, args: &[&str]) -> crate::Config {
        let cvars = crate::cvars_app::new_registry();
        {
            let mut reg = crate::cvars_app::lock(&cvars);
            let _ = crate::cvars_app::load_archive(&mut reg, root);
            let normalized = crate::normalize_args(args.iter().map(|s| s.to_string()).collect());
            let list = crate::cvars_app::cli_cvars_from_args(&normalized)
                .unwrap_or_else(|e| panic!("cli cvars {args:?}: {e}"));
            crate::cvars_app::apply_cli(&mut reg, &list, &[])
                .unwrap_or_else(|e| panic!("apply cli {args:?}: {e}"));
        }
        let mut cfg = cli(args);
        crate::cvars_app::sync_cfg_from_cvars(&mut cfg, &crate::cvars_app::lock(&cvars));
        cfg
    }

    #[test]
    fn axis_bounds_reject_8193x64_and_accept_the_edges() {
        assert!(validate_final_resolution("cli", 320, 240, false).is_ok());
        assert!(validate_final_resolution("cli", 7680, 4320, false).is_ok());
        assert!(validate_final_resolution("cli", 319, 240, false).is_err());
        assert!(validate_final_resolution("cli", 7681, 240, false).is_err());
        assert!(validate_final_resolution("cli", 8193, 64, false).is_err());
        assert!(validate_final_resolution("cli", 64, 8193, false).is_err());
        // Agreed separate minimum of the diagnostic test scene.
        assert!(validate_final_resolution("cli", 64, 64, true).is_ok());
        assert!(validate_final_resolution("cli", 64, 64, false).is_err());
        assert!(validate_final_resolution("cli", 0, 720, false).is_err());
    }

    #[test]
    fn cli_orders_and_single_field_substitution_end_in_one_check() {
        // Invalid explicit axis is rejected in any flag order.
        for args in [
            vec!["--width", "8193", "--resolution", "800x600"],
            vec!["--resolution", "800x600", "--width", "8193"],
            vec!["--width", "8193", "--height", "600"],
            vec!["--height", "8193", "--width", "600"],
            vec!["--resolution", "8193x600"],
        ] {
            let parsed = crate::parse_args_from(args.iter().map(|s| s.to_string()), None);
            assert!(parsed.is_err(), "{args:?} must be rejected before the world");
        }
        // Valid explicit axes win in any order and pass the final check.
        for args in [
            vec!["--width", "1024", "--height", "576", "--resolution", "800x600"],
            vec!["--resolution", "800x600", "--width", "1024", "--height", "576"],
        ] {
            let c = cvar_cfg("", &args);
            assert_eq!((c.width, c.height), (1024, 576), "{args:?}");
            validate_final_resolution("configured", c.width, c.height, c.test_scene)
                .unwrap_or_else(|e| panic!("{args:?}: {e}"));
        }
        // Substituting one field of an otherwise valid pair (`--width 64`
        // with `--resolution 800x600` gives 64x600) is rejected by the same
        // final CLI check in either flag order.
        for args in [
            vec!["--width", "64", "--resolution", "800x600"],
            vec!["--resolution", "800x600", "--width", "64"],
            vec!["--width", "1024", "--resolution", "800x600", "--height", "64"],
        ] {
            let parsed = crate::parse_args_from(args.iter().map(|s| s.to_string()), None);
            assert!(parsed.is_err(), "{args:?} leaves an invalid axis");
        }
        // A valid CLI pair mixed with an archived resolution keeps every axis
        // inside the bounds.
        let root = std::env::temp_dir().join(format!("gwe-d2-res-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("appdata")).unwrap();
        let root_str = root.to_string_lossy().to_string();
        std::fs::write(
            crate::cvars_app::settings_path(&root_str),
            "[cvars]\nr_resolution = 1920x1080\n",
        )
        .unwrap();
        let c = cvar_cfg(&root_str, &["--root", root_str.as_str(), "--width", "7680"]);
        assert_eq!((c.width, c.height), (7680, 1080));
        assert!(validate_final_resolution("configured", c.width, c.height, c.test_scene).is_ok());
        assert!(validate_final_resolution("configured", 8193, 1080, false).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_scene_minimum_is_separate_from_the_window_minimum() {
        let root = std::env::temp_dir().join(format!("gwe-d2-min-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("appdata")).unwrap();
        let root_str = root.to_string_lossy().to_string();
        std::fs::write(
            crate::cvars_app::settings_path(&root_str),
            "[cvars]\nr_resolution = 1280x720\n",
        )
        .unwrap();
        // 64x64 is below the window minimum: the CLI check rejects it, and
        // it is accepted only with --test-scene (agreed separate minimum).
        assert!(crate::parse_args_from(
            ["--width", "64", "--height", "64"]
                .iter()
                .map(|s| s.to_string()),
            None,
        )
        .is_err());
        let c = cvar_cfg(
            &root_str,
            &[
                "--root",
                root_str.as_str(),
                "--test-scene",
                "--width",
                "64",
                "--height",
                "64",
            ],
        );
        assert!(c.test_scene);
        assert!(validate_final_resolution("cli", c.width, c.height, c.test_scene).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resize_after_start_pauses_on_zero_and_rejects_over_limit() {
        assert_eq!(classify_resize(0, 0, false, 8192).unwrap(), WindowSize::Paused);
        assert_eq!(classify_resize(1280, 0, false, 8192).unwrap(), WindowSize::Paused);
        assert_eq!(
            classify_resize(1600, 900, false, 8192).unwrap(),
            WindowSize::Active {
                width: 1600,
                height: 900
            }
        );
        // A resize past the real device limit or the bounds is refused.
        assert!(classify_resize(8193, 900, false, 8192).is_err());
        assert!(classify_resize(900, 8193, false, 8192).is_err());
        assert!(classify_resize(7681, 900, false, 8192).is_err());
        assert!(classify_resize(319, 900, false, 8192).is_err());
        // Unknown device limit (`0`): only the bounds apply.
        assert!(classify_resize(7680, 900, false, 0).is_ok());
        assert!(classify_resize(7680, 900, false, 4096).is_err());
    }

    #[test]
    fn device_limits_accept_fit_suggest_downscale_or_fail_strictly() {
        let strict_opts = plan_options(7680, 4320, false, true, false, None);
        let b = bounds(false);
        // A device limited to 4096 per axis.
        let limited = caps(4096, 256 * 1024 * 1024);
        let err = fit_device_targets(&limited, &strict_opts, b, true).unwrap_err();
        assert!(err.contains("strict measurement"), "{err}");
        assert!(err.contains("not substituted"), "{err}");
        let fit = fit_device_targets(&limited, &strict_opts, b, false).unwrap();
        match &fit {
            DeviceFit::Reduced { width, height, message } => {
                assert!(*width <= 4096 && *height <= 4096, "{width}x{height}");
                assert!(*width >= b.min_width && *height >= b.min_height);
                assert!(message.contains("reduced render resolution"), "{message}");
            }
            other => panic!("expected a reduced suggestion, got {other:?}"),
        }
        let mut reduced = strict_opts.clone();
        reduced.width = fit.width();
        reduced.height = fit.height();
        assert!(gwe_render::validate_plan(&limited, &reduced).is_ok());
        // Within the limits the requested size is accepted unchanged.
        let big = caps(8192, 256 * 1024 * 1024);
        let ok = plan_options(1920, 1080, true, true, false, None);
        let fit = fit_device_targets(&big, &ok, b, true).unwrap();
        assert_eq!(
            fit,
            DeviceFit::Accepted {
                width: 1920,
                height: 1080
            }
        );
        // Budget exhaustion inside the axis limit (8192x4320 Rgba16Float copy
        // staging 283 MB > 256 MiB): strict error, interactive downscale.
        let edge = plan_options(8192, 4320, false, true, false, None);
        assert!(fit_device_targets(&big, &edge, b, true).is_err());
        let fit = fit_device_targets(&big, &edge, b, false).unwrap();
        assert!(matches!(fit, DeviceFit::Reduced { .. }), "{fit:?}");
        // A fixed shadow map over the limit cannot be fixed by a downscale.
        let shadow = plan_options(1920, 1080, false, true, false, Some((8193, 2)));
        assert!(fit_device_targets(&big, &shadow, b, false).is_err());
    }

    #[test]
    fn target_plan_options_match_the_bounds_type() {
        let o: TargetPlanOptions = plan_options(800, 600, true, true, true, Some((2048, 2)));
        assert_eq!((o.width, o.height), (800, 600));
        assert!(o.demo_views && o.deferred);
        assert_eq!(o.shadow, Some((2048, 2)));
        assert_eq!(ResolutionBounds::WINDOW.min_width, 320);
    }
}
