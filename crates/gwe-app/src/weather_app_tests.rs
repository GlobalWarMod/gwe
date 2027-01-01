//! Unit tests of the weather integration: allocation-free sampling parity
//! with `Weather::lerp` / `WeatherDay::at`, visual setting derivation,
//! dynamic-weather determinism and state roundtrip, cvar defaults and CLI
//! value parsing.

use crate::cvars_app;
use crate::weather_app::math::{
    blend_weather_into, class_from_weather_name, copy_weather_into, day_at_into,
    decode_dynamic_state, encode_dynamic_state, load_weather_day, visual_settings_from,
};
use crate::weather_app::{
    WeatherDynamicOpts, WeatherRuntimeCvars, WeatherVisualOpts, DYNAMIC_STATE_CVAR,
};
use gwe_render::weather_dynamic::{DynamicWeather, WeatherDynamicConfig};
use gwe_render::{Weather, WeatherDay, WeatherVisualSettings};

const SAMPLE_A: &str = "\
[default_weather_clear_01]
sky_color = 1.0, 0.9, 0.8
sky_texture = sky\\sky_19_cube
sky_rotation = 10
clouds_texture = sky\\sky_oblaka
clouds_color = 0.675, 0.675, 0.620, 0.5, 1.7
far_plane = 350
fog_color = 0.478, 0.506, 0.545
fog_density = 0.9
fog_distance = 350
sun_color = 0.50, 0.47, 0.415
sun_dir = -47.0, 10
hemi_color = 0.625, 0.65, 0.675, 1.0
ambient = 0.0725, 0.075, 0.0775
rain_density = 0.0
rain_color = 1.0, 1.0, 1.0
wind_velocity = 20.0
wind_direction = 0.0
water_intensity = 1.0
flares = flares_default
bolt_period = 3.0
bolt_duration = 0.25

[default_weather_clear_02]
sky_color = 0.9, 0.85, 0.8
sky_texture = sky\\sky_13_cube
sky_rotation = 90
clouds_texture = sky\\sky_oblaka
clouds_color = 0.5, 0.52, 0.58, 1.0, 1.2
far_plane = 300
fog_color = 0.2, 0.22, 0.25
fog_density = 1.5
fog_distance = 200
sun_color = 0.9, 0.8, 0.6
sun_dir = -30.0, 280
hemi_color = 0.5, 0.55, 0.6, 1.0
ambient = 0.1, 0.1, 0.12
rain_density = 0.85
rain_color = 0.62, 0.66, 0.76
wind_velocity = 12.0
wind_direction = 350.0
water_intensity = 1.4
flares = flares_moon
bolt_period = 5.0
bolt_duration = 0.4
";

fn weather_a() -> Weather {
    Weather::parse_at_hour("default_weather_clear", SAMPLE_A, 1).expect("sample hour 01")
}

fn weather_b() -> Weather {
    Weather::parse_at_hour("default_weather_clear", SAMPLE_A, 2).expect("sample hour 02")
}

#[test]
fn blend_weather_into_is_bit_identical_to_weather_lerp() {
    let a = weather_a();
    let b = weather_b();
    let mut out = crate::weather_app::math::empty_weather();
    for t in [
        0.0f32,
        0.25,
        0.5,
        0.75,
        1.0,
        -1.0,
        2.0,
        f32::NAN,
        f32::INFINITY,
    ] {
        let expected = Weather::lerp(&a, &b, t);
        blend_weather_into(&mut out, &a, &b, t);
        assert_eq!(out.name, expected.name, "name at t={t}");
        assert_eq!(out.section, expected.section, "section at t={t}");
        assert_eq!(out.sky_texture, expected.sky_texture, "sky_texture at t={t}");
        assert_eq!(
            out.clouds_texture, expected.clouds_texture,
            "clouds_texture at t={t}"
        );
        assert_eq!(out.flares, expected.flares, "flares at t={t}");
        let pairs: [(&str, f32, f32); 14] = [
            ("sky_rotation", out.sky_rotation, expected.sky_rotation),
            ("clouds_alpha", out.clouds_alpha, expected.clouds_alpha),
            ("clouds_multiplier", out.clouds_multiplier, expected.clouds_multiplier),
            ("clouds_rotation", out.clouds_rotation, expected.clouds_rotation),
            ("far_plane", out.far_plane, expected.far_plane),
            ("fog_density", out.fog_density, expected.fog_density),
            ("fog_distance", out.fog_distance, expected.fog_distance),
            ("rain_density", out.rain_density, expected.rain_density),
            ("wind_velocity", out.wind_velocity, expected.wind_velocity),
            ("wind_direction", out.wind_direction, expected.wind_direction),
            ("water_intensity", out.water_intensity, expected.water_intensity),
            ("bolt_period", out.bolt_period, expected.bolt_period),
            ("bolt_duration", out.bolt_duration, expected.bolt_duration),
            ("sun_dir[0]", out.sun_dir[0], expected.sun_dir[0]),
        ];
        for (label, got, want) in pairs {
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "{label} differs at t={t}: {got} vs {want}"
            );
        }
        for k in 0..3 {
            assert_eq!(out.sky_color[k].to_bits(), expected.sky_color[k].to_bits());
            assert_eq!(out.clouds_color[k].to_bits(), expected.clouds_color[k].to_bits());
            assert_eq!(out.fog_color[k].to_bits(), expected.fog_color[k].to_bits());
            assert_eq!(out.sun_color[k].to_bits(), expected.sun_color[k].to_bits());
            assert_eq!(out.ambient[k].to_bits(), expected.ambient[k].to_bits());
            assert_eq!(out.rain_color[k].to_bits(), expected.rain_color[k].to_bits());
        }
        for k in 0..4 {
            assert_eq!(out.hemi_color[k].to_bits(), expected.hemi_color[k].to_bits());
        }
        assert_eq!(out.sun_dir[1].to_bits(), expected.sun_dir[1].to_bits());
    }
    // Copy helper preserves the string buffers and every value.
    let mut copy = crate::weather_app::math::empty_weather();
    copy_weather_into(&mut copy, &a);
    assert_eq!(copy.name, a.name);
    assert_eq!(copy.fog_density.to_bits(), a.fog_density.to_bits());
    assert_eq!(copy.sky_texture, a.sky_texture);
}

