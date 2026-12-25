//! Runtime application of the cvars (plan 40 §3): every frame the app calls
//! [`RuntimeCvars::apply`], which is a single mutex lock + `revision()`
//! compare (a few ns) when nothing changed. On a revision bump the changed
//! names are classified ([`classify_change`]) and applied through the
//! existing subsystem setters:
//!
//! * renderer: exposure / tone mapping (`set_tonemap`), shadows (`set_shadows`),
//!   deferred-lite (`set_deferred`), water (`set_water` / `set_water_mode`),
//!   sky / rain / weather / clouds (`apply_sky_options`, which reloads the
//!   weather file and the cloud overrides);
//! * details: radius / scale live (`DetailsSystem::apply_live_options`);
//! * culler: portal culling (`CullContext::set_portal_culling`);
//! * profiler mode (`gwe_profiler::set_mode`);
//! * app state: frozen time `r_fixed_time` and `r_view_far` (read by the frame
//!   loops from [`RuntimeCvars::fixed_time`] / [`RuntimeCvars::view_far`]);
//! * console / overlay: `con_*`, `r_showfps` (polled by their own modules).
//!
//! Settings that cannot change at runtime log ONE warning
//! `"<cvar> requires restart (stored value <v>)"` and keep the stored value
//! (hdr pipelines, vsync after the surface is configured, cull mode, shader
//! sources, sound device, simulation size, UI modules, detail density/height).

use std::collections::HashSet;

use gwe_render::{Renderer, ShadowSettings, TonemapSettings};

use super::cvars_app;
use super::{cull, details, weather_app, Config};

/// What a changed cvar does at runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    /// Exposure / tone mapping (`r_exposure`, `r_tonemap`).
    Tonemap,
    /// Cascaded shadow maps and their tuning (`r_shadow*`).
    Shadows,
    /// Deferred-lite pipeline (`r_deferred`).
    Deferred,
    /// Sky / rain / weather / clouds (`r_sky`, `r_rain`, `r_weather*`, `r_cloud*`).
    Weather,
    /// Weather visual v2 settings (`r_weather_visual`, `r_weather_fog*`,
    /// `r_weather_wet`, `r_weather_rain_layers`, `r_weather_gust*`).
    WeatherVisual,
    /// Dynamic weather settings (`r_weather_dynamic*`).
    WeatherDynamic,
    /// Water branch on/off (`r_water`).
    Water,
    /// Water shader mode (`r_water_mode`).
    WaterMode,
    /// Frozen clock (`r_fixed_time`).
    FixedTime,
    /// Far plane override (`r_view_far`).
    ViewFar,
    /// Detail objects (`r_detail*`).
    Details,
    /// Portal culling (`r_portal_cull`).
    PortalCull,
    /// Profiler mode (`r_profile`).
    Profile,
    /// Applied by the console / statistics overlay (`con_*`, `r_showfps`).
    Console,
    /// Stored but needs a restart (warned once).
    Restart,
    /// Not applied by the runtime layer (input, network, ...).
    Ignored,
}

