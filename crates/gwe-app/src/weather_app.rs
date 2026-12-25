//! Weather integration (plan 38 §2, remaining application phase): the
//! already-implemented `gwe-render` weather cores wired into the runtime.
//!
//! * **Dynamic weather** (`r_weather_dynamic` / `--weather-dynamic [seed]`,
//!   default off): drives `DynamicWeather::update(dt)` on simulation time,
//!   resolves the current/target class weather files at the active hour and
//!   blends them with [`Weather::lerp`] (via the allocation-free
//!   [`blend_weather_into`], bit-identical to `Weather::lerp`), then applies
//!   the sample through the existing renderer pipeline (`set_sky`,
//!   `set_rain`, `set_environment`, `set_water_intensity`, `set_weather_fx`,
//!   `set_clouds`, `set_sky_textures`). Seed, dwell/blend timings and the
//!   machine state (`r_weather_dynamic_state`) live in cvars and are saved
//!   in the existing `Weather/Time` save section (additive entries; old
//!   slots still load). Deterministic: no wall-clock reads here, the caller
//!   passes `dt` (headless = fixed 1/60 s per frame, windowed = frame delta
//!   clamped to 0.25 s; `--fixed-time` freezes only the renderer animation
//!   clock, so headless `--fixed-time 0 --weather-dynamic N --frames K` is
//!   reproducible frame for frame).
//! * **Weather visuals** (`r_weather_visual` + `r_weather_*`, default off):
//!   derives [`WeatherVisualSettings`] from the cvars and the current weather
//!   sample (height fog density/colour/far plane, wetness from
//!   `rain_density` when `r_weather_wet < 0`, rain layers, wind gusts) and
//!   calls `Renderer::set_weather_visual` only when the settings change. The
//!   default (master off) applies `WeatherVisualSettings::default()`, which
//!   is bit-identical to a renderer without the system.
//! * **Hourly cycle `--weather-cycle`**: the renderer keeps resampling sky /
//!   rain / fog every frame; this module additionally reloads the sky cube
//!   map / clouds texture and the cloud weather profile when the sampled
//!   hour selects different textures or a different profile (throttled to
//!   hour boundaries, textures decoded once and reused, GPU upload only on a
//!   texture-name change).
//!
//! Default-off cost: [`WeatherRuntime::frame`] returns after three boolean
//! checks; nothing is loaded, parsed or uploaded until one of the features
//! is enabled.

use std::collections::HashMap;

use gwe_core::{CVars, SharedCVars};
use gwe_render::weather_dynamic::DynamicWeather;
use gwe_render::{
    FlareSettings, Renderer, Weather, WeatherDay, WeatherVisualSettings, WorldTexture,
};

#[path = "weather_app_math.rs"]
pub(crate) mod math;
#[path = "weather_app_ops.rs"]
mod ops;

use math::{
    assign_str, empty_weather, encode_dynamic_state, load_weather_day, visual_settings_from,
};
/// Cvar holding the serialized dynamic-weather machine state (saved in the
/// `Weather/Time` save section, never archived to `gwe_settings.ltx`).
pub const DYNAMIC_STATE_CVAR: &str = "r_weather_dynamic_state";
/// Machine state is written back to the cvar at most once per this many
/// simulated seconds (and immediately on every transition change).
pub const STATE_SYNC_SECS: f64 = 1.0;