#[test]
fn day_at_into_matches_weather_day_at() {
    let day = WeatherDay::parse("default_weather_clear", SAMPLE_A).expect("day");
    let mut out = crate::weather_app::math::empty_weather();
    for hour in [1.0f32, 1.25, 1.5, 1.75, 2.0, 2.6, 23.9, 0.5, -1.0, 25.0] {
        let want = day.at(hour);
        let built = day_at_into(&mut out, &day, hour);
        match (want, built) {
            (Some(expected), true) => {
                assert_eq!(out.name, expected.name, "hour {hour}");
                assert_eq!(out.section, expected.section, "hour {hour}");
                assert_eq!(out.sky_texture, expected.sky_texture, "hour {hour}");
                assert_eq!(
                    out.fog_color[0].to_bits(),
                    expected.fog_color[0].to_bits(),
                    "hour {hour}"
                );
                assert_eq!(
                    out.rain_density.to_bits(),
                    expected.rain_density.to_bits(),
                    "hour {hour}"
                );
                assert_eq!(
                    out.wind_direction.to_bits(),
                    expected.wind_direction.to_bits(),
                    "hour {hour}"
                );
                assert_eq!(out.bolt_period.to_bits(), expected.bolt_period.to_bits());
            }
            (None, false) => {}
            other => panic!("mismatch at hour {hour}: {other:?}"),
        }
    }
    // Both adjacent hours missing -> no sample (matches `WeatherDay::at`).
    let sparse = WeatherDay {
        name: "sparse".to_owned(),
        hours: std::array::from_fn(|_| None),
    };
    assert!(!day_at_into(&mut out, &sparse, 5.0));
    assert!(sparse.at(5.0).is_none());
}

#[test]
fn class_from_weather_name_maps_gw_weather_files() {
    assert_eq!(class_from_weather_name("weather_default_clear"), "clear");
    assert_eq!(class_from_weather_name("weather_default_pasmurno"), "pasmurno");
    assert_eq!(class_from_weather_name("weather_default_rain"), "rain");
    assert_eq!(class_from_weather_name("weather_default_groza"), "groza");
    assert_eq!(class_from_weather_name("weather_rain"), "rain");
    assert_eq!(class_from_weather_name("weather_default"), "clear");
    assert_eq!(class_from_weather_name(""), "clear");
}

#[test]
fn visual_settings_disabled_is_neutral_and_derived_values_follow_weather() {
    // Master off: always the neutral renderer default (bit-identical frame).
    let rain = weather_b();
    assert_eq!(
        visual_settings_from(&WeatherVisualOpts { enabled: false, ..Default::default() }, Some(&rain)),
        WeatherVisualSettings::default()
    );
    assert!(!WeatherVisualSettings::default().active());

    // Master on, fog on, wet auto (-1), two rain layers, gust.
    let opts = WeatherVisualOpts {
        enabled: true,
        fog: true,
        wet: -1.0,
        rain_layers: 2,
        gust: 0.5,
        gust_period: 6.0,
        ..WeatherVisualOpts::default()
    };
    let v = visual_settings_from(&opts, Some(&rain));
    assert!(v.active() && v.affects_env());
    assert!(v.fog.enabled);
    // Auto fog density = weather fog_density / fog_distance = 1.5 / 200.
    assert!((v.fog.density - 0.0075).abs() < 1.0e-6, "{}", v.fog.density);
    assert_eq!(v.fog.falloff.to_bits(), 0.12f32.to_bits());
    assert_eq!(v.fog.base_height, 0.0);
    assert_eq!(v.fog.top_height, 300.0);
    assert_eq!(v.fog.far_plane, 300.0);
    assert!((v.fog.color[0] - (0.2 * 1.15 + 0.04)).abs() < 1.0e-5);
    assert!((v.wetness - 0.85).abs() < 1.0e-6, "auto wet from rain_density");
    assert_eq!(v.rain_layers, 2);
    assert_eq!(v.wind_gust_factor.to_bits(), 0.5f32.to_bits());
    assert_eq!(v.wind_gust_period.to_bits(), 6.0f32.to_bits());

    // Explicit overrides win; dry weather (rain_density 0) gives wet 0.
    let dry = weather_a();
    let auto = visual_settings_from(
        &WeatherVisualOpts {
            enabled: true,
            fog: true,
            ..WeatherVisualOpts::default()
        },
        Some(&dry),
    );
    assert_eq!(auto.wetness, 0.0, "clear weather rain_density 0 -> dry");
    let explicit = visual_settings_from(
        &WeatherVisualOpts {
            enabled: true,
            fog: true,
            fog_density: 0.02,
            fog_falloff: 0.3,
            fog_base: 2.0,
            fog_top: 120.0,
            wet: 0.5,
            ..WeatherVisualOpts::default()
        },
        Some(&dry),
    );
    assert_eq!(explicit.fog.density.to_bits(), 0.02f32.to_bits());
    assert_eq!(explicit.fog.falloff.to_bits(), 0.3f32.to_bits());
    assert_eq!(explicit.fog.base_height, 2.0);
    assert_eq!(explicit.fog.top_height, 120.0);
    assert_eq!(explicit.wetness.to_bits(), 0.5f32.to_bits());

    // No weather file: auto fog density falls back to the HeightFog default.
    let bare = visual_settings_from(
        &WeatherVisualOpts {
            enabled: true,
            fog: true,
            ..WeatherVisualOpts::default()
        },
        None,
    );
    assert!(bare.fog.enabled);
    assert_eq!(bare.fog.density.to_bits(), 0.004f32.to_bits());
    assert_eq!(bare.wetness, 0.0);
}