/// Classifies a cvar change for the runtime layer.
pub fn classify_change(name: &str) -> ChangeKind {
    match name {
        "r_exposure" | "r_tonemap" => ChangeKind::Tonemap,
        "r_shadows" | "r_shadow_res" | "r_shadow_cascades" | "r_shadow_distance"
        | "r_shadow_pcf" => ChangeKind::Shadows,
        "r_deferred" => ChangeKind::Deferred,
        "r_sky" | "r_rain" | "r_weather" | "r_weather_hour" | "r_clouds" | "r_clouds_mode"
        | "r_cloud_density" | "r_cloud_opacity" | "r_cloud_shadow"
        | "r_cloud_shadow_strength" | "r_cloud_speed" | "r_cloud_scale"
        | "r_clouds_quality" | "r_weather_fx" | "r_lightning" | "r_flares" => ChangeKind::Weather,
        "r_weather_visual" | "r_weather_fog" | "r_weather_fog_density"
        | "r_weather_fog_falloff" | "r_weather_fog_base" | "r_weather_fog_top"
        | "r_weather_wet" | "r_weather_rain_layers" | "r_weather_gust"
        | "r_weather_gust_period" => ChangeKind::WeatherVisual,
        "r_weather_dynamic" | "r_weather_dynamic_seed" | "r_weather_dynamic_hold"
        | "r_weather_dynamic_blend" | "r_weather_dynamic_state" => ChangeKind::WeatherDynamic,
        "r_water" => ChangeKind::Water,
        "r_water_mode" => ChangeKind::WaterMode,
        "r_fixed_time" => ChangeKind::FixedTime,
        "r_view_far" => ChangeKind::ViewFar,
        "r_detail_radius" | "r_detail_scale" | "r_details" | "r_detail_density"
        | "r_detail_height" => ChangeKind::Details,
        "r_portal_cull" => ChangeKind::PortalCull,
        "r_profile" => ChangeKind::Profile,
        "con_open" | "con_height" | "con_font_scale" | "r_showfps" => ChangeKind::Console,
        "r_vsync" | "r_hdr" | "r_pbr" | "r_statics" | "r_cull" | "r_cull_stats"
        | "r_cull_budget" | "r_draw_colliders" | "r_shader_cache" | "r_shader_dir"
        | "r_sync_shaders" | "r_preset" | "r_rspec" | "in_sensitivity" | "snd_enabled"
        | "snd_volume" | "g_play" | "g_sim" | "g_sim_agents" | "g_sim_render"
        | "g_sim_distance" | "g_sim_combat" | "g_npcs" | "g_test_scene" | "ui_xray"
        | "ui_lua" | "ui_lua_screen" | "ui_lang" | "ui_hud" | "ui_hud_inventory" => {
            ChangeKind::Restart
        }
        _ => ChangeKind::Ignored,
    }
}

/// Runtime cvar state of the application: the applied revision, the value
/// snapshot and the app-level values the frame loops read every frame.
#[derive(Clone, Debug)]
pub struct RuntimeCvars {
    revision: u64,
    values: Vec<(String, String)>,
    warned: HashSet<String>,
    /// Frozen animation clock (`r_fixed_time`; `None` = off).
    pub fixed_time: Option<f32>,
    /// Far plane override for every view (`r_view_far`; `None` = camera own).
    pub view_far: Option<f32>,
    /// Autosave interval in seconds (`save_autosave`; `0` = off).
    pub autosave_secs: f32,
    /// Weather integration snapshot (visual + dynamic + weather name/hour +
    /// saved machine state); rebuilt only when a weather cvar changes.
    pub weather_opts: weather_app::WeatherRuntimeCvars,
    /// Revision bumped when `weather_opts` was rebuilt (the weather runtime
    /// compares it per frame instead of locking the registry).
    pub weather_opts_rev: u64,
    /// Bumped whenever `apply_sky_options` re-applied the baseline weather
    /// (weather / sky / cloud / FX cvars changed).
    pub weather_generation: u64,
    /// Number of cvar changes applied at runtime (diagnostics).
    pub applied_changes: u64,
}

impl RuntimeCvars {
    /// Snapshots the current registry state as the already-applied baseline
    /// (the start-up configuration came from the same values).
    pub fn new(registry: &gwe_core::SharedCVars) -> Self {
        let (revision, values, fixed_time, view_far, autosave_secs, weather_opts) = {
            let reg = cvars_app::lock(registry);
            (
                reg.revision(),
                snapshot(&reg),
                cvars_app::fixed_time_from_cvars(&reg),
                cvars_app::view_far_from_cvars(&reg),
                cvars_app::autosave_secs_from_cvars(&reg),
                cvars_app::weather_from_cvars(&reg),
            )
        };
        Self {
            revision,
            values,
            warned: HashSet::new(),
            fixed_time,
            view_far,
            autosave_secs,
            weather_opts,
            weather_opts_rev: 0,
            weather_generation: 0,
            applied_changes: 0,
        }
    }