/// Visual v2 cvar values (`r_weather_visual` + tuning).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WeatherVisualOpts {
    /// Master switch (`r_weather_visual`): off = neutral defaults.
    pub enabled: bool,
    /// Height fog switch (`r_weather_fog`).
    pub fog: bool,
    /// Base density 1/m (`r_weather_fog_density`; `0` = auto from the
    /// weather `fog_density / fog_distance`).
    pub fog_density: f32,
    /// Height falloff 1/m (`r_weather_fog_falloff`).
    pub fog_falloff: f32,
    /// Fog base height in metres (`r_weather_fog_base`).
    pub fog_base: f32,
    /// Fog top clamp in metres (`r_weather_fog_top`).
    pub fog_top: f32,
    /// Wetness (`r_weather_wet`): `< 0` = auto from `rain_density`, `0..=1`
    /// explicit.
    pub wet: f32,
    /// Rain layers (`r_weather_rain_layers`): `1` legacy, `2` near + far veil.
    pub rain_layers: u8,
    /// Wind gust factor (`r_weather_gust`), `0..=1`.
    pub gust: f32,
    /// Wind gust period seconds (`r_weather_gust_period`).
    pub gust_period: f32,
}

impl Default for WeatherVisualOpts {
    fn default() -> Self {
        Self {
            enabled: false,
            fog: false,
            fog_density: 0.0,
            fog_falloff: 0.12,
            fog_base: 0.0,
            fog_top: 300.0,
            wet: -1.0,
            rain_layers: 1,
            gust: 0.0,
            gust_period: 4.0,
        }
    }
}

/// Dynamic weather cvar values (`r_weather_dynamic*`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WeatherDynamicOpts {
    pub enabled: bool,
    pub seed: u64,
    pub hold_secs: f32,
    pub blend_secs: f32,
}

impl Default for WeatherDynamicOpts {
    fn default() -> Self {
        Self {
            enabled: false,
            seed: 1,
            hold_secs: gwe_render::DEFAULT_HOLD_SECS,
            blend_secs: gwe_render::DEFAULT_BLEND_SECS,
        }
    }
}

/// Snapshot of all weather-integration cvars, rebuilt by the runtime cvar
/// layer only when one of them changes (no per-frame registry lock).
#[derive(Clone, Debug, PartialEq)]
pub struct WeatherRuntimeCvars {
    pub visual: WeatherVisualOpts,
    pub dynamic: WeatherDynamicOpts,
    /// `r_weather` (empty = default procedural sky baseline).
    pub weather_name: String,
    /// `r_weather_hour` (0..23).
    pub weather_hour: u8,
    /// `r_weather_dynamic_state` (serialized machine state from a save).
    pub state: String,
}

impl WeatherRuntimeCvars {
    /// Reads the weather cvars of `registry` (missing cvars fall back to the
    /// neutral defaults of the integration).
    pub fn from_cvars(registry: &CVars) -> Self {
        let b = |n: &str, d: bool| registry.get_bool(n).unwrap_or(d);
        let f = |n: &str, d: f32| {
            let v = registry.get_f32(n).unwrap_or(d);
            if v.is_finite() {
                v
            } else {
                d
            }
        };
        Self {
            visual: WeatherVisualOpts {
                enabled: b("r_weather_visual", false),
                fog: b("r_weather_fog", false),
                fog_density: f("r_weather_fog_density", 0.0),
                fog_falloff: f("r_weather_fog_falloff", 0.12),
                fog_base: f("r_weather_fog_base", 0.0),
                fog_top: f("r_weather_fog_top", 300.0),
                wet: f("r_weather_wet", -1.0),
                rain_layers: registry.get_i32("r_weather_rain_layers").unwrap_or(1).clamp(1, 2) as u8,
                gust: f("r_weather_gust", 0.0),
                gust_period: f("r_weather_gust_period", 4.0),
            },
            dynamic: WeatherDynamicOpts {
                enabled: b("r_weather_dynamic", false),
                seed: registry.get_i32("r_weather_dynamic_seed").unwrap_or(1).max(0) as u64,
                hold_secs: f("r_weather_dynamic_hold", gwe_render::DEFAULT_HOLD_SECS),
                blend_secs: f("r_weather_dynamic_blend", gwe_render::DEFAULT_BLEND_SECS),
            },
            weather_name: registry.get("r_weather").unwrap_or("").to_owned(),
            weather_hour: registry.get_i32("r_weather_hour").unwrap_or(12).clamp(0, 23) as u8,
            state: registry.get(DYNAMIC_STATE_CVAR).unwrap_or("").to_owned(),
        }
    }
}