#[test]
fn runtime_cvars_defaults_follow_rain_and_settings_apply() {
    let registry = cvars_app::new_registry();
    let opts = cvars_app::weather_from_cvars(&cvars_app::lock(&registry));
    assert_eq!(opts.visual, WeatherVisualOpts::default());
    assert_eq!(opts.dynamic, WeatherDynamicOpts::default());
    assert!(opts.visual.enabled && !opts.dynamic.enabled);
    assert_eq!(opts.dynamic.seed, 1);
    assert_eq!(opts.dynamic.hold_secs, 240.0);
    assert_eq!(opts.dynamic.blend_secs, 10.0);
    assert_eq!(opts.weather_name, "");
    assert_eq!(opts.weather_hour, 12);
    assert!(opts.state.is_empty());
    assert_eq!(
        visual_settings_from(&opts.visual, Some(&weather_b())).wetness,
        weather_b().rain_density
    );
    // New weather cvars are registered in the app registry.
    assert!(cvars_app::lock(&registry).len() >= 86 + 15);

    {
        let mut reg = cvars_app::lock(&registry);
        reg.set("r_weather_visual", "1").unwrap();
        reg.set("r_weather_fog", "1").unwrap();
        reg.set("r_weather_fog_density", "0.03").unwrap();
        reg.set("r_weather_fog_falloff", "0.25").unwrap();
        reg.set("r_weather_fog_base", "5").unwrap();
        reg.set("r_weather_fog_top", "120").unwrap();
        reg.set("r_weather_wet", "0.4").unwrap();
        reg.set("r_weather_rain_layers", "2").unwrap();
        reg.set("r_weather_gust", "0.6").unwrap();
        reg.set("r_weather_gust_period", "5.5").unwrap();
        reg.set("r_weather_dynamic", "1").unwrap();
        reg.set("r_weather_dynamic_seed", "42").unwrap();
        reg.set("r_weather_dynamic_hold", "30").unwrap();
        assert_eq!(reg.get_bool("r_cloud_weather_blend"), Some(true));
        reg.set("r_cloud_weather_blend", "0").unwrap();
        reg.set("r_weather_dynamic_blend", "4").unwrap();
        reg.set("r_weather", "weather_default_rain").unwrap();
        reg.set("r_weather_hour", "21").unwrap();
        reg.set(DYNAMIC_STATE_CVAR, "v1;cur=clear").unwrap();
    }
    let opts = cvars_app::weather_from_cvars(&cvars_app::lock(&registry));
    assert!(!opts.cloud_weather_blend);
    assert!(opts.visual.enabled && opts.visual.fog);
    assert_eq!(opts.visual.fog_density, 0.03);
    assert_eq!(opts.visual.fog_falloff, 0.25);
    assert_eq!(opts.visual.fog_base, 5.0);
    assert_eq!(opts.visual.fog_top, 120.0);
    assert_eq!(opts.visual.wet, 0.4);
    assert_eq!(opts.visual.rain_layers, 2);
    assert_eq!(opts.visual.gust, 0.6);
    assert_eq!(opts.visual.gust_period, 5.5);
    assert!(opts.dynamic.enabled);
    assert_eq!(opts.dynamic.seed, 42);
    assert_eq!(opts.dynamic.hold_secs, 30.0);
    assert_eq!(opts.dynamic.blend_secs, 4.0);
    assert_eq!(opts.weather_name, "weather_default_rain");
    assert_eq!(opts.weather_hour, 21);
    assert_eq!(opts.state, "v1;cur=clear");
    // Out-of-range cvar values are rejected by the registry.
    let mut reg = cvars_app::lock(&registry);
    assert!(reg.set("r_weather_fog_density", "2").is_err());
    assert!(reg.set("r_weather_rain_layers", "3").is_err());
    assert!(reg.set("r_weather_dynamic_blend", "0.1").is_err());
}

fn real_root() -> Option<String> {
    for root in [r"D:\Games\GlobalWarRust", r"C:\Games\stalker\GW\GlobalWar"] {
        if std::path::Path::new(root)
            .join("gamedata/configs/weathers/dynamic_weather_sections.ltx")
            .is_file()
        {
            return Some(root.to_owned());
        }
    }
    None
}

#[test]
fn dynamic_weather_is_deterministic_and_state_roundtrips() {
    let Some(root) = real_root() else {
        eprintln!("no game root with weather configs; skipping dynamic weather determinism test");
        return;
    };
    let config = WeatherDynamicConfig::load_from_root(&root)
        .expect("dynamic config")
        .with_timings(2.0, 1.0);
    let mut a = DynamicWeather::new(config.clone(), "clear", 7);
    let mut b = DynamicWeather::new(config.clone(), "clear", 7);
    let dt = 1.0f32 / 60.0;
    let transitions;
    for _ in 0..600 {
        a.update(dt);
        b.update(dt);
    }
    transitions = a.transitions_started();
    assert!(transitions > 0, "2 s dwell triggers transitions within 10 s");
    assert_eq!(a.rng_state(), b.rng_state(), "same seed -> same RNG");
    assert_eq!(a.state(), b.state(), "same seed + dt -> same state");
    assert_eq!(a.time().to_bits(), b.time().to_bits());

    // State codec + restore into a fresh machine: identical continuation.
    let state = a.state();
    assert_eq!(state.seed, 7);
    let text = encode_dynamic_state(&state);
    let decoded = decode_dynamic_state(&text).expect("decode state");
    assert_eq!(decoded, state);
    let mut restored = DynamicWeather::new(config.clone(), "clear", 7);
    restored.restore_state(&decoded).expect("restore state");
    assert_eq!(restored.state(), state);
    for _ in 0..180 {
        a.update(dt);
        restored.update(dt);
    }
    assert_eq!(a.state(), restored.state(), "continuation matches after restore");
    assert_eq!(a.rng_state(), restored.rng_state());

    // Wrong seed is rejected and garbage state strings return None.
    let mut wrong_seed = DynamicWeather::new(config, "clear", 8);
    assert!(wrong_seed.restore_state(&decoded).is_err());
    assert_eq!(wrong_seed.state(), {
        let mut fresh = DynamicWeather::new(
            WeatherDynamicConfig::load_from_root(&root)
                .unwrap()
                .with_timings(2.0, 1.0),
            "clear",
            8,
        );
        fresh.update(0.0);
        fresh.state()
    });
    assert!(decode_dynamic_state("").is_none());
    assert!(decode_dynamic_state("v1;cur=clear").is_none());
    assert!(decode_dynamic_state("v2;cur=clear;tgt=clear;tr=0;be=0;he=0;t=0;trs=0;rng=0;slot=0;seed=1").is_none());
    assert!(decode_dynamic_state("garbage").is_none());
}

#[test]
fn dynamic_weather_class_files_and_blend_sample_stay_in_sync() {
    let Some(root) = real_root() else {
        eprintln!("no game root with weather configs; skipping dynamic weather sample test");
        return;
    };
    let config = WeatherDynamicConfig::load_from_root(&root)
        .expect("dynamic config")
        .with_timings(1.0, 1.0);
    let mut machine = DynamicWeather::new(config, "clear", 3);
    // Advance into a transition.
    let dt = 1.0 / 60.0;
    for _ in 0..6000 {
        machine.update(dt);
        if machine.is_transitioning() {
            break;
        }
    }
    assert!(machine.is_transitioning(), "transition should have started");
    let clear_day = load_weather_day(&root, "weather_default_clear").expect("clear weather");
    let target_name = machine.target_name().to_owned();
    let target_path = [
        format!("weather_default_{}", target_name.to_ascii_lowercase()),
        format!("weather_{}", target_name.to_ascii_lowercase()),
    ];
    let target_day = target_path
        .iter()
        .find_map(|n| load_weather_day(&root, n))
        .expect("target class weather file");
    let cur = day_at_into(&mut crate::weather_app::math::empty_weather(), &clear_day, 12.0);
    assert!(cur);
    let tgt = day_at_into(&mut crate::weather_app::math::empty_weather(), &target_day, 12.0);
    assert!(tgt);
    let cur_w = clear_day.at(12.0).unwrap();
    let tgt_w = target_day.at(12.0).unwrap();
    let expected = machine.sample(&cur_w, &tgt_w);
    let mut got = crate::weather_app::math::empty_weather();
    let mut cur_buf = crate::weather_app::math::empty_weather();
    let mut tgt_buf = crate::weather_app::math::empty_weather();
    assert!(day_at_into(&mut cur_buf, &clear_day, 12.0));
    assert!(day_at_into(&mut tgt_buf, &target_day, 12.0));
    blend_weather_into(&mut got, &cur_buf, &tgt_buf, machine.blend_factor());
    assert_eq!(got.rain_density.to_bits(), expected.rain_density.to_bits());
    assert_eq!(got.fog_color[0].to_bits(), expected.fog_color[0].to_bits());
    assert_eq!(got.sky_texture, expected.sky_texture);
    assert_eq!(got.flares, expected.flares);
}

