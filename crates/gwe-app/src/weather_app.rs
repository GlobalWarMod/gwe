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
//!   `rain_density` with accumulation and drying when `r_weather_wet < 0`,
//!   rain layers, wind gusts) and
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use gwe_core::{CVars, SharedCVars};
use gwe_render::weather_dynamic::DynamicWeather;
use gwe_render::{
    FlareSettings, Renderer, Weather, WeatherDay, WeatherVisualSettings, WorldTexture,
};

#[path = "weather_clouds.rs"]
mod clouds;
#[path = "weather_effect.rs"]
mod effect;
pub(crate) use effect::authored_sky;
#[path = "weather_app_math.rs"]
pub(crate) mod math;
#[path = "weather_app_ops.rs"]
mod ops;

use math::{
    assign_str, empty_weather, encode_dynamic_state, load_weather_day, visual_settings_from,
};
/// Cvar holding the serialized dynamic-weather machine state (saved in the
/// `Weather/Time` save section, never archived to `gwe_settings.ltx`).
pub(crate) fn parse_puddles(text: &str) -> Option<(f32, f32)> {
    let (a, b) = text.strip_prefix("v1:")?.split_once(':')?;
    let unit = |s: &str| {
        let v = f32::from_bits(u32::from_str_radix(s, 16).ok()?);
        (s.len() == 8 && (0.0..=1.0).contains(&v)).then_some(v)
    };
    Some((unit(a)?, unit(b)?))
}