/// Diagnostics counters of the integration (log/tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WeatherRuntimeStats {
    pub samples_applied: u64,
    pub visual_updates: u64,
    pub texture_reloads: u64,
    pub cloud_profile_updates: u64,
}
// ---------------------------------------------------------------------------
// Application runtime
// ---------------------------------------------------------------------------

/// Per-run weather integration state: dynamic machine, baseline weather day
/// cache, sampling buffers, texture/flare caches and renderer sync keys.
pub struct WeatherRuntime {
    root: String,
    cycle_secs: f32,
    startup_hour: f32,
    flares_ltx: Option<String>,
    flares_loaded: bool,
    // Baseline weather file (`r_weather`).
    base_name: String,
    base_day: Option<WeatherDay>,
    base_loaded: bool,
    // Dynamic machine + its class weather files.
    dynamic: Option<DynamicWeather>,
    dynamic_failed: bool,
    dynamic_active: bool,
    dynamic_seed: u64,
    dynamic_timings: (f32, f32),
    class_days: HashMap<String, Option<WeatherDay>>,
    renderer_cycle_on: bool,
    // Sampling buffers (reused: no per-frame allocations).
    sample: Weather,
    cur_buf: Weather,
    tgt_buf: Weather,
    sample_valid: bool,
    want_sky: String,
    want_clouds: String,
    // Renderer sync keys.
    last_opts_rev: u64,
    last_generation: u64,
    last_hour_idx: i32,
    texture_key: (String, String),
    texture_key_valid: bool,
    sky_cache: HashMap<String, Option<WorldTexture>>,
    clouds_cache: HashMap<String, Option<WorldTexture>>,
    flare_cache: HashMap<String, Option<FlareSettings>>,
    last_fx_key: (f32, f32, f32, String),
    profile_class: String,
    force_apply: bool,
    touched: bool,
    prev_transitioning: bool,
    // Dynamic state sync to `r_weather_dynamic_state`.
    last_state_sync_time: f64,
    last_state_transitions: u64,
    last_state_string: String,
    last_logged_transitions: u64,
    // Diagnostics.
    samples_applied: u64,
    visual_updates: u64,
    texture_reloads: u64,
    cloud_profile_updates: u64,
}
impl WeatherRuntime {
    /// Creates the runtime for a run. Performs no file IO unless the hourly
    /// cycle is active (the startup weather file is then parsed once to seed
    /// the texture key); everything else is loaded lazily on first use, so a
    /// default run (all features off) pays nothing.
    pub fn new(cfg: &crate::Config) -> Self {
        let cycle_secs = if cfg.weather_cycle.is_finite() {
            cfg.weather_cycle.max(0.0)
        } else {
            0.0
        };
        let mut rt = Self {
            root: cfg.root.clone(),
            cycle_secs,
            startup_hour: cfg.weather_hour as f32,
            flares_ltx: None,
            flares_loaded: false,
            base_name: cfg.weather.clone().unwrap_or_default(),
            base_day: None,
            base_loaded: false,
            dynamic: None,
            dynamic_failed: false,
            dynamic_active: false,
            dynamic_seed: 0,
            dynamic_timings: (0.0, 0.0),
            class_days: HashMap::new(),
            renderer_cycle_on: cycle_secs > 0.0 && cfg.weather.is_some(),
            sample: empty_weather(),
            cur_buf: empty_weather(),
            tgt_buf: empty_weather(),
            sample_valid: false,
            want_sky: String::new(),
            want_clouds: String::new(),
            last_opts_rev: u64::MAX,
            last_generation: u64::MAX,
            last_hour_idx: i32::MIN,
            texture_key: (String::new(), String::new()),
            texture_key_valid: false,
            sky_cache: HashMap::new(),
            clouds_cache: HashMap::new(),
            flare_cache: HashMap::new(),
            last_fx_key: (f32::NAN, f32::NAN, f32::NAN, String::new()),
            profile_class: String::new(),
            force_apply: false,
            touched: false,
            prev_transitioning: false,
            last_state_sync_time: 0.0,
            last_state_transitions: u64::MAX,
            last_state_string: String::new(),
            last_logged_transitions: u64::MAX,
            samples_applied: 0,
            visual_updates: 0,
            texture_reloads: 0,
            cloud_profile_updates: 0,
        };
        if cycle_secs > 0.0 {
            if let Some(name) = cfg.weather.as_deref() {
                rt.base_day = load_weather_day(&rt.root, name);
                rt.base_loaded = true;
                rt.seed_texture_key(cfg.clouds);
                rt.last_state_string = String::new();
            }
        }
        rt
    }