/// Plan 68 D1: the dynamic-weather restore from a save is a one-shot event
/// with its own load generation, separate from the `r_weather_dynamic_state`
/// cvar publication. The saved state of the completed tick goes into
/// `Weather/Time` through `WeatherRuntime::sync_state`.
mod d1_load_state {
    use super::*;
    use crate::weather_app::{note_load_state, WeatherRuntime};
    use gwe_core::SharedCVars;
    use gwe_render::weather_dynamic::DynamicWeatherState;
    use gwe_render::{
        Renderer, RendererConfig, ThunderboltSettings, WeatherFxMode, WeatherFxSettings,
    };
    use std::path::Path;

    /// Headless fixed step (`--fixed-time 0` freezes only the animation clock,
    /// which is passed as `t = 0.0`; the weather machine advances by this dt).
    const DT: f32 = 1.0 / 60.0;

    // Each weather scenario owns a full GPU device. Concurrent creation
    // and teardown can stall the driver. Hold the guard through Renderer::drop.
    static GPU_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn test_renderer() -> Option<Renderer> {
        use gwe_rhi::{DeviceDesc, RhiInstance};
        let instance = gwe_rhi_wgpu::WgpuInstance::new().ok()?;
        let device = instance.open_device(None, &DeviceDesc::default()).ok()?;
        let device: std::sync::Arc<dyn gwe_rhi::Device> = std::sync::Arc::from(device);
        Renderer::new(
            device,
            RendererConfig {
                width: 320,
                height: 180,
                surface_format: None,
                hdr: true,
            },
        )
        .ok()
    }

    /// Application loop harness: dynamic weather enabled in the registry and
    /// a real `WeatherRuntime` driven exactly like the headless loop
    /// (`t = 0.0`, fixed 1/60 s dt) or like the windowed loop (`sync_opts`
    /// rebuilds the cvar snapshot + bumps its revision when the registry
    /// revision moved, as `cvars_runtime::RuntimeCvars::apply` does).
    struct Harness {
        rt: WeatherRuntime,
        cvars: SharedCVars,
        opts: WeatherRuntimeCvars,
        opts_rev: u64,
        cvar_rev: u64,
    }

    impl Harness {
        fn new_with_state(
            root: &str,
            hold: f32,
            blend: f32,
            seed: i32,
            loaded_state: Option<&str>,
        ) -> Self {
            let cvars = cvars_app::new_registry();
            {
                let mut reg = cvars_app::lock(&cvars);
                reg.set("r_weather_dynamic", "1").expect("dynamic on");
                reg.set("r_weather_dynamic_seed", &seed.to_string())
                    .expect("seed");
                reg.set("r_weather_dynamic_hold", &hold.to_string())
                    .expect("hold");
                reg.set("r_weather_dynamic_blend", &blend.to_string())
                    .expect("blend");
                if let Some(state) = loaded_state {
                    reg.set(DYNAMIC_STATE_CVAR, state).expect("state");
                }
            }
            let mut cfg = crate::Config::default();
            cfg.root = root.to_owned();
            let rt = WeatherRuntime::new(&cfg);
            let opts = cvars_app::weather_from_cvars(&cvars_app::lock(&cvars));
            let cvar_rev = cvars_app::lock(&cvars).revision();
            Self {
                rt,
                cvars,
                opts,
                opts_rev: 1,
                cvar_rev,
            }
        }

        fn new(root: &str, hold: f32, blend: f32, seed: i32) -> Self {
            Self::new_with_state(root, hold, blend, seed, None)
        }

        fn refresh_opts(&mut self) {
            let rev = cvars_app::lock(&self.cvars).revision();
            if rev == self.cvar_rev {
                return;
            }
            self.cvar_rev = rev;
            self.opts = cvars_app::weather_from_cvars(&cvars_app::lock(&self.cvars));
            self.opts_rev = self.opts_rev.wrapping_add(1);
        }

        fn step_dt(&mut self, renderer: &mut Renderer, dt: f32, sync_opts: bool) {
            if sync_opts {
                self.refresh_opts();
            }
            self.rt
                .frame(renderer, &self.cvars, 0.0, dt, &self.opts, self.opts_rev, 0);
        }

        fn step(&mut self, renderer: &mut Renderer, sync_opts: bool) {
            self.step_dt(renderer, DT, sync_opts);
        }

        fn run(&mut self, renderer: &mut Renderer, frames: usize, sync_opts: bool) {
            for _ in 0..frames {
                self.step(renderer, sync_opts);
            }
        }

        fn state(&self) -> DynamicWeatherState {
            self.rt.dynamic().expect("dynamic machine").state()
        }

        /// Save: the runtime owner writes the state of the completed tick into
        /// `r_weather_dynamic_state` (the value the `Weather/Time` encoder
        /// reads) and returns that string.
        fn save_state(&mut self) -> String {
            self.rt.sync_state(&self.cvars);
            cvars_app::lock(&self.cvars)
                .get(DYNAMIC_STATE_CVAR)
                .unwrap_or("")
                .to_owned()
        }

        /// Load commit (`save_app::load`): the Weather/Time cvars are written
        /// and the one-shot load event is published.
        fn load_in_place(&mut self, state: &str) {
            {
                let mut reg = cvars_app::lock(&self.cvars);
                reg.set(DYNAMIC_STATE_CVAR, state).expect("state cvar");
            }
            note_load_state(&self.cvars, state);
        }