pub const DYNAMIC_STATE_CVAR: &str = "r_weather_dynamic_state";
/// Machine state is written back to the cvar at most once per this many
/// simulated seconds (and immediately on every transition change).
pub const STATE_SYNC_SECS: f64 = 1.0;
/// Monotonic counter of committed load restores (plan 68 D1): every load
/// that carries a saved dynamic-weather state publishes a new generation.
/// The saved state string is a *one-shot command* keyed by this generation;
/// it is never re-derived from the cvar snapshot (the cvar string itself is
/// only the diagnostic / compatibility publication of the machine).
static LOAD_EVENT_GEN: AtomicU64 = AtomicU64::new(0);
/// Pending one-shot load restores keyed by the shared cvar registry identity
/// (`Arc` pointer): `(generation, saved state string)`. Bounded to the most
/// recent [`MAX_PENDING_LOADS`] registries.
static LOAD_EVENTS: OnceLock<Mutex<HashMap<usize, (u64, String)>>> = OnceLock::new();
const MAX_PENDING_LOADS: usize = 16;
fn registry_key(cvars: &SharedCVars) -> usize {
    std::sync::Arc::as_ptr(cvars) as usize
}
/// Records a committed load's saved dynamic-weather state as a one-shot
/// restore event (plan 68 D1). Called by `save_app::load` after the
/// `Weather/Time` cvars were written; the world owner ([`WeatherRuntime`])
/// applies it once before its next tick and marks the generation accepted.
/// A repeated load of the same slot (even with a byte-identical state
/// string) gets a new generation and is applied again.
pub(crate) fn note_load_state(cvars: &SharedCVars, state: &str) {
    // Static weather and pre-climate saves still need to replace the snow
    // layer. Publish the generation while holding the map lock so that a
    // concurrent frame cannot acknowledge it before its entry is installed.
    let events = LOAD_EVENTS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = events.lock().unwrap_or_else(|poison| poison.into_inner());
    let gen = LOAD_EVENT_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let key = registry_key(cvars);
    if map.len() >= MAX_PENDING_LOADS && !map.contains_key(&key) {
        if let Some(oldest) = map
            .iter()
            .min_by_key(|(_, (entry_gen, _))| *entry_gen)
            .map(|(k, _)| *k)
        {
            map.remove(&oldest);
        }
    }
    map.insert(key, (gen, state.to_owned()));
}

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
    pub climate: crate::climate::ClimateSettings,
    pub visual: WeatherVisualOpts,
    pub dynamic: WeatherDynamicOpts,
    pub cloud_weather_blend: bool,
    /// `r_weather` (empty = default procedural sky baseline).
    pub weather_name: String,
    pub effect: String,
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
            climate: crate::climate::ClimateSettings::read(registry),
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
            cloud_weather_blend: b("r_cloud_weather_blend", true),
            dynamic: WeatherDynamicOpts {
                enabled: b("r_weather_dynamic", false),
                seed: registry.get_i32("r_weather_dynamic_seed").unwrap_or(1).max(0) as u64,
                hold_secs: f("r_weather_dynamic_hold", gwe_render::DEFAULT_HOLD_SECS),
                blend_secs: f("r_weather_dynamic_blend", gwe_render::DEFAULT_BLEND_SECS),
            },
            effect: registry.get("r_weather_effect").unwrap_or("off").to_owned(),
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
    pub climate: crate::climate::ClimateRuntime,
    effect: effect::Playback,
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
    calendar_sample_hour: Option<f32>,
    surface_wetness: Option<f32>,
    puddle_snapshot: Option<(f32, f32)>,
    puddle_load: bool,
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
    last_fx_key: (f32, f32, f32, String, String),
    profile_class: String,
    force_apply: bool,
    touched: bool,
    prev_transitioning: bool,
    // Dynamic state sync to `r_weather_dynamic_state`.
    last_state_sync_time: f64,
    last_state_transitions: u64,
    last_state_string: String,
    last_logged_transitions: u64,
    // One-shot load restores (plan 68 D1): the saved state string is an
    // input command keyed by a load generation, never a trigger derived from
    // the `r_weather_dynamic_state` cvar publication.
    created_load_gen: u64,
    seen_load_gen: u64,
    last_applied_load_gen: u64,
    pending_load: Option<(u64, String)>,
    // Dynamic weather publication + apply (plan 68 D1).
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
    pub(crate) fn invalidate_gpu(&mut self) {
        self.last_opts_rev = u64::MAX;
        self.last_generation = u64::MAX;
        self.last_hour_idx = -1;
        self.last_fx_key = (f32::NAN, 0., 0., String::new(), String::new());
    }

    pub fn new(cfg: &crate::Config) -> Self {
        let cycle_secs = if cfg.weather_cycle.is_finite() {
            cfg.weather_cycle.max(0.0)
        } else {
            0.0
        };
        let created_load_gen = LOAD_EVENT_GEN.load(Ordering::Acquire);
        let mut rt = Self {
            climate: Default::default(),
            effect: Default::default(),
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
            calendar_sample_hour: None,
            surface_wetness: None,
            puddle_snapshot: None,
            puddle_load: true,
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
            last_fx_key: (f32::NAN, f32::NAN, f32::NAN, String::new(), String::new()),
            profile_class: String::new(),
            force_apply: false,
            touched: false,
            prev_transitioning: false,
            last_state_sync_time: 0.0,
            last_state_transitions: u64::MAX,
            last_state_string: String::new(),
            last_logged_transitions: u64::MAX,
            created_load_gen,
            seen_load_gen: created_load_gen,
            last_applied_load_gen: created_load_gen,
            pending_load: None,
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

    /// Test hook: applies the weather-derived FX keys (`bolt_period`,
    /// `bolt_duration`, `thunderbolt` collection, `far_plane`, flare) of one
    /// sampled weather through the runtime's cached `apply_fx` path.
    #[cfg(test)]
    pub(crate) fn apply_fx_for_test(&mut self, renderer: &mut Renderer, weather: &Weather) {
        self.apply_fx(renderer, weather);
    }

    fn set_visuals(&mut self, renderer: &mut Renderer, opts: &WeatherVisualOpts, dt: f32) {
        let sample = self.sample_valid.then_some(&self.sample);
        let mut visual = visual_settings_from(opts, sample);
        let liquid = self.climate.finish(renderer);
        if opts.enabled && opts.wet < 0.0 {
            visual.wetness *= liquid;
            if self.surface_wetness.is_none() {
                renderer.advance_rain_puddles(None, 0.0);
            }
            if let Some((film, level)) = self.puddle_snapshot.take() {
                if self.surface_wetness.is_none() {
                    renderer.restore_puddle_level(level);
                    self.surface_wetness = Some(film);
                }
            }
            let puddles = renderer.advance_rain_puddles(Some(visual.wetness), dt);
            let previous = self.surface_wetness.unwrap_or(visual.wetness);
            let elapsed = if visual.wetness < previous {
                dt * renderer.surface_drying_rate()
            } else {
                dt
            };
            let wetness = math::advance_surface_wetness(previous, visual.wetness, elapsed);
            self.surface_wetness = Some(wetness);
            self.puddle_snapshot = Some((wetness, puddles));
            // Avoid rewriting the renderer settings for sub-visible changes.
            // Keep the material wet path active while slow puddles outlast the film.
            visual.wetness = (wetness.max(0.08 * puddles) * 255.0).round() / 255.0;
        } else {
            renderer.advance_rain_puddles(None, 0.0);
            self.puddle_snapshot = None;
            self.surface_wetness = None;
        }
        if renderer.weather_visual() != visual {
            renderer.set_weather_visual(visual);
            self.visual_updates += 1;
        }
    }

    /// Writes the current dynamic machine state into `r_weather_dynamic_state`
    /// immediately (used on clean exit before `--save` and before explicit
    /// saves so the `Weather/Time` section carries the state of the completed
    /// tick). The cvar string is the diagnostic / compatibility publication of
    /// the machine, not a restore command.
    pub fn sync_state(&mut self, cvars: &SharedCVars) {
        // A load committed after the last frame: restore it first so a save
        // in the same tick captures the loaded state.
        self.consume_pending_load(cvars);
        if !self.puddle_load {
            let state = self.puddle_snapshot.map(|(film, volume)|
                format!("v1:{:08x}:{:08x}", film.to_bits(), volume.to_bits())).unwrap_or_default();
            let _ = crate::cvars_app::lock(cvars).set("r_puddle_state", &state);
        }
        self.climate.sync(cvars);
        let _ = self.apply_pending_load();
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

    pub fn prepare_local_ice(&mut self, cvars: &SharedCVars, underground: bool) {
        self.consume_pending_load(cvars);
        self.climate.prime_ice(cvars, underground);
    }

    /// Collects a one-shot load restore published by `save_app::load` for this
    /// runtime's cvar registry since the last frame. Loads that happened
    /// before this runtime was created are covered by the initial cvar
    /// snapshot (`opts.state`) instead, so an older generation never leaks
    /// into a fresh world (plan 68 D1).
    fn consume_pending_load(&mut self, cvars: &SharedCVars) {
        let gen = LOAD_EVENT_GEN.load(Ordering::Acquire);
        if gen == self.seen_load_gen {
            return;
        }
        self.seen_load_gen = gen;
        let events = LOAD_EVENTS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut map = events.lock().unwrap_or_else(|poison| poison.into_inner());
        if let Some((entry_gen, state)) = map.remove(&registry_key(cvars)) {
            drop(map);
            if entry_gen > self.created_load_gen && entry_gen > self.last_applied_load_gen {
                self.puddle_load = true;
                self.climate.load(cvars, true);
                self.pending_load = (!state.is_empty()).then_some((entry_gen, state));
                self.surface_wetness = None;
            }
        }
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
        let _z = gwe_profiler::zone!("weather/frame");
        if opts.climate.enabled || self.climate.hour().is_some() {
            self.consume_pending_load(cvars);
            self.climate.load(cvars, false);
        }
        let leaving = self.climate.begin(renderer, opts, dt, self.cycle_secs);
        let calendar_hour = self.climate.hour();
        if leaving {
            self.surface_wetness = None;
            if !self.dynamic_active {
                self.restore_weather(renderer, opts);
            }
        }
        if calendar_hour.is_none() {
            if self.cycle_secs > 0.0 {
                renderer.set_sky_hour(t / self.cycle_secs * 24.0);
            } else if leaving || self.last_opts_rev != opts_rev || self.last_generation != generation {
                renderer.set_sky_hour(opts.weather_hour as f32);
            }
        }
        if self.play_effect(renderer, opts, t, dt, generation) {
            return true;
        }
        // Default off: visual off, dynamic off and no hourly cycle — a few
        // boolean checks, no file / cvar / renderer work at all.
        if !self.touched
            && calendar_hour.is_none()
            && !opts.visual.enabled
            && !opts.dynamic.enabled
            && self.cycle_secs <= 0.0
        {
            self.last_opts_rev = opts_rev;
            self.last_generation = generation;
            return false;
        }
        // One-shot load restores recorded by `save_app::load` since the last
        // frame (default-off runs returned above: no cost there).
        self.consume_pending_load(cvars);
        let first = !self.touched;
        let opts_changed = opts_rev != self.last_opts_rev;
        let generation_changed = generation != self.last_generation;
        self.last_opts_rev = opts_rev;
        self.last_generation = generation;
        let active = calendar_hour.is_some() || opts.visual.enabled || opts.dynamic.enabled || self.cycle_secs > 0.0;
        // Hour of day: advanced by the animation clock in hourly-cycle mode
        // (same formula as the renderer's cycle), otherwise `--weather-hour`.
        let hour = if let Some(hour) = calendar_hour {
            hour
        } else if self.cycle_secs > 0.0 {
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
            renderer.advance_rain_puddles(None, 0.0);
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
        } else if calendar_hour.is_some() || self.cycle_secs > 0.0 {
            self.frame_cycle(renderer, hour, hour_changed, force);
        } else {
            self.frame_static(opts, force);
        }
        if self.puddle_load {
            let reg = crate::cvars_app::lock(cvars);
            self.puddle_snapshot = if reg.get_bool("r_puddle_save").unwrap_or(false) {
                reg.get("r_puddle_state").and_then(parse_puddles)
            } else { None };
            self.puddle_load = false;
        }
        self.set_visuals(renderer, &opts.visual, dt);
        true
    }

    fn set_touched_idle(&mut self) {
        self.touched = false;
        self.puddle_snapshot = None;
        self.surface_wetness = None;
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