    /// Snapshot of the values last seen (tests / diagnostics).
    pub fn value(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// Applies every cvar changed since the previous call to the live
    /// subsystems. Returns `true` when something was applied. One mutex lock +
    /// revision compare per call when nothing changed.
    pub fn apply(
        &mut self,
        registry: &gwe_core::SharedCVars,
        renderer: &mut Renderer,
        mut details: Option<&mut details::DetailsSystem>,
        mut cull: Option<&mut cull::CullContext>,
        cfg: &Config,
    ) -> bool {
        let (revision, current, autosave_secs) = {
            let reg = cvars_app::lock(registry);
            (
                reg.revision(),
                snapshot(&reg),
                cvars_app::autosave_secs_from_cvars(&reg),
            )
        };
        if revision == self.revision {
            return false;
        }
        self.revision = revision;
        self.autosave_secs = autosave_secs;
        let mut changed: Vec<(String, String)> = current
            .iter()
            .filter(|(name, value)| self.value(name) != Some(value.as_str()))
            .cloned()
            .collect();
        self.values = current;
        if changed.is_empty() {
            return false;
        }
        changed.sort();
        let mut tonemap = false;
        let mut shadows = false;
        let mut deferred = false;
        let mut weather = false;
        let mut weather_visual = false;
        let mut weather_dynamic = false;
        let mut water = false;
        let mut water_mode = false;
        let mut detail_live = false;
        let mut portal = false;
        let mut profile = false;
        for (name, value) in &changed {
            match classify_change(name) {
                ChangeKind::Tonemap => tonemap = true,
                ChangeKind::Shadows => shadows = true,
                ChangeKind::Deferred => deferred = true,
                ChangeKind::Weather => weather = true,
                ChangeKind::WeatherVisual => weather_visual = true,
                ChangeKind::WeatherDynamic => weather_dynamic = true,
                ChangeKind::Water => water = true,
                ChangeKind::WaterMode => water_mode = true,
                ChangeKind::Details => detail_live = true,
                ChangeKind::PortalCull => portal = true,
                ChangeKind::Profile => profile = true,
                ChangeKind::FixedTime | ChangeKind::ViewFar => {}
                ChangeKind::Console => {}
                ChangeKind::Restart => {
                    if self.warned.insert(name.clone()) {
                        log::warn!("{name} requires restart (stored value {value})");
                    }
                }
                ChangeKind::Ignored => {}
            }
        }
        // Refresh the app-level values from the registry.
        {
            let reg = cvars_app::lock(registry);
            self.fixed_time = cvars_app::fixed_time_from_cvars(&reg);
            self.view_far = cvars_app::view_far_from_cvars(&reg);
            if weather || weather_visual || weather_dynamic {
                self.weather_opts = cvars_app::weather_from_cvars(&reg);
                self.weather_opts_rev = self.weather_opts_rev.wrapping_add(1);
            }
            if weather {
                self.weather_generation = self.weather_generation.wrapping_add(1);
            }
            if tonemap {
                let settings = TonemapSettings {
                    exposure: reg.get_f32("r_exposure").unwrap_or(1.0),
                    mode: cvars_app::tonemap_from_cvar(reg.get_enum("r_tonemap").unwrap_or("none")),
                };
                renderer.set_tonemap(settings);
                log::info!(
                    "cvars: tonemap {} exposure {:.2}",
                    reg.get_enum("r_tonemap").unwrap_or("none"),
                    settings.exposure
                );
            }
            if shadows {
                let mut s: ShadowSettings = renderer.shadows();
                s.enabled = reg.get_bool("r_shadows").unwrap_or(false);
                s.resolution = reg.get_i32("r_shadow_res").unwrap_or(2048).clamp(256, 8192) as u32;
                s.cascades = reg
                    .get_i32("r_shadow_cascades")
                    .unwrap_or(2)
                    .clamp(1, gwe_render::MAX_SHADOW_CASCADES as i32)
                    as u32;
                s.max_distance = reg.get_f32("r_shadow_distance").unwrap_or(120.0);
                s.pcf_radius = reg.get_i32("r_shadow_pcf").unwrap_or(1).clamp(0, 2) as u32;
                renderer.set_shadows(s);
                log::info!(
                    "cvars: shadows {} ({} px x {} cascades, {:.0} m, pcf {})",
                    if s.enabled { "on" } else { "off" },
                    s.resolution,
                    s.cascades,
                    s.max_distance,
                    s.pcf_radius
                );
            }
            if water {
                let on = reg.get_bool("r_water").unwrap_or(true);
                renderer.set_water(on);
                log::info!("cvars: water {}", if on { "on" } else { "off" });
            }
            if water_mode {
                let mode =
                    cvars_app::water_mode_from_cvar(reg.get_enum("r_water_mode").unwrap_or("xray"));
                match renderer.set_water_mode(mode) {
                    Ok(()) => log::info!("cvars: water mode {}", mode.as_str()),
                    Err(e) => log::warn!(
                        "cvars: water mode {} failed, keeping {}: {e}",
                        mode.as_str(),
                        renderer.water_mode().as_str()
                    ),
                }
            }
            if detail_live {
                let opts = details::DetailsOptions {
                    radius: reg.get_f32("r_detail_radius").unwrap_or(details::DEFAULT_RADIUS),
                    density: reg
                        .get_f32("r_detail_density")
                        .unwrap_or(gwe_assets_xray::details::DEFAULT_DETAIL_DENSITY),
                    scale: reg.get_f32("r_detail_scale").unwrap_or(details::DEFAULT_SCALE),
                    height: reg.get_f32("r_detail_height").unwrap_or(details::DEFAULT_HEIGHT),
                };
                if let Some(d) = details.as_deref_mut() {
                    if d.apply_live_options(opts) && self.warned.insert("r_detail_density".to_owned())
                    {
                        log::warn!(
                            "r_detail_density / r_detail_height require restart (decompressed grid unchanged)"
                        );
                    }
                    log::info!(
                        "cvars: details radius {:.0} m, scale {:.2}",
                        opts.radius,
                        opts.scale
                    );
                } else if let Some(name) = changed
                    .iter()
                    .map(|(n, _)| n.as_str())
                    .find(|n| matches!(*n, "r_details" | "r_detail_radius" | "r_detail_scale"))
                {
                    if self.warned.insert(name.to_owned()) {
                        log::warn!("{name} requires restart (details not loaded)");
                    }
                }
            }
            if portal {
                let on = reg.get_bool("r_portal_cull").unwrap_or(true);
                match cull.as_deref_mut() {
                    Some(c) => {
                        c.set_portal_culling(on);
                        log::info!("cvars: portal culling {}", if on { "on" } else { "off" });
                    }
                    None => log::info!(
                        "cvars: portal culling {} (culling disabled for this run)",
                        if on { "on" } else { "off" }
                    ),
                }
            }
            if profile {
                let name = reg.get_enum("r_profile").unwrap_or("off");
                if let Some(mode) = gwe_profiler::ProfileMode::parse(name) {
                    gwe_profiler::set_mode(mode);
                    log::info!("cvars: profile mode {}", mode.as_str());
                }
            }
            if weather {
                let mut tmp = cfg.clone();
                tmp.sky = reg.get_bool("r_sky").unwrap_or(true);
                tmp.rain = reg.get_bool("r_rain").unwrap_or(true);
                tmp.clouds = reg.get_bool("r_clouds").unwrap_or(true);
                tmp.cloud_overrides = cvars_app::cloud_overrides_from_cvars(&reg);
                tmp.weather = Some(reg.get("r_weather").unwrap_or("").to_owned())
                    .filter(|s| !s.is_empty());
                tmp.weather_hour = reg.get_i32("r_weather_hour").unwrap_or(12).clamp(0, 23) as u8;
                tmp.weather_fx = match reg.get_enum("r_weather_fx").unwrap_or("low") {
                    "high" => gwe_render::WeatherFxMode::High,
                    _ => gwe_render::WeatherFxMode::Low,
                };
                tmp.lightning = reg.get_bool("r_lightning").unwrap_or(true);
                tmp.flares = reg.get_bool("r_flares").unwrap_or(true);
                let mode = reg.get_enum("r_clouds_mode").unwrap_or("auto").to_owned();
                drop(reg);
                crate::apply_sky_options(renderer, &tmp);
                log::info!(
                    "cvars: weather '{}' hour {}, sky {}, rain {}, clouds {} ({})",
                    tmp.weather.as_deref().unwrap_or("default"),
                    tmp.weather_hour,
                    if tmp.sky { "on" } else { "off" },
                    if tmp.rain { "on" } else { "off" },
                    if tmp.clouds { "on" } else { "off" },
                    mode
                );
            }
        }
        let deferred_on = {
            let reg = cvars_app::lock(registry);
            reg.get_bool("r_deferred").unwrap_or(false)
        };
        if deferred {
            let changed_deferred = renderer.deferred() != deferred_on;
            if changed_deferred {
                match renderer.set_deferred(deferred_on) {
                    Ok(()) => log::info!(
                        "cvars: deferred {}",
                        if deferred_on { "on" } else { "off" }
                    ),
                    Err(e) => log::warn!(
                        "cvars: deferred {} failed, keeping {}: {e}",
                        if deferred_on { "on" } else { "off" },
                        if renderer.deferred() { "on" } else { "off" }
                    ),
                }
            }
        }
        self.applied_changes += changed.len() as u64;
        true
    }
}

/// `(name, value)` of every registered cvar in registry order.
fn snapshot(reg: &gwe_core::CVars) -> Vec<(String, String)> {
    reg.list(None)
        .into_iter()
        .map(|row| (row.name, row.value))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_classification_covers_every_group() {
        assert_eq!(classify_change("r_exposure"), ChangeKind::Tonemap);
        assert_eq!(classify_change("r_tonemap"), ChangeKind::Tonemap);
        assert_eq!(classify_change("r_shadows"), ChangeKind::Shadows);
        assert_eq!(classify_change("r_shadow_pcf"), ChangeKind::Shadows);
        assert_eq!(classify_change("r_deferred"), ChangeKind::Deferred);
        assert_eq!(classify_change("r_cloud_density"), ChangeKind::Weather);
        assert_eq!(classify_change("r_weather"), ChangeKind::Weather);
        assert_eq!(classify_change("r_weather_fx"), ChangeKind::Weather);
        assert_eq!(classify_change("r_lightning"), ChangeKind::Weather);
        assert_eq!(classify_change("r_flares"), ChangeKind::Weather);
        assert_eq!(classify_change("r_water"), ChangeKind::Water);
        assert_eq!(classify_change("r_water_mode"), ChangeKind::WaterMode);
        assert_eq!(classify_change("r_fixed_time"), ChangeKind::FixedTime);
        assert_eq!(classify_change("r_view_far"), ChangeKind::ViewFar);
        assert_eq!(classify_change("r_detail_scale"), ChangeKind::Details);
        assert_eq!(classify_change("r_portal_cull"), ChangeKind::PortalCull);
        assert_eq!(classify_change("r_profile"), ChangeKind::Profile);
        assert_eq!(classify_change("con_height"), ChangeKind::Console);
        assert_eq!(classify_change("r_showfps"), ChangeKind::Console);
        assert_eq!(classify_change("r_hdr"), ChangeKind::Restart);
        assert_eq!(classify_change("r_vsync"), ChangeKind::Restart);
        assert_eq!(classify_change("net_port"), ChangeKind::Ignored);
        assert_eq!(classify_change("in_sensitivity"), ChangeKind::Restart);
    }

    #[test]
    fn baseline_reads_the_registry_values() {
        let registry = cvars_app::new_registry();
        {
            let mut reg = cvars_app::lock(&registry);
            reg.set("r_fixed_time", "12.5").unwrap();
            reg.set("r_view_far", "300").unwrap();
        }
        let rt = RuntimeCvars::new(&registry);
        assert_eq!(rt.fixed_time, Some(12.5));
        assert_eq!(rt.view_far, Some(300.0));
        assert_eq!(rt.value("r_fixed_time"), Some("12.5"));
        assert_eq!(rt.value("r_view_far"), Some("300"));
    }

    #[test]
    fn baseline_defaults_keep_camera_far_and_clock_free() {
        let registry = cvars_app::new_registry();
        let rt = RuntimeCvars::new(&registry);
        assert_eq!(rt.fixed_time, None);
        assert_eq!(rt.view_far, None);
    }
}
