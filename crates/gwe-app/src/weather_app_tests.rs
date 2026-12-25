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
fn visual_settings_default_is_neutral_and_derived_values_follow_weather() {
    // Master off: always the neutral renderer default (bit-identical frame).
    let rain = weather_b();
    assert_eq!(
        visual_settings_from(&WeatherVisualOpts::default(), Some(&rain)),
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
fn runtime_cvars_defaults_are_neutral_and_settings_apply() {
    let registry = cvars_app::new_registry();
    let opts = cvars_app::weather_from_cvars(&cvars_app::lock(&registry));
    assert_eq!(opts.visual, WeatherVisualOpts::default());
    assert_eq!(opts.dynamic, WeatherDynamicOpts::default());
    assert!(!opts.visual.enabled && !opts.dynamic.enabled);
    assert_eq!(opts.dynamic.seed, 1);
    assert_eq!(opts.dynamic.hold_secs, 240.0);
    assert_eq!(opts.dynamic.blend_secs, 10.0);
    assert_eq!(opts.weather_name, "");
    assert_eq!(opts.weather_hour, 12);
    assert!(opts.state.is_empty());
    assert_eq!(
        visual_settings_from(&opts.visual, Some(&weather_b())),
        WeatherVisualSettings::default()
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
        reg.set("r_weather_dynamic_blend", "4").unwrap();
        reg.set("r_weather", "weather_default_rain").unwrap();
        reg.set("r_weather_hour", "21").unwrap();
        reg.set(DYNAMIC_STATE_CVAR, "v1;cur=clear").unwrap();
    }
    let opts = cvars_app::weather_from_cvars(&cvars_app::lock(&registry));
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
