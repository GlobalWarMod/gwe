//! Renderer synchronisation methods of the weather integration
//! (`WeatherRuntime` live in the parent `weather_app` module).

use gwe_core::SharedCVars;
use gwe_render::weather_dynamic::{DynamicWeather, WeatherDynamicConfig};
use gwe_render::{
    effective_profile, parse_flare_section, CloudProfiles, FlareSettings, RainSettings, Renderer,
    SkySettings, SkyTextures, Weather, WeatherDay, WorldTexture,
};

use super::math::*;
use super::sky_tex_was_loaded;
use super::{WeatherRuntime, WeatherRuntimeCvars, DYNAMIC_STATE_CVAR, STATE_SYNC_SECS};

impl WeatherRuntime {
    pub(super) fn clouds_enabled(renderer: &Renderer) -> bool {
        renderer.clouds().enabled
    }

    /// Seeds the texture-name key from the baseline weather at the startup
    /// hour (the textures `apply_sky_options` loaded at start-up).
    pub(super) fn seed_texture_key(&mut self, clouds_enabled: bool) {
        self.texture_key.0.clear();
        self.texture_key.1.clear();
        self.texture_key_valid = false;
        if let Some(day) = self.base_day.as_ref() {
            let mut s = empty_weather();
            if day_at_into(&mut s, day, self.startup_hour) {
                assign_str(&mut self.texture_key.0, &s.sky_texture);
                if clouds_enabled {
                    assign_str(&mut self.texture_key.1, &s.clouds_texture);
                }
                self.texture_key_valid = true;
            }
        }
    }

    pub(super) fn ensure_base(&mut self, weather_name: &str, clouds_enabled: bool) {
        if self.base_loaded && self.base_name == weather_name {
            return;
        }
        self.base_name = weather_name.to_owned();
        self.base_day = if weather_name.is_empty() {
            None
        } else {
            let day = load_weather_day(&self.root, weather_name);
            if day.is_none() {
                log::warn!("weather: cannot parse '{weather_name}' — baseline sky unchanged");
            }
            day
        };
        self.base_loaded = true;
        self.seed_texture_key(clouds_enabled);
        self.force_apply = true;
        self.profile_class.clear();
    }

    pub(super) fn load_flares(&mut self) {
        if self.flares_loaded {
            return;
        }
        self.flares_loaded = true;
        let path = std::path::Path::new(&self.root)
            .join("gamedata")
            .join("configs")
            .join("weathers")
            .join("flares.ltx");
        self.flares_ltx = std::fs::read_to_string(path).ok();
    }

    pub(super) fn flare_for(&mut self, section: &str) -> Option<FlareSettings> {
        let sec = section.trim();
        if sec.is_empty() {
            return None;
        }
        if let Some(cached) = self.flare_cache.get(sec) {
            return cached.clone();
        }
        self.load_flares();
        let parsed = self
            .flares_ltx
            .as_deref()
            .and_then(|text| parse_flare_section(text, sec));
        self.flare_cache.insert(sec.to_owned(), parsed.clone());
        parsed
    }

    pub(super) fn apply_fx(&mut self, renderer: &mut Renderer, weather: &Weather) {
        let bp = weather.bolt_period.max(0.0);
        let bd = weather.bolt_duration.max(0.0);
        let fp = weather.far_plane;
        let unchanged = self.last_fx_key.0.to_bits() == bp.to_bits()
            && self.last_fx_key.1.to_bits() == bd.to_bits()
            && self.last_fx_key.2.to_bits() == fp.to_bits()
            && self.last_fx_key.3 == weather.flares
            && self.last_fx_key.4 == weather.thunderbolt;
        if unchanged {
            return;
        }
        let flare = self.flare_for(&weather.flares);
        let mut fx = renderer.weather_fx();
        // Mode / lightning / flares switches and the parsed `thunderbolt.ltx`
        // settings stay as configured (`--weather-fx`, `r_lightning`,
        // `r_flares`); the weather-derived keys — including the `thunderbolt`
        // collection (plan 68 L1: empty / unknown disables lightning) — follow
        // the sampled weather through the shared helper.
        gwe_render::weather_fx::apply_weather_fx_keys(&mut fx, weather, None);
        fx.flare = flare;
        renderer.set_weather_fx(fx);
        self.last_fx_key = (
            weather.bolt_period,
            weather.bolt_duration,
            fp,
            weather.flares.clone(),
            weather.thunderbolt.clone(),
        );
    }