    /// Diagnostics snapshot.
    pub fn stats(&self) -> WeatherRuntimeStats {
        WeatherRuntimeStats {
            samples_applied: self.samples_applied,
            visual_updates: self.visual_updates,
            texture_reloads: self.texture_reloads,
            cloud_profile_updates: self.cloud_profile_updates,
        }
    }

    /// The live dynamic machine (`None` while dynamic weather is off / the
    /// config could not be loaded).
    #[allow(dead_code)]
    pub fn dynamic(&self) -> Option<&DynamicWeather> {
        self.dynamic.as_ref()
    }

    /// `true` while dynamic weather owns the sky/rain/fog pipeline.
    pub fn dynamic_active(&self) -> bool {
        self.dynamic_active
    }

    /// Current sampled weather (for logs/tests; valid after the first
    /// applied sample).
    #[allow(dead_code)]
    pub fn current_sample(&self) -> Option<&Weather> {
        self.sample_valid.then_some(&self.sample)
    }

    fn set_visuals(&mut self, renderer: &mut Renderer, opts: &WeatherVisualOpts) {
        let visual = if opts.enabled {
            let sample = self.sample_valid.then_some(&self.sample);
            visual_settings_from(opts, sample)
        } else {
            WeatherVisualSettings::default()
        };
        if renderer.weather_visual() != visual {
            renderer.set_weather_visual(visual);
            self.visual_updates += 1;
        }
    }

    /// Writes the current dynamic machine state into `r_weather_dynamic_state`
    /// immediately (used on clean exit before `--save`).
    pub fn sync_state(&mut self, cvars: &SharedCVars) {
        let Some(m) = self.dynamic.as_ref() else {
            return;
        };
        let s = encode_dynamic_state(&m.state());
        let time = m.time();
        let transitions = m.transitions_started();
        if s != self.last_state_string {
            if let Err(e) = crate::cvars_app::lock(cvars).set(DYNAMIC_STATE_CVAR, &s) {
                log::warn!("weather dynamic: cannot store state in {DYNAMIC_STATE_CVAR}: {e}");
            } else {
                assign_str(&mut self.last_state_string, &s);
            }
        }
        self.last_state_sync_time = time;
        self.last_state_transitions = transitions;
    }