        /// External cvar write (console `set`, `--exec`): no load event.
        fn set_cvar(&mut self, value: &str) {
            cvars_app::lock(&self.cvars)
                .set(DYNAMIC_STATE_CVAR, value)
                .expect("state cvar");
        }
    }

    fn near(actual: f64, expected: f64, label: &str) {
        assert!(
            (actual - expected).abs() < 1.0e-5,
            "{label}: {actual} vs {expected}"
        );
    }

    #[test]
    fn climate_load_twice_restores_snow_drifts_and_autonomous_clock() {
        let Some(root) = real_root() else { return };
        let _gpu = GPU_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut renderer) = test_renderer() else { return };
        let mut h = Harness::new(&root, 30., 2., 7);
        {
            let mut reg = cvars_app::lock(&h.cvars);
            for (key, value) in [
                ("r_weather_dynamic", "0"), ("r_weather_visual", "1"),
                ("r_weather", "weather_default_rain"), ("r_weather_hour", "12"),
                ("g_seasons", "1"), ("g_temperature_override", "-5"),
                ("g_snow_initial", "3"), ("g_calendar_day_seconds", "120"),
                ("r_snow_drift", "1"),
            ] {
                reg.set(key, value).unwrap();
            }
        }
        h.step_dt(&mut renderer, 0., true);
        h.step_dt(&mut renderer, 1., true);
        let expected = h.rt.climate.summary().unwrap();
        let state = h.save_state();
        let saved = cvars_app::lock(&h.cvars).get(crate::climate::SNOW_STATE).unwrap().to_owned();
        let (_, payload) = saved.split_once(';').unwrap();
        let (drift, snow) = payload.split_once(';').unwrap();
        assert!(drift.parse::<f64>().unwrap() > 1.8);
        assert!(snow.starts_with("v1;3."));
        for _ in 0..2 {
            h.step_dt(&mut renderer, 1., true);
            assert_ne!(h.rt.climate.summary().unwrap(), expected);
            cvars_app::lock(&h.cvars).set(crate::climate::SNOW_STATE, &saved).unwrap();
            h.load_in_place(&state);
            h.step_dt(&mut renderer, 0., true);
            assert_eq!(h.rt.climate.summary().unwrap(), expected);
            h.rt.sync_state(&h.cvars);
            assert_eq!(cvars_app::lock(&h.cvars).get(crate::climate::SNOW_STATE), Some(saved.as_str()));
        }
    }

    #[test]
    fn ice_load_skips_the_first_step_and_underground_pauses_heat_exchange() {
        let Some(root) = real_root() else { return };
        let _gpu = GPU_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut renderer) = test_renderer() else { return };
        let mut h = Harness::new(&root, 30., 2., 7);
        {
            let mut reg = cvars_app::lock(&h.cvars);
            for (name, value) in [
                ("r_weather_dynamic", "0"),
                ("g_seasons", "1"),
                ("g_calendar_day_seconds", "120"),
                ("g_temperature_override", "-30"),
                ("g_water_freeze", "1"),
            ] {
                reg.set(name, value).unwrap();
            }
        }
        let snow_state = |h: &mut Harness| {
            h.rt.sync_state(&h.cvars);
            cvars_app::lock(&h.cvars)
                .get(crate::climate::SNOW_STATE)
                .unwrap()
                .to_owned()
        };
        let water_heat = |src: &str| src.rsplit(';').next().unwrap().to_owned();
        h.step_dt(&mut renderer, 0., true);
        let initial = snow_state(&mut h);
        h.step_dt(&mut renderer, 10., true);
        let cold = snow_state(&mut h);
        assert!(cold.starts_with("v2;"));
        assert_ne!(water_heat(&cold), water_heat(&initial));
        renderer.set_underground(true);
        h.step_dt(&mut renderer, 10., true);
        assert_eq!(water_heat(&snow_state(&mut h)), water_heat(&cold));
        renderer.set_underground(false);
        h.step_dt(&mut renderer, 10., true);
        assert_ne!(water_heat(&snow_state(&mut h)), water_heat(&cold));

        cvars_app::lock(&h.cvars).set(crate::climate::SNOW_STATE, &cold).unwrap();
        h.load_in_place("");
        h.step_dt(&mut renderer, 10., true);
        assert_eq!(water_heat(&snow_state(&mut h)), water_heat(&cold));
        h.step_dt(&mut renderer, 10., true);
        assert_ne!(water_heat(&snow_state(&mut h)), water_heat(&cold));
        cvars_app::lock(&h.cvars).set("g_water_freeze", "0").unwrap();
        assert!(snow_state(&mut h).starts_with("v1;"));
        h.step_dt(&mut renderer, 10., true);
        assert!(snow_state(&mut h).starts_with("v1;"));
    }

    #[test]
    fn climate_live_changes_keep_mass_and_release_the_weather_clock() {
        let Some(root) = real_root() else { return };
        let _gpu = GPU_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut renderer) = test_renderer() else { return };
        let mut h = Harness::new(&root, 30., 2., 7);
        {
            let mut reg = cvars_app::lock(&h.cvars);
            for (key, value) in [
                ("r_weather_dynamic", "0"), ("r_weather_visual", "1"),
                ("r_weather", "weather_default_rain"), ("r_weather_hour", "12"),
                ("g_seasons", "1"), ("g_temperature_override", "-5"),
                ("g_snow_initial", "3"), ("g_calendar_day_seconds", "120"),
            ] {
                reg.set(key, value).unwrap();
            }
        }
        h.rt.climate.stamp = Some((1, 0));
        h.step(&mut renderer, true);
        let first = h.rt.climate.summary().unwrap();
        assert!(first.contains("rain 0.0000 snow 0.8500 depth_cm 3.00000"), "{first}");
        assert_eq!(renderer.weather_visual().wetness, 0.);
        h.rt.climate.stamp = Some((1, 360000));
        h.step(&mut renderer, true);
        let second = h.rt.climate.summary().unwrap();
        assert!(second.contains("hour 12.1000") && second.contains("depth_cm 3.34"), "{second}");
        cvars_app::lock(&h.cvars).set("g_temperature_override", "1.25").unwrap();
        h.step(&mut renderer, true);
        let mix = h.rt.climate.summary().unwrap();
        assert!(mix.contains("rain 0.4250 snow 0.4250 depth_cm 3.34"), "{mix}");
        h.rt.climate.stamp = Some((2, 0));
        h.step(&mut renderer, true);
        assert!(h.rt.climate.summary().unwrap().contains("depth_cm 3.00000"));
        cvars_app::lock(&h.cvars).set("g_seasons", "0").unwrap();
        h.step(&mut renderer, true);
        assert!(h.rt.climate.summary().is_none());
        assert!(renderer.weather_visual().wetness > 0.8);
    }

    #[test]
    fn d1_load_once_matches_continuous_runs() {
        let Some(root) = real_root() else {
            eprintln!("no game root with weather configs; skipping D1 load scenario");
            return;
        };
        let _gpu = GPU_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut renderer) = test_renderer() else {
            eprintln!("no GPU renderer; skipping D1 load scenario");
            return;
        };

        // ---- Scenario 1: hold 30 s, blend 2 s, seed 7 ----------------------
        let mut cont = Harness::new(&root, 30.0, 2.0, 7);
        cont.run(&mut renderer, 125, true);
        let cont_state = cont.state();
        near(cont_state.time, 125.0 * f64::from(DT), "continuous 125 frames t");
        near(cont_state.time, 2.083333, "continuous 125 frames t (review)");
        assert_eq!(cont_state.current, "clear");
        assert_eq!(cont_state.target, "clear");
        assert_eq!(cont_state.transitions, 0);
        assert_eq!(cont_state.rng, 7);

        // 2 frames, save (exit save: the owner's state of the completed tick),
        // then a fresh `--load` process and 123 more frames with the *stale*
        // cvar snapshot (headless loop keeps the start-up `weather_opts`).
        let mut first = Harness::new(&root, 30.0, 2.0, 7);
        first.run(&mut renderer, 2, true);
        let saved = first.save_state();
        assert!(!saved.is_empty(), "save wrote the dynamic state");
        let mut loaded = Harness::new_with_state(&root, 30.0, 2.0, 7, Some(&saved));
        loaded.run(&mut renderer, 123, false);
        let loaded_state = loaded.state();
        assert_eq!(loaded_state, cont_state, "load + 123 == continuous 125");
        near(loaded_state.time, 2.083333, "load + 123 frames t (review)");
        assert_eq!(loaded_state.current, "clear");
        assert_eq!(loaded_state.target, "clear");
        assert_eq!(loaded_state.transitions, 0);
        assert_eq!(loaded_state.rng, 7);

        // Same scenario, load in place (same process) after the machine moved
        // on: the restore happens once before the next tick.
        let mut live = Harness::new(&root, 30.0, 2.0, 7);
        live.run(&mut renderer, 2, false);
        let saved_live = live.save_state();
        live.run(&mut renderer, 17, false);
        assert!(live.state().time > 0.25, "machine advanced before the load");
        live.load_in_place(&saved_live);
        live.run(&mut renderer, 123, false);
        assert_eq!(live.state(), cont_state, "in-place load + 123 == continuous");

        // ---- Scenario 2: hold 1 s, blend 0.5 s, seed 7 ---------------------
        let mut cont = Harness::new(&root, 1.0, 0.5, 7);
        cont.run(&mut renderer, 330, true);
        let cont_b = cont.state();
        near(cont_b.time, 330.0 * f64::from(DT), "continuous 330 frames t");
        near(cont_b.time, 5.5, "continuous 330 frames t (review)");
        assert_eq!(cont_b.transitions, 2, "two transitions in 5.5 s");
        assert_eq!(cont_b.current, "pasmurno");
        assert_eq!(cont_b.target, "pasmurno");
        assert!(!cont_b.transitioning);
        assert_eq!(cont_b.rng, 8709371129873690715);

        let mut first_b = Harness::new(&root, 1.0, 0.5, 7);
        first_b.run(&mut renderer, 195, true);
        let saved_b = first_b.save_state();
        let mut loaded_b = Harness::new_with_state(&root, 1.0, 0.5, 7, Some(&saved_b));
        loaded_b.run(&mut renderer, 135, false);
        let st_b = loaded_b.state();
        assert_eq!(st_b, cont_b, "195 frames + load + 135 == continuous 330");
        near(st_b.time, 5.5, "load + 135 frames t (review)");
        assert_eq!(st_b.current, "pasmurno");
        assert_eq!(st_b.target, "pasmurno");
        assert_eq!(st_b.transitions, 2);
        assert_eq!(st_b.rng, 8709371129873690715);

        // In place: 195 frames, save, drift 20 frames, load, 135 frames.
        let mut live_b = Harness::new(&root, 1.0, 0.5, 7);
        live_b.run(&mut renderer, 195, false);
        let saved_live_b = live_b.save_state();
        live_b.run(&mut renderer, 20, false);
        live_b.load_in_place(&saved_live_b);
        live_b.run(&mut renderer, 135, false);
        assert_eq!(live_b.state(), cont_b, "in-place 195/20/load/135 == continuous");
    }

    #[test]
    fn d1_boundaries_mid_blend_and_long_series_match_continuous() {
        let Some(root) = real_root() else {
            eprintln!("no game root with weather configs; skipping D1 boundary scenario");
            return;
        };
        let _gpu = GPU_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut renderer) = test_renderer() else {
            eprintln!("no GPU renderer; skipping D1 boundary scenario");
            return;
        };

        // 59 / 60 / 61 frames: right at the hold expiry of the 1 s dwell.
        for at in [59usize, 60, 61] {
            let mut cont = Harness::new(&root, 1.0, 0.5, 7);
            cont.run(&mut renderer, 130, true);
            let cont_state = cont.state();
            let mut split = Harness::new(&root, 1.0, 0.5, 7);
            split.run(&mut renderer, at, true);
            let saved = split.save_state();
            let mut loaded = Harness::new_with_state(&root, 1.0, 0.5, 7, Some(&saved));
            loaded.run(&mut renderer, 130 - at, false);
            assert_eq!(
                loaded.state(),
                cont_state,
                "save/load at frame {at} == continuous 130"
            );
        }

        // Load in the middle of a blend.
        let mut cont = Harness::new(&root, 1.0, 0.5, 7);
        let mut mid_at = None;
        for frame in 1..=400 {
            cont.step(&mut renderer, true);
            let st = cont.state();
            if st.transitioning && st.blend_elapsed > 0.2 && st.blend_elapsed < 0.3 {
                mid_at = Some((frame, st));
                break;
            }
        }
        let (frame, mid_state) =
            mid_at.expect("a transition mid-blend exists within 400 frames");
        assert!(mid_state.transitioning);
        cont.run(&mut renderer, 140, true);
        let cont_state = cont.state();
        let mut split = Harness::new(&root, 1.0, 0.5, 7);
        split.run(&mut renderer, frame, true);
        assert_eq!(split.state(), mid_state, "harness at frame {frame}");
        let saved = split.save_state();
        let mut loaded = Harness::new_with_state(&root, 1.0, 0.5, 7, Some(&saved));
        loaded.run(&mut renderer, 140, false);
        assert_eq!(
            loaded.state(),
            cont_state,
            "mid-blend load at frame {frame} == continuous"
        );

        // A longer series: ten transitions (ten+ dwell/blend cycles).
        let mut cont = Harness::new(&root, 1.0, 0.5, 7);
        let mut frames = 0usize;
        loop {
            cont.step(&mut renderer, true);
            frames += 1;
            if cont.state().transitions >= 10 || frames >= 5000 {
                break;
            }
        }
        assert!(cont.state().transitions >= 10, "ten transitions within 5000 frames");
        // Move into the hold after the tenth transition, save, then compare.
        cont.run(&mut renderer, 12, true);
        frames += 12;
        let saved = cont.save_state();
        let at_ten = cont.state();
        cont.run(&mut renderer, 120, true);
        let cont_state = cont.state();
        let mut loaded = Harness::new_with_state(&root, 1.0, 0.5, 7, Some(&saved));
        loaded.run(&mut renderer, 120, false);
        assert_eq!(
            loaded.state(),
            cont_state,
            "load after ten transitions ({} transitions, t {:.3}) + 120 frames == continuous (saved at frame {frames})",
            at_ten.transitions,
            at_ten.time
        );
        assert!(cont_state.transitions >= 10);
    }

    #[test]
    fn d1_repeated_load_same_slot_save_same_tick_and_console_command() {
        let Some(root) = real_root() else {
            eprintln!("no game root with weather configs; skipping D1 load-event scenario");
            return;
        };
        let _gpu = GPU_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut renderer) = test_renderer() else {
            eprintln!("no GPU renderer; skipping D1 load-event scenario");
            return;
        };

        // Reference: continuous 21 frames.
        let mut reference = Harness::new(&root, 1.0, 0.5, 7);
        reference.run(&mut renderer, 21, true);
        let reference_state = reference.state();

        // Repeat load of the same slot with byte-identical input (two F9 in a
        // row): every load is a new generation and applies again even though
        // the cvar string did not change.
        let mut h = Harness::new(&root, 1.0, 0.5, 7);
        h.run(&mut renderer, 20, false);
        let saved = h.save_state();
        h.run(&mut renderer, 14, false);
        h.load_in_place(&saved);
        h.step(&mut renderer, false);
        let after_first = h.state();
        assert_eq!(
            after_first, reference_state,
            "first load: saved state + one tick == continuous 21"
        );
        h.load_in_place(&saved);
        h.step(&mut renderer, false);
        let after_second = h.state();
        assert_eq!(
            after_second, after_first,
            "second identical load applies again (same saved state + one tick)"
        );
        // Without a load the machine keeps running (no spurious rollback).
        h.step(&mut renderer, false);
        near(
            h.state().time,
            after_first.time + f64::from(DT),
            "no load: time advances",
        );

        // Save in the same tick as a load (no frame in between): the pending
        // load is applied before encoding, so the save captures the loaded
        // state.
        let mut same_tick = Harness::new(&root, 1.0, 0.5, 7);
        same_tick.run(&mut renderer, 20, false);
        let saved_st = same_tick.save_state();
        let st20 = same_tick.state();
        same_tick.run(&mut renderer, 9, false);
        same_tick.load_in_place(&saved_st);
        let save_now = same_tick.save_state();
        assert_eq!(
            save_now, saved_st,
            "save right after the load captures the loaded state"
        );
        same_tick.step(&mut renderer, false);
        assert_eq!(
            same_tick.state(),
            reference_state,
            "loaded state + one tick == continuous 21"
        );
        // Paused (dt = 0): the load still applies before the tick, time stays.
        let mut paused = Harness::new_with_state(&root, 1.0, 0.5, 7, Some(&saved_st));
        paused.step_dt(&mut renderer, 0.0, false);
        assert_eq!(paused.state(), st20, "paused frame restores without advancing");

        // Manual console command `set r_weather_dynamic_state ...`: a new cvar
        // snapshot is an external command and restores once (windowed cvar
        // layer rebuilds `weather_opts` on the revision bump).
        let mut console = Harness::new(&root, 1.0, 0.5, 7);
        console.run(&mut renderer, 30, true);
        let mid = encode_dynamic_state(&console.state());
        console.run(&mut renderer, 90, true);
        assert!(console.state().time > 1.9, "machine advanced before the command");
        console.set_cvar(&mid);
        console.step(&mut renderer, true);
        let mut reference31 = Harness::new(&root, 1.0, 0.5, 7);
        reference31.run(&mut renderer, 31, true);
        assert_eq!(
            console.state(),
            reference31.state(),
            "console state restored once (frame 30 state + one tick)"
        );
        // And it never loops: 180 more frames == continuous 211.
        console.run(&mut renderer, 180, true);
        reference31.run(&mut renderer, 180, true);
        assert_eq!(
            console.state(),
            reference31.state(),
            "console restore does not loop (continuous 211)"
        );

        // Same no-loop guarantee with a stale headless snapshot: initial
        // opts.state stays the loaded string while the machine publishes new
        // states to the cvar.
        let mut headless = Harness::new_with_state(&root, 1.0, 0.5, 7, Some(&saved_st));
        headless.run(&mut renderer, 181, false);
        let mut cont = Harness::new(&root, 1.0, 0.5, 7);
        cont.run(&mut renderer, 20, true);
        let cont_loaded = {
            // 20 frames state == saved_st (st20); + 181 frames.
            cont.run(&mut renderer, 181, true);
            cont.state()
        };
        assert_eq!(
            headless.state(),
            cont_loaded,
            "stale snapshot never re-applies the loaded state (181 frames)"
        );

        // Old save / foreign string: an undecodable state is ignored once and
        // never rolls the machine back.
        let mut old_save = Harness::new_with_state(&root, 1.0, 0.5, 7, Some("v1;garbage"));
        old_save.run(&mut renderer, 120, false);
        let mut plain = Harness::new(&root, 1.0, 0.5, 7);
        plain.run(&mut renderer, 120, false);
        assert_eq!(old_save.state(), plain.state(), "junk state ignored");
        near(plain.state().time, 120.0 * f64::from(DT), "plain 120 frames t");
    }

    #[test]
    fn surge_effect_reuses_cubes_and_restores_weather_in_one_session() {
        let Some(root) = real_root() else { return };
        if !Path::new(&root).join("gamedata/configs/weathers/weather_surge.ltx").is_file() {
            return;
        }
        let _gpu = GPU_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut renderer) = test_renderer() else { return };
        let cfg = crate::Config {
            root: root.clone(), weather: Some("weather_default_clear".into()),
            weather_fx: WeatherFxMode::High, ..Default::default()
        };
        crate::apply_sky_options(&mut renderer, &cfg);
        let base = renderer.sky();
        let mut rt = WeatherRuntime::new(&cfg);
        let cvars = cvars_app::new_registry();
        let mut opts = cvars_app::weather_from_cvars(&cvars_app::lock(&cvars));
        opts.weather_name = "weather_default_clear".into();
        opts.effect = "weather_surge".into();
        rt.frame(&mut renderer, &cvars, 120.0, DT, &opts, 1, 0);
        assert!(rt.current_sample().unwrap().sky_texture.contains("13_vibros"));
        assert_ne!(renderer.sky().sky_color, [0.0; 3]);
        assert!(renderer.sky_cube_bound());
        let first = rt.stats().texture_reloads;
        rt.frame(&mut renderer, &cvars, 121.0, DT, &opts, 1, 0);
        assert_eq!(rt.stats().texture_reloads, first);
        rt.frame(&mut renderer, &cvars, 180.0, DT, &opts, 1, 0);
        assert!(rt.current_sample().unwrap().sky_texture.contains("12_vibros"));
        rt.frame(&mut renderer, &cvars, 301.0, DT, &opts, 1, 0);
        assert_eq!(rt.stats().texture_reloads, first + 2);
        assert_eq!(renderer.sky(), base);
        assert!(renderer.sky_cube_bound());
        assert!(renderer.weather_fx().thunderbolt_collection.is_empty());
        // Starting from the console anchors the effect to the command time.
        opts.effect = "off".into();
        rt.frame(&mut renderer, &cvars, 600.0, DT, &opts, 2, 0);
        opts.effect = "weather_surge".into();
        rt.frame(&mut renderer, &cvars, 601.0, DT, &opts, 3, 0);
        assert_eq!(rt.current_sample().unwrap().section, "v_01");
        opts.effect = "off".into();
        rt.frame(&mut renderer, &cvars, 602.0, DT, &opts, 4, 0);
        assert_eq!(renderer.sky(), base);
    }

    #[test]
    fn d1_runtime_apply_fx_tracks_thunderbolt_collection() {
        let Some(root) = real_root() else {
            eprintln!("no game root with weather configs; skipping thunderbolt FX test");
            return;
        };
        let _gpu = GPU_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut renderer) = test_renderer() else {
            eprintln!("no GPU renderer; skipping thunderbolt FX test");
            return;
        };
        let read = |name: &str| {
            std::fs::read_to_string(Path::new(&root).join("gamedata/configs/weathers").join(name))
                .ok()
        };
        let Some(tb_text) = read("thunderbolt.ltx") else {
            eprintln!("thunderbolt.ltx missing; skipping thunderbolt FX test");
            return;
        };
        let Some(clear_text) = read("weather_default_clear.ltx") else {
            eprintln!("weather_default_clear.ltx missing; skipping thunderbolt FX test");
            return;
        };
        let Some(groza_text) = read("weather_default_groza.ltx") else {
            eprintln!("weather_default_groza.ltx missing; skipping thunderbolt FX test");
            return;
        };
        let clear = Weather::parse_at_hour("weather_default_clear", &clear_text, 12)
            .expect("clear hour 12");
        let groza = Weather::parse_at_hour("weather_default_groza", &groza_text, 12)
            .expect("groza hour 12");
        assert_eq!(clear.thunderbolt, "", "shipped clear has an empty thunderbolt key");
        assert_eq!(
            groza.thunderbolt.to_ascii_lowercase(),
            "thunderbolt_collection_default"
        );
        let thunderbolt = ThunderboltSettings::parse_ltx(&tb_text);
        assert!(thunderbolt.has_collection("thunderbolt_collection_default"));
        renderer.set_weather_fx(WeatherFxSettings {
            mode: WeatherFxMode::High,
            thunderbolt,
            ..WeatherFxSettings::default()
        });
        let mut cfg = crate::Config::default();
        cfg.root = root.clone();
        let mut rt = WeatherRuntime::new(&cfg);

        // Start in clear: the empty collection disables lightning even though
        // `bolt_period` / `bolt_duration` are positive.
        rt.apply_fx_for_test(&mut renderer, &clear);
        let fx = renderer.weather_fx();
        assert_eq!(fx.thunderbolt_collection, "");
        assert_eq!(fx.bolt_period.to_bits(), clear.bolt_period.max(0.0).to_bits());
        assert_eq!(fx.bolt_duration.to_bits(), clear.bolt_duration.max(0.0).to_bits());
        assert!(!fx.lightning_enabled(), "empty collection: no lightning in clear");

        // Clear -> groza: the runtime path adopts the collection.
        rt.apply_fx_for_test(&mut renderer, &groza);
        let fx = renderer.weather_fx();
        assert_eq!(
            fx.thunderbolt_collection.to_ascii_lowercase(),
            "thunderbolt_collection_default"
        );
        assert!(fx.lightning_enabled(), "groza collection enables lightning");

        // Back to clear: lightning is disabled again.
        rt.apply_fx_for_test(&mut renderer, &clear);
        let fx = renderer.weather_fx();
        assert_eq!(fx.thunderbolt_collection, "");
        assert!(!fx.lightning_enabled(), "clear after groza: no lightning");

        // The FX cache key includes the collection: changing only the
        // `thunderbolt` key (same numbers / flares) still applies.
        let mut stancia = clear.clone();
        stancia.thunderbolt = "thunderbolt_collection_stancia".to_owned();
        rt.apply_fx_for_test(&mut renderer, &stancia);
        let fx = renderer.weather_fx();
        assert_eq!(fx.thunderbolt_collection, "thunderbolt_collection_stancia");
        assert!(fx.lightning_enabled());
    }
}

#[test]
fn surface_wetness_accumulates_and_drains_independently_of_frame_rate() {
    use crate::weather_app::math::advance_surface_wetness as step;
    let wet = step(0.0, 0.85, 12.0);
    let finer = (0..720).fold(0.0, |value, _| step(value, 0.85, 1.0 / 60.0));
    assert!((wet - finer).abs() < 1e-5);
    assert!(wet > 0.5 && wet < 0.85);
    let after_rain = step(wet, 0.0, 12.0);
    assert!(after_rain < wet && after_rain > 0.4);
    assert!(step(after_rain, 0.0, 300.0) < 0.01);
    for dt in [0.0, -1.0, f32::NAN] {
        assert_eq!(step(wet, 0.0, dt), wet);
    }
}