    /// Applies a sampled weather to the renderer's sky / rain / fog / water
    /// intensity through the existing setters (no file IO, no allocation).
    pub(super) fn apply_owned(&mut self, renderer: &mut Renderer, sample: &Weather) {
        let sky_enabled = renderer.sky().enabled;
        let rain_enabled = renderer.rain().enabled;
        let clouds_enabled = Self::clouds_enabled(renderer);
        let mut sky = sample.sky_settings();
        sky.enabled = sky_enabled;
        if !clouds_enabled {
            sky.clouds_alpha = 0.0;
        }
        renderer.set_sky(sky);
        let rain = RainSettings {
            enabled: rain_enabled,
            density: sample.rain_density,
            color: sample.rain_color,
            wind_velocity: sample.wind_velocity,
            wind_direction: sample.wind_direction,
        };
        renderer.set_rain(rain);
        let mut env = renderer.weather_base_env();
        sample.apply_to_environment(&mut env);
        renderer.set_environment(env);
        renderer.set_water_intensity(sample.water_intensity);
        self.samples_applied += 1;
    }

    /// Restores the default (no weather file) sky/rain/fog/textures after
    /// dynamic weather is switched off on a run started without `--weather`.
    pub(super) fn restore_default_baseline(&mut self, renderer: &mut Renderer) {
        let sky_enabled = renderer.sky().enabled;
        let rain_enabled = renderer.rain().enabled;
        renderer.set_authored_sky(false);
        renderer.set_sky(SkySettings {
            enabled: sky_enabled,
            ..SkySettings::default()
        });
        renderer.set_rain(RainSettings {
            enabled: rain_enabled,
            ..RainSettings::default()
        });
        let env = renderer.weather_base_env();
        renderer.set_environment(env);
        renderer.set_water_intensity(1.0);
        match renderer.set_sky_textures(SkyTextures::default()) {
            Ok(()) => {
                self.texture_key.0.clear();
                self.texture_key.1.clear();
                self.texture_key_valid = true;
                self.texture_reloads += 1;
            }
            Err(e) => log::warn!("weather: restoring default sky textures failed: {e}"),
        }
        let settings = renderer.clouds();
        let profile = effective_profile(&CloudProfiles::by_kind(gwe_render::CloudProfileKind::Clear), &settings);
        if renderer.cloud_profile().name != profile.name {
            renderer.set_clouds(settings, profile);
            self.cloud_profile_updates += 1;
        }
        self.profile_class.clear();
        let mut fx = renderer.weather_fx();
        fx.bolt_period = 0.0;
        fx.bolt_duration = 0.0;
        fx.thunderbolt_collection.clear();
        fx.far_plane = 350.0;
        fx.flare = None;
        renderer.set_weather_fx(fx);
        self.last_fx_key = (
            f32::NAN,
            f32::NAN,
            f32::NAN,
            String::new(),
            String::new(),
        );
        self.samples_applied += 1;
    }

    /// Resample automatic decks during a weather ramp. The sky and cloud
    /// textures still use their own key and reload only on a name change.
    fn sync_clouds_and_textures(&mut self, renderer: &mut Renderer, profile_dirty: bool, blend: f32) {
        renderer.set_authored_sky(super::authored_sky(&self.cur_buf));
        let settings = renderer.clouds();
        let fading = blend > 0.0 && settings.enabled && settings.mode == gwe_render::CloudMode::Auto;
        if fading || profile_dirty || self.profile_class.is_empty() {
            let profile = |w| effective_profile(&CloudProfiles::for_weather(w), &settings);
            let mut next = profile(&self.cur_buf);
            if fading {
                next = super::clouds::blend(next, profile(&self.tgt_buf), blend, settings);
            }
            if renderer.cloud_profile() != &next {
                if renderer.cloud_profile().name != next.name {
                    log::info!(
                        "weather: cloud profile '{}' -> '{}' ({} layer(s))",
                        renderer.cloud_profile().name, next.name, next.layers.len()
                    );
                }
                renderer.set_clouds(settings, next);
                self.cloud_profile_updates += 1;
            }
            assign_str(&mut self.profile_class, &self.cur_buf.name);
        }
        self.sync_sky_textures(renderer);
    }