    /// Per-frame entry point. `t` is the animation clock (seconds), `dt` the
    /// dynamic-weather simulation step (headless fixed 1/60 s per frame,
    /// windowed frame delta clamped to 0.25 s — independent of `--fixed-time`,
    /// which freezes the renderer animation clock only),
    /// `opts_rev` / `generation` are the runtime cvar revision and the
    /// `apply_sky_options` generation of the cvar layer. Returns `true` when
    /// renderer weather state was touched this frame.
    #[allow(clippy::too_many_arguments)]
    pub fn frame(
        &mut self,
        renderer: &mut Renderer,
        cvars: &SharedCVars,
        t: f32,
        dt: f32,
        opts: &WeatherRuntimeCvars,
        opts_rev: u64,
        generation: u64,
    ) -> bool {
        // Default off: visual off, dynamic off and no hourly cycle — a few
        // boolean checks, no file / cvar / renderer work at all.
        if !self.touched
            && !opts.visual.enabled
            && !opts.dynamic.enabled
            && self.cycle_secs <= 0.0
        {
            self.last_opts_rev = opts_rev;
            self.last_generation = generation;
            return false;
        }
        let first = !self.touched;
        let opts_changed = opts_rev != self.last_opts_rev;
        let generation_changed = generation != self.last_generation;
        self.last_opts_rev = opts_rev;
        self.last_generation = generation;
        let active = opts.visual.enabled || opts.dynamic.enabled || self.cycle_secs > 0.0;
        // Hour of day: advanced by the animation clock in hourly-cycle mode
        // (same formula as the renderer's cycle), otherwise `--weather-hour`.
        let hour = if self.cycle_secs > 0.0 {
            let secs = if t.is_finite() && t > 0.0 { t } else { 0.0 };
            ((secs / self.cycle_secs) * 24.0).rem_euclid(24.0)
        } else {
            opts.weather_hour as f32
        };
        let hour_idx = hour.floor() as i32;
        let hour_changed = hour_idx != self.last_hour_idx;
        self.last_hour_idx = hour_idx;
        let clouds_enabled = Self::clouds_enabled(renderer);
        // Baseline weather file: reload when the name changed or after the
        // cvar layer re-applied the baseline (`apply_sky_options`).
        let name_changed = self.base_name != opts.weather_name || !self.base_loaded;
        if first || name_changed || generation_changed {
            self.ensure_base(&opts.weather_name, clouds_enabled);
            if generation_changed && !name_changed {
                // apply_sky_options reloaded the startup-hour baseline
                // textures; re-seed the key so the next sample re-uploads
                // its own textures when different.
                self.seed_texture_key(clouds_enabled);
                self.force_apply = true;
                self.profile_class.clear();
            }
            if generation_changed && self.cycle_secs > 0.0 && self.base_day.is_some() {
                // `apply_sky_options` re-installed the hourly cycle on the
                // (new) baseline weather; dynamic mode will switch it off.
                self.renderer_cycle_on = true;
                self.load_flares();
                renderer.set_weather_cycle_flares(self.flares_ltx.clone());
            }
        }
        let want_dynamic = opts.dynamic.enabled && !self.dynamic_failed;
        // Leaving dynamic mode: restore baseline / hourly cycle / default sky.
        if self.dynamic_active && !want_dynamic {
            self.leave_dynamic(renderer, cvars, opts, hour);
        }
        if !active {
            if renderer.weather_visual() != WeatherVisualSettings::default() {
                renderer.set_weather_visual(WeatherVisualSettings::default());
                self.visual_updates += 1;
            }
            self.last_logged_transitions = u64::MAX;
            self.set_touched_idle();
            self.force_apply = false;
            return false;
        }
        self.touched = true;
        let force = self.force_apply || first || opts_changed || generation_changed;
        if want_dynamic {
            self.frame_dynamic(
                renderer,
                cvars,
                dt,
                opts,
                hour,
                hour_idx,
                hour_changed,
                opts_changed,
                generation_changed,
            );
        } else if self.cycle_secs > 0.0 {
            self.frame_cycle(renderer, opts, hour, hour_changed, force);
        } else {
            self.frame_static(renderer, opts, force);
        }
        true
    }

    fn set_touched_idle(&mut self) {
        self.touched = false;
        self.dynamic_active = false;
        self.prev_transitioning = false;
        self.profile_class.clear();
        self.last_fx_key.0 = f32::NAN;
        self.texture_key_valid = false;
    }
}
pub(crate) fn sky_tex_was_loaded(cache: &HashMap<String, Option<WorldTexture>>, name: &str) -> bool {
    cache.get(name).map_or(false, Option::is_some)
}