    pub(super) fn sync_sky_textures(&mut self, renderer: &mut Renderer) {
        // An empty pair is a valid gradient-only weather. After an event
        // it must still unbind both atlases, even when both names are empty.
        if self.texture_key_valid
            && self.texture_key.0 == self.want_sky && self.texture_key.1 == self.want_clouds
        {
            return;
        }
        let sky_tex = self.cached_texture(true, &self.want_sky.clone());
        let clouds_tex = self.cached_texture(false, &self.want_clouds.clone());
        match renderer.set_sky_textures(SkyTextures {
            sky: sky_tex,
            clouds: clouds_tex,
        }) {
            Ok(()) => {
                self.texture_key_valid = true;
                assign_str(&mut self.texture_key.0, &self.want_sky.clone());
                assign_str(&mut self.texture_key.1, &self.want_clouds.clone());
                self.texture_reloads += 1;
                log::info!(
                    "weather: sky textures reloaded (sky '{}' {}, clouds '{}' {})",
                    self.want_sky,
                    if sky_tex_was_loaded(&self.sky_cache, &self.want_sky) { "cached" } else { "fallback" },
                    self.want_clouds,
                    if self.want_clouds.is_empty() { "off" } else { "loaded" }
                );
            }
            Err(e) => log::warn!("weather: sky texture reload failed: {e}"),
        }
    }

    pub(super) fn cached_texture(&mut self, sky: bool, name: &str) -> Option<WorldTexture> {
        if name.is_empty() {
            return None;
        }
        let cache = if sky {
            &mut self.sky_cache
        } else {
            &mut self.clouds_cache
        };
        if !cache.contains_key(name) {
            let loaded = if sky {
                load_sky_texture(&self.root, name)
            } else {
                load_clouds_texture(&self.root, name)
            };
            if loaded.is_none() {
                log::info!(
                    "weather: {} texture '{name}' unavailable — keeping the built-in fallback",
                    if sky { "sky" } else { "clouds" }
                );
            }
            cache.insert(name.to_owned(), loaded);
        }
        cache.get(name).and_then(|o| o.as_ref()).cloned()
    }


    /// Applies the pending one-shot load restore to the live machine, once.
    /// The load generation is marked accepted whether the state fits the
    /// machine or not (a rejected state is diagnosed, never retried). With no
    /// machine yet the pending event is kept until dynamic weather starts.
    pub(super) fn apply_pending_load(&mut self) -> bool {
        let Some((gen, text)) = self.pending_load.take() else {
            return false;
        };
        if self.dynamic.is_none() {
            self.pending_load = Some((gen, text));
            return false;
        }
        self.last_applied_load_gen = gen;
        let Some(state) = decode_dynamic_state(&text) else {
            log::warn!("weather dynamic: load state #{gen} is not a decodable state string; ignored");
            return false;
        };
        let Some(machine) = self.dynamic.as_mut() else {
            return false;
        };
        match machine.restore_state(&state) {
            Ok(()) => {
                assign_str(&mut self.last_state_string, &text);
                self.last_state_sync_time = machine.time();
                self.last_state_transitions = machine.transitions_started();
                self.last_logged_transitions = u64::MAX;
                self.prev_transitioning = false;
                self.force_apply = true;
                log::info!(
                    "weather dynamic: load state #{} restored ('{}' -> '{}', transition {}, {:.1} s, transitions {})",
                    gen,
                    machine.current_name(),
                    machine.target_name(),
                    machine.is_transitioning(),
                    machine.time(),
                    machine.transitions_started()
                );
                true
            }
            Err(e) => {
                log::warn!("weather dynamic: load state #{gen} ignored ({e})");
                false
            }
        }
    }

    pub(super) fn ensure_dynamic(&mut self, opts: &WeatherRuntimeCvars, opts_changed: bool) -> bool {
        // Seed change: fresh machine from the baseline class.
        if self.dynamic.is_some() && opts.dynamic.seed != self.dynamic_seed {
            self.dynamic = None;
            self.dynamic_failed = false;
        }
        if self.dynamic.is_none() && !self.dynamic_failed {
            match WeatherDynamicConfig::load_from_root(&self.root) {
                Ok(cfg) => {
                    let cfg = cfg.with_timings(opts.dynamic.hold_secs, opts.dynamic.blend_secs);
                    for w in cfg.warnings.iter().take(8) {
                        log::warn!("weather dynamic: {w}");
                    }
                    let initial = class_from_weather_name(&opts.weather_name);
                    let mut machine = DynamicWeather::new(cfg, initial, opts.dynamic.seed);
                    let known: Vec<String> = machine.weather_names().to_vec();
                    for name in &known {
                        self.ensure_class_day(name);
                    }
                    self.last_state_string.clear();
                    // Start-up restore: a one-shot load event recorded before
                    // this runtime existed (or the initial cvar snapshot of a
                    // `--load`) restores the saved state once; the published
                    // cvar string alone never re-triggers a restore.
                    let initial_state = match self.pending_load.take() {
                        Some(pending) => Some(pending),
                        None if !opts.state.is_empty() => {
                            Some((self.created_load_gen, opts.state.clone()))
                        }
                        None => None,
                    };
                    if let Some((gen, text)) = initial_state {
                        self.last_applied_load_gen = self.last_applied_load_gen.max(gen);
                        if let Some(state) = decode_dynamic_state(&text) {
                            match machine.restore_state(&state) {
                                Ok(()) => {
                                    assign_str(&mut self.last_state_string, &text);
                                    log::info!(
                                        "weather dynamic: restored state '{}' -> '{}' (transition {}, {:.1} s, transitions {})",
                                        machine.current_name(),
                                        machine.target_name(),
                                        machine.is_transitioning(),
                                        machine.time(),
                                        machine.transitions_started()
                                    );
                                }
                                Err(e) => log::warn!("weather dynamic: saved state ignored ({e})"),
                            }
                        }
                    }
                    log::info!(
                        "weather dynamic: seed {}, hold {:.1} s, blend {:.1} s, start class '{}' ({} class names)",
                        opts.dynamic.seed,
                        machine.hold_secs(),
                        machine.blend_secs(),
                        machine.current_name(),
                        known.len()
                    );
                    self.dynamic_seed = opts.dynamic.seed;
                    self.dynamic_timings = (opts.dynamic.hold_secs, opts.dynamic.blend_secs);
                    self.last_state_sync_time = machine.time();
                    self.last_state_transitions = machine.transitions_started();
                    self.last_logged_transitions = u64::MAX;
                    self.prev_transitioning = false;
                    self.dynamic = Some(machine);
                    return true;
                }
                Err(e) => {
                    log::warn!("weather dynamic disabled: {e}");
                    self.dynamic_failed = true;
                }
            }
        }
        // One-shot load restore event: applied once before the tick and
        // marked accepted (a repeated load of a byte-identical slot carries a
        // new generation and applies again).
        if self.apply_pending_load() {
            return true;
        }
        let Some(machine) = self.dynamic.as_mut() else {
            return false;
        };
        if (opts.dynamic.hold_secs - self.dynamic_timings.0).abs() > 1e-4
            || (opts.dynamic.blend_secs - self.dynamic_timings.1).abs() > 1e-4
        {
            machine.set_timings(opts.dynamic.hold_secs, opts.dynamic.blend_secs);
            self.dynamic_timings = (opts.dynamic.hold_secs, opts.dynamic.blend_secs);
        }
        // External command: `r_weather_dynamic_state` written from the console
        // / `--exec` shows up as a *new* weather cvar snapshot (`opts_changed`)
        // whose string differs from the last publication of the machine. The
        // machine's own publications keep `last_state_string` equal to the
        // cvar, so they never re-trigger a restore (plan 68 D1).
        if opts_changed && !opts.state.is_empty() && opts.state != self.last_state_string {
            if let Some(state) = decode_dynamic_state(&opts.state) {
                if machine.restore_state(&state).is_ok() {
                    assign_str(&mut self.last_state_string, &opts.state);
                    self.last_state_sync_time = machine.time();
                    self.last_state_transitions = machine.transitions_started();
                    self.last_logged_transitions = u64::MAX;
                    self.prev_transitioning = false;
                    self.force_apply = true;
                    log::info!(
                        "weather dynamic: state restored from {DYNAMIC_STATE_CVAR} ('{}' -> '{}')",
                        machine.current_name(),
                        machine.target_name()
                    );
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn ensure_class_day(&mut self, class: &str) -> bool {
        let key = class.trim().to_ascii_lowercase();
        if !self.class_days.contains_key(&key) {
            let day = load_class_day(&self.root, &key);
            if day.is_none() {
                log::warn!(
                    "weather dynamic: no weather file for class '{key}' — falling back to baseline '{}'",
                    self.base_name
                );
            }
            let loaded = day.map(|(_, d)| d);
            self.class_days.insert(key.clone(), loaded);
        }
        self.class_days.get(&key).map_or(false, Option::is_some)
    }

    /// Samples the dynamic machine's current/target class weather at `hour`
    /// into the persistent buffers; return the ramp only for a valid target.
    pub(super) fn sample_dynamic(&mut self, hour: f32) -> Option<f32> {
        let Some(machine) = self.dynamic.as_ref() else {
            return None;
        };
        let lookup = |class: &str| -> Option<&WeatherDay> {
            self.class_days
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(class))
                .and_then(|(_, v)| v.as_ref())
        };
        let base = self.base_day.as_ref();
        let cur_day = lookup(machine.current_name()).or(base);
        let Some(cur_day) = cur_day else {
            return None;
        };
        if !day_at_into(&mut self.cur_buf, cur_day, hour) {
            return None;
        }
        if !machine.is_transitioning() {
            copy_weather_into(&mut self.sample, &self.cur_buf);
            return Some(0.0);
        }
        let tgt_day = lookup(machine.target_name()).or(base);
        let Some(tgt_day) = tgt_day else {
            copy_weather_into(&mut self.sample, &self.cur_buf);
            return Some(0.0);
        };
        if !day_at_into(&mut self.tgt_buf, tgt_day, hour) {
            copy_weather_into(&mut self.sample, &self.cur_buf);
            return Some(0.0);
        }
        // Bit-identical to `DynamicWeather::sample` (`Weather::lerp` at the
        // smoothstep blend factor).
        let factor = machine.blend_factor();
        blend_weather_into(&mut self.sample, &self.cur_buf, &self.tgt_buf, factor);
        Some(factor)
    }

    pub(super) fn logs_transition(&mut self, hour: f32) {
        let Some(machine) = self.dynamic.as_ref() else {
            return;
        };
        let transitions_now = machine.transitions_started();
        if transitions_now > 0 && transitions_now != self.last_logged_transitions {
            log::info!(
                "weather dynamic: transition '{}' -> '{}' (blend {:.1} s, hour {:.1}, time {:.1} s)",
                machine.current_name(),
                machine.target_name(),
                machine.blend_secs(),
                hour,
                machine.time()
            );
            self.last_logged_transitions = transitions_now;
        }
    }

    /// Dynamic mode frame: update the machine on `dt`, sample the class
    /// weather files, blend, and push the result into the renderer.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn frame_dynamic(
        &mut self,
        renderer: &mut Renderer,
        cvars: &SharedCVars,
        dt: f32,
        opts: &WeatherRuntimeCvars,
        hour: f32,
        hour_idx: i32,
        hour_changed: bool,
        opts_changed: bool,
        generation_changed: bool,
    ) {
        let entering = !self.dynamic_active;
        let reconfigured = self.ensure_dynamic(opts, opts_changed);
        if entering {
            self.dynamic_active = true;
            if self.renderer_cycle_on {
                // The renderer's own hourly cycle would overwrite the dynamic
                // sample every frame; the runtime samples the hour itself.
                let base = renderer.weather_base_env();
                let sky = renderer.sky().enabled;
                let rain = renderer.rain().enabled;
                let clouds = Self::clouds_enabled(renderer);
                renderer.set_weather_cycle(None, 0.0, base, sky, clouds, rain);
                self.renderer_cycle_on = false;
            }
            self.force_apply = true;
            self.texture_key_valid = false;
            self.last_fx_key.0 = f32::NAN;
        }
        if generation_changed {
            if self.renderer_cycle_on {
                // `apply_sky_options` restarted the hourly cycle on the
                // baseline weather; dynamic mode owns the sky again.
                let base = renderer.weather_base_env();
                let sky = renderer.sky().enabled;
                let rain = renderer.rain().enabled;
                let clouds = Self::clouds_enabled(renderer);
                renderer.set_weather_cycle(None, 0.0, base, sky, clouds, rain);
                self.renderer_cycle_on = false;
            }
            self.force_apply = true;
            self.texture_key_valid = false;
            self.last_fx_key.0 = f32::NAN;
            self.profile_class.clear();
        }
        if opts_changed && !reconfigured {
            self.force_apply = true;
        }
        if self.dynamic.is_none() {
            return;
        }
        if dt.is_finite() && dt > 0.0 {
            if let Some(m) = self.dynamic.as_mut() {
                m.update(dt);
            }
        }
        self.logs_transition(hour);
        let (transition_active, class_changed, resample) = {
            let Some(machine) = self.dynamic.as_ref() else {
                return;
            };
            let transition_active = machine.is_transitioning();
            let class_changed = !machine.current_name().eq_ignore_ascii_case(&self.profile_class)
                || self.profile_class.is_empty();
            let resample = self.force_apply
                || entering
                || reconfigured
                || transition_active
                || self.prev_transitioning
                || hour_changed
                || self.cycle_secs > 0.0;
            (transition_active, class_changed, resample)
        };
        if resample {
            if let Some(factor) = self.sample_dynamic(hour) {
                self.sample_valid = true;
                let sampled = std::mem::replace(&mut self.sample, empty_weather());
                self.apply_owned(renderer, &sampled);
                self.sample = sampled;
                let fx_due = self.force_apply || class_changed || hour_changed || reconfigured;
                if fx_due {
                    let cur = std::mem::replace(&mut self.cur_buf, empty_weather());
                    self.apply_fx(renderer, &cur);
                    self.cur_buf = cur;
                }
                assign_str(&mut self.want_sky, &self.sample.sky_texture);
                self.want_clouds.clear();
                if Self::clouds_enabled(renderer) {
                    self.want_clouds.push_str(&self.sample.clouds_texture);
                }
                let blend = if opts.cloud_weather_blend { factor } else { 0.0 };
                // Restore an exact endpoint even if the target aliases the same class.
                self.sync_clouds_and_textures(
                    renderer, fx_due || (self.prev_transitioning && !transition_active), blend,
                );
                self.force_apply = false;
            }
        }
        self.prev_transitioning = transition_active;
        let _ = hour_idx;
        // Persist the machine state at most once per simulated second and on
        // every transition change (never per frame).
        if let Some(machine) = self.dynamic.as_ref() {
            let time_now = machine.time();
            let transitions = machine.transitions_started();
            let due = transitions != self.last_state_transitions
                || (time_now - self.last_state_sync_time).abs() >= STATE_SYNC_SECS;
            if due {
                let state_text = encode_dynamic_state(&machine.state());
                if state_text != self.last_state_string {
                    if let Err(e) = crate::cvars_app::lock(cvars).set(DYNAMIC_STATE_CVAR, &state_text) {
                        log::warn!("weather dynamic: cannot store state: {e}");
                    } else {
                        assign_str(&mut self.last_state_string, &state_text);
                    }
                }
                self.last_state_sync_time = time_now;
                self.last_state_transitions = transitions;
            }
        }
    }

    /// Leaves dynamic mode: restores the hourly cycle (when configured) or
    /// the baseline weather sample / default procedural sky.
    pub(super) fn leave_dynamic(&mut self, renderer: &mut Renderer, cvars: &SharedCVars, opts: &WeatherRuntimeCvars, hour: f32) {
        self.sync_state(cvars);
        self.dynamic_active = false;
        self.restore_weather(renderer, opts);
        let _ = hour;
    }

    pub(super) fn restore_weather(&mut self, renderer: &mut Renderer, opts: &WeatherRuntimeCvars) {
        self.prev_transitioning = false;
        self.profile_class.clear();
        self.last_fx_key.0 = f32::NAN;
        self.force_apply = true;
        let clouds_enabled = Self::clouds_enabled(renderer);
        self.ensure_base(&opts.weather_name, clouds_enabled);
        // ensure_base can seed the key from the startup weather. We still
        // have the event or dynamic cube resident until the next upload.
        self.texture_key_valid = false;
        if self.cycle_secs > 0.0 && self.base_day.is_some() {
            let base = renderer.weather_base_env();
            let sky = renderer.sky().enabled;
            let rain = renderer.rain().enabled;
            let day = self.base_day.clone();
            renderer.set_weather_cycle(day, self.cycle_secs, base, sky, clouds_enabled, rain);
            self.load_flares();
            renderer.set_weather_cycle_flares(self.flares_ltx.clone());
            self.renderer_cycle_on = true;
            log::info!("weather dynamic: off — renderer hourly cycle restored");
        } else if self.base_day.is_some() {
            let hour = opts.weather_hour as f32;
            let built = {
                let day = self.base_day.as_ref().unwrap();
                day_at_into(&mut self.sample, day, hour)
            };
            if built {
                self.sample_valid = true;
                let sampled = std::mem::replace(&mut self.sample, empty_weather());
                self.apply_owned(renderer, &sampled);
                self.sample = sampled;
                copy_weather_into(&mut self.cur_buf, &self.sample);
                let cur = std::mem::replace(&mut self.cur_buf, empty_weather());
                self.apply_fx(renderer, &cur);
                self.cur_buf = cur;
                assign_str(&mut self.want_sky, &self.sample.sky_texture);
                self.want_clouds.clear();
                if clouds_enabled {
                    self.want_clouds.push_str(&self.sample.clouds_texture);
                }
                self.sync_clouds_and_textures(renderer, true, 0.0);
            }
            log::info!("weather dynamic: off — baseline weather '{}' at hour {} restored", opts.weather_name, opts.weather_hour);
        } else {
            self.restore_default_baseline(renderer);
            log::info!("weather dynamic: off — default sky restored");
        }
    }

    /// Hourly-cycle mode (`--weather-cycle`, dynamic off): the renderer
    /// resamples sky/rain/fog/fx each frame; the runtime reloads sky/cloud
    /// textures and the cloud profile at hour boundaries and derives visuals.
    pub(super) fn frame_cycle(
        &mut self,
        renderer: &mut Renderer,
        hour: f32,
        hour_changed: bool,
        force: bool,
    ) {
        let calendar = self.climate.hour().is_some();
        if calendar && self.renderer_cycle_on {
            // The calendar owns the hour even when the animation clock is frozen.
            renderer.set_weather_cycle(None, 0.0, renderer.weather_base_env(),
                renderer.sky().enabled, Self::clouds_enabled(renderer), renderer.rain().enabled);
            self.renderer_cycle_on = false;
        }
        if !calendar && !self.renderer_cycle_on {
            if let Some(day) = self.base_day.clone() {
                let base = renderer.weather_base_env();
                let sky = renderer.sky().enabled;
                let rain = renderer.rain().enabled;
                let clouds = Self::clouds_enabled(renderer);
                renderer.set_weather_cycle(Some(day), self.cycle_secs, base, sky, clouds, rain);
                self.load_flares();
                renderer.set_weather_cycle_flares(self.flares_ltx.clone());
                self.renderer_cycle_on = true;
                self.force_apply = true;
            }
        }
        let refresh = hour_changed || force || !self.sample_valid || self.profile_class.is_empty();
        if refresh || (calendar && self.calendar_sample_hour != Some(hour)) {
            let built = match self.base_day.as_ref() {
                Some(day) => day_at_into(&mut self.sample, day, hour),
                None => false,
            };
            self.sample_valid = built;
            if built {
                if calendar {
                    self.calendar_sample_hour = Some(hour);
                    let sampled = std::mem::replace(&mut self.sample, empty_weather());
                    self.apply_owned(renderer, &sampled);
                    self.apply_fx(renderer, &sampled);
                    self.sample = sampled;
                    if !refresh { return; }
                }
                copy_weather_into(&mut self.cur_buf, &self.sample);
                assign_str(&mut self.want_sky, &self.sample.sky_texture);
                self.want_clouds.clear();
                if Self::clouds_enabled(renderer) {
                    self.want_clouds.push_str(&self.sample.clouds_texture);
                }
                let profile_dirty = force || hour_changed || self.profile_class.is_empty();
                self.sync_clouds_and_textures(renderer, profile_dirty, 0.0);
                self.force_apply = false;
            }
        }
    }

    /// Static baseline (no dynamic, no hourly cycle): only derives the
    /// weather visuals from the baseline weather when enabled; the renderer
    /// baseline itself is maintained by `apply_sky_options`.
    pub(super) fn frame_static(&mut self, opts: &WeatherRuntimeCvars, force: bool) {
        if force || !self.sample_valid {
            let built = match self.base_day.as_ref() {
                Some(day) => day_at_into(&mut self.sample, day, opts.weather_hour as f32),
                None => false,
            };
            self.sample_valid = built;
            if built {
                copy_weather_into(&mut self.cur_buf, &self.sample);
            }
        }
        self.force_apply = false;
    }

}
