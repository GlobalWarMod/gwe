//! Runtime application of the cvars (plan 40 §3, plan 52 §4.1): every frame
//! the app calls [`RuntimeCvars::apply`], which takes the registry lock and
//! compares [`gwe_core::CVars::revision`] first — when the revision is
//! unchanged it returns immediately, with **no cvar list build and no
//! allocation** (the previous implementation built the full `CVarRow` list
//! before the revision check, every frame). On a revision bump the runtime
//! copies only the typed values it applies ([`CvarValues`]) plus the raw text
//! of the cvars it classifies ([`TRACKED_CVARS`]), releases the lock, and then
//! classifies + applies the changes through the existing subsystem setters:
//!
//! * renderer: exposure / tone mapping (`set_tonemap`), shadows (`set_shadows`),
//!   deferred-lite (`set_deferred`), water (`set_water` / `set_water_mode`),
//!   sky / rain / weather / clouds (`apply_sky_options`, which reloads the
//!   weather file and the cloud overrides);
//! * details: radius / scale live (`DetailsSystem::apply_live_options`);
//! * profiler mode (`gwe_profiler::set_mode`);
//! * app state: frozen time `r_fixed_time` and `r_view_far` (read by the frame
//!   loops from [`RuntimeCvars::fixed_time`] / [`RuntimeCvars::view_far`]);
//! * console / overlay: `con_*`, `r_showfps` (polled by their own modules).
//!
//! Settings that cannot change at runtime log ONE warning
//! `"<cvar> requires restart (stored value <v>)"` and keep the stored value
//! (hdr pipelines, vsync after the surface is configured, cull mode, shader
//! sources, sound device, simulation size, UI modules, detail density/height).
//!
//! Hidden cvars (`CVarFlags::hidden`) are not listed by `CVars::list(None)`
//! and are not in [`TRACKED_CVARS`]: a change to one bumps the revision (so
//! the runtime rebuilds once) but produces an empty change set — nothing is
//! applied and no warning is logged, as before.

use std::collections::HashSet;

use gwe_render::{
    CloudOverrides, Renderer, ShadowSettings, TonemapMode, TonemapSettings, WaterMode,
    WeatherFxMode,
};

use super::cvars_app;
use super::{details, weather_app, Config};

/// What a changed cvar does at runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    /// Exposure / tone mapping (`r_exposure`, `r_tonemap`).
    Tonemap,
    /// Cascaded shadow maps and their tuning (`r_shadow*`).
    Shadows,
    /// Deferred-lite pipeline (`r_deferred`).
    Deferred,
    /// Live lighting, ray tracing and terrain options.
    VisualOptions,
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
    /// Choose between the two preloaded sight materials.
    Scopes3d,
    /// Far plane override (`r_view_far`).
    ViewFar,
    /// Detail objects (`r_detail*`).
    Details,
    /// Profiler mode (`r_profile`).
    Profile,
    /// Applied by the console / statistics overlay (`con_*`, `r_showfps`).
    Console,
    /// Stored but needs a restart (warned once).
    Restart,
    /// Not applied by the runtime layer (input, network, ...).
    Ignored,
}

/// Names tracked alongside [`cvars_app::VISUAL_SWITCHES`], including `save_autosave` (app-level
/// value copied into [`RuntimeCvars::autosave_secs`]).
///
/// On a revision change
/// their raw text is diffed against the last-seen values (borrowed `&str`
/// compares, only changed names allocate) and the typed values needed to apply
/// the change are copied once by [`CvarValues::read`]. Any other cvar
/// (including every hidden cvar) only bumps the revision.
const TRACKED_CVARS: &[&str] = &[
    // Tonemap
    "r_exposure",
    "r_tonemap",
    // Shadows
    "r_shadows",
    "r_shadow_res",
    "r_shadow_cascades",
    "r_shadow_distance",
    "r_shadow_pcf",
    // Deferred / water / app state / details / profiler
    "r_contact_ao",
    "r_gtao",
    "r_contact_shadows",
    "r_local_bounce",
    "r_rt_npc_detail",
    "r_rt_gi_quality",
    "r_rt_reflection_quality",
    "r_rt_gi_strength",
    "r_rt_reflection_strength",
    "r_cloud_brightness",
    "r_sky_day",
    "r_sky_milky_way",
    "r_sky_twinkle",
    "r_sky_scattering",
    "r_sky_haze",
    "r_water_moon_path",
    "r_water_stars",
    "r_water_ripples",
    "r_surge_front",
    "r_surge_arcs",
    "r_surge_blend",
    "r_cloud_cell_scale",
    "r_cloud_shadow_edge",
    "r_cloud_shadow_debug",
    "r_cloud_moon_shadow",
    "r_cloud_front",
    "r_cloud_front_width",
    "r_cloud_front_speed",
    "r_cloud_front_offset",
    "r_water_refraction",
    "r_water_shallow",
    "r_water_swell",
    "r_water_impacts",
    "r_water_displacement",
    "r_water_rain_rings",
    "r_water_rt_resolve",
    "r_water_rt_debug",
    "r_rain_dynamic_cover",
    "r_cloud_rejection",
    "r_cloud_time_response",
    "r_cloud_stop_stability",
    "r_water_rt",
    "r_water_reflection_fade",
    "r_cloud_structure",
    "r_cloud_scatter",
    "r_cloud_temporal",
    "r_sky_lut",
    "r_sky_multiscatter",
    "r_aerial_perspective",
    "r_fog_volume",
    "r_terrain_stochastic",
    "r_terrain_relief",
    "r_wet_patches",
    "r_rain_splashes",
    "r_rain_slant",
    "r_wet_drying",
    "r_puddle_runoff",
    "r_puddle_layers",
    "r_puddle_spill",
    "r_puddle_async_update",
    "r_puddle_dynamic",
    "r_puddle_depth",
    "r_puddle_shelter",
    "r_puddle_fill_time",
    "r_puddle_evaporation_time",
    "r_sky_stars",
    "r_sky_moon",
    "r_moon_phase",
    "r_sky_twilight",
    "r_sky_palette",
    "r_surge_light",
    "r_cloud_physics",
    "r_cloud_humidity",
    "r_cloud_updraft",
    "r_rt_history_weight",
    "r_rt_target_fps",
    "r_deferred",
    "r_water",
    "r_water_ssr",
    "r_water_mode",
    "r_fixed_time",
    "g_3d_scopes",
    "r_view_far",
    "r_detail_radius",
    "r_detail_scale",
    "r_details",
    "r_detail_density",
    "r_detail_height",
    "r_detail_trample",
    "r_profile",
    // Weather (baseline weather file, sky, clouds, FX)
    "r_sky",
    "r_rain",
    "r_weather",
    "r_weather_hour",
    "r_weather_effect",
    "r_clouds",
    "r_clouds_mode",
    "r_cloud_density",
    "r_cloud_opacity",
    "r_cloud_shadow",
    "r_cloud_shadow_strength",
    "r_cloud_speed",
    "r_cloud_scale",
    "r_clouds_quality",
    "r_weather_fx",
    "r_lightning",
    "r_flares",
    "g_seasons",
    "g_water_freeze",
    "g_ice_heat_exchange",
    "g_ice_support",
    "g_ice_snow_load",
    "g_swim",
    "g_swim_depth",
    "g_swim_speed",
    "g_swim_vertical",
    "g_swim_npc",
    "g_swim_npc_depth",
    "g_swim_npc_speed",
    "g_swim_npc_vertical",
    "g_ice_npc_exit",
    "g_ice_npc_exit_time",
    "g_ice_npc_exit_reach",
    "g_water_current_x",
    "g_water_current_z",
    "g_ice_exit",
    "g_ice_exit_time",
    "g_ice_exit_reach",
    "g_buoyancy",
    "g_buoyancy_density",
    "g_buoyancy_drag",
    "g_buoyancy_angular_drag",
    "g_ice_npc",
    "g_ice_npc_kg",
    "g_ice_npc_budget",
    "g_ice_props",
    "g_ice_prop_scale",
    "g_water_fast",
    "g_ice_min_cm",
    "g_ice_load_kg",
    "g_ice_break_radius",
    "r_ice_snow",
    "g_water_initial_c",
    "g_calendar_start_day",
    "g_calendar_day_seconds",
    "g_temperature_offset",
    "g_temperature_override",
    "g_ground_tau",
    "g_rain_temperature",
    "g_snow_rate",
    "g_snow_melt",
    "g_snow_initial",
    "g_snow_history",
    "g_snow_npc_radius",
    "g_snow_npc_budget",
    "g_snow_compaction",
    "g_snow_slowdown",
    "r_snow_tracks",
    "snd_snow_steps",
    "r_snow_canopy",
    "r_snow_foliage",
    "r_season_foliage",
    "r_season_foliage_strength",
    "r_winter_branches",
    "r_tree_wind",
    "r_branch_wind",
    "r_branch_spring",
    "r_autumn_leaves",
    "r_autumn_leaf_canopy",
    "r_leaf_litter",
    "r_leaf_drift",
    "r_snow_quality",
    "r_snow_drift",
    "r_snow_drift_shape",
    "r_snow_mesh",
    "r_snow_mesh_height",
    "r_snow_mesh_tracks",
    "r_snow_mesh_budget_kib",
    "r_ice_quality",
    "r_cold_breath",
    "r_snow_particles",
    // Weather visual / dynamic
    "r_weather_visual",
    "r_weather_fog",
    "r_weather_fog_density",
    "r_weather_fog_falloff",
    "r_weather_fog_base",
    "r_weather_fog_top",
    "r_weather_wet",
    "r_weather_rain_layers",
    "r_weather_gust",
    "r_weather_gust_period",
    "r_cloud_weather_blend",
    "r_weather_dynamic",
    "r_weather_dynamic_seed",
    "r_weather_dynamic_hold",
    "r_weather_dynamic_blend",
    "r_weather_dynamic_state",
    // Console / overlay (read by their own modules)
    "con_open",
    "con_height",
    "con_font_scale",
    "r_showfps",
    // Restart-only
    "r_backend",
    "r_rt_profile",
    "r_vsync",
    "r_hdr",
    "r_pbr",
    "r_statics",
    "r_cull",
    "r_cull_stats",
    "r_cull_budget",
    "r_draw_colliders",
    "r_shader_cache",
    "r_shader_dir",
    "r_sync_shaders",
    "r_preset",
    "r_rspec",
    "in_sensitivity",
    "snd_enabled",
    "snd_volume",
    "g_play",
    "g_sim",
    "g_sim_agents",
    "g_sim_render",
    "g_sim_distance",
    "g_sim_combat",
    "g_npcs",
    "g_test_scene",
    "ui_xray",
    "ui_lua",
    "ui_lua_screen",
    "ui_lang",
    "ui_hud",
    "ui_hud_inventory",
    // Autosave interval
    "save_autosave",
];

/// Classifies a cvar change for the runtime layer.
pub fn classify_change(name: &str) -> ChangeKind {
    match name {
        "r_exposure" | "r_tonemap" => ChangeKind::Tonemap,
        "r_shadows" | "r_shadow_res" | "r_shadow_cascades" | "r_shadow_distance"
        | "r_shadow_pcf" => ChangeKind::Shadows,
        "r_contact_shadows" | "r_contact_ao" | "r_gtao" | "r_local_bounce" | "r_deferred" => {
            ChangeKind::Deferred
        }
        "r_sky" | "r_rain" | "r_weather" | "r_weather_hour" | "r_clouds" | "r_clouds_mode"
        | "r_cloud_density" | "r_cloud_opacity" | "r_cloud_shadow"
        | "r_cloud_shadow_strength" | "r_cloud_speed" | "r_cloud_scale"
        | "r_clouds_quality" | "r_weather_fx" | "r_lightning" | "r_flares" => ChangeKind::Weather,
        "g_seasons" | "g_calendar_start_day" | "g_calendar_day_seconds" | "g_temperature_offset"
        | "g_temperature_override"
        | "g_ground_tau" | "g_rain_temperature"
        | "g_snow_rate" | "g_snow_melt"
        | "r_snow_canopy" | "r_snow_foliage" | "r_season_foliage" | "r_season_foliage_strength" | "r_winter_branches" | "r_autumn_leaves" | "r_autumn_leaf_canopy"
        | "r_leaf_litter" | "r_leaf_drift"
        | "g_snow_history" | "g_snow_npc_radius" | "g_snow_npc_budget"
        | "g_snow_compaction" | "g_snow_slowdown" | "r_snow_tracks" | "snd_snow_steps"
        | "g_snow_initial" | "r_snow_quality" | "r_snow_particles"
        | "r_snow_drift" | "r_snow_drift_shape" | "r_snow_mesh" | "r_snow_mesh_height" | "r_snow_mesh_tracks"
        | "r_snow_mesh_budget_kib" | "g_water_freeze" | "g_ice_heat_exchange"
        | "g_swim"
        | "g_swim_depth"
        | "g_swim_speed"
        | "g_swim_vertical"
        | "g_swim_npc"
        | "g_swim_npc_depth"
        | "g_swim_npc_speed"
        | "g_swim_npc_vertical"
        | "g_ice_npc_exit"
        | "g_ice_npc_exit_time"
        | "g_ice_npc_exit_reach"
        | "g_water_current_x"
        | "g_water_current_z"
        | "g_ice_exit"
        | "g_ice_exit_time"
        | "g_ice_exit_reach"
        | "g_buoyancy"
        | "g_buoyancy_density"
        | "g_buoyancy_drag"
        | "g_buoyancy_angular_drag"
        | "g_ice_npc"
        | "g_ice_npc_kg"
        | "g_ice_npc_budget"
        | "g_ice_props"
        | "g_ice_prop_scale"
        | "g_water_fast"
        | "g_ice_support" | "g_ice_snow_load" | "g_ice_min_cm" | "g_ice_load_kg" | "g_ice_break_radius" | "r_ice_snow"
        | "g_water_initial_c" | "r_ice_quality" | "r_cold_breath"
        | "r_weather_effect" | "r_weather_visual" | "r_weather_fog" | "r_weather_fog_density"
        | "r_weather_fog_falloff" | "r_weather_fog_base" | "r_weather_fog_top"
        | "r_weather_wet" | "r_weather_rain_layers" | "r_weather_gust"
        | "r_weather_gust_period" | "r_cloud_weather_blend" => ChangeKind::WeatherVisual,
        "r_weather_dynamic" | "r_weather_dynamic_seed" | "r_weather_dynamic_hold"
        | "r_weather_dynamic_blend" | "r_weather_dynamic_state" => ChangeKind::WeatherDynamic,
        "r_water" | "r_water_ssr" => ChangeKind::Water,
        "r_water_mode" => ChangeKind::WaterMode,
        "r_fixed_time" => ChangeKind::FixedTime,
        "g_3d_scopes" => ChangeKind::Scopes3d,
        "r_view_far" => ChangeKind::ViewFar,
        "r_detail_radius" | "r_detail_scale" | "r_details" | "r_detail_density"
        | "r_detail_height" | "r_detail_trample" => ChangeKind::Details,
        "r_profile" => ChangeKind::Profile,
        "con_open" | "con_height" | "con_font_scale" | "r_showfps" => ChangeKind::Console,
        "r_rt_profile" | "r_backend" | "r_vsync" | "r_hdr" | "r_pbr" | "r_statics" | "r_cull" | "r_cull_stats"
        | "r_cull_budget" | "r_draw_colliders" | "r_shader_cache" | "r_shader_dir"
        | "r_sync_shaders" | "r_preset" | "r_rspec" | "in_sensitivity" | "snd_enabled"
        | "snd_volume" | "g_play" | "g_sim" | "g_sim_agents" | "g_sim_render"
        | "g_sim_distance" | "g_sim_combat" | "g_npcs" | "g_test_scene" | "ui_xray"
        | "ui_lua" | "ui_lua_screen" | "ui_lang" | "ui_hud" | "ui_hud_inventory" => {
            ChangeKind::Restart
        }
        "r_sky_day" | "r_sky_milky_way" | "r_sky_twinkle"
        | "r_sky_scattering" | "r_sky_haze" | "r_water_moon_path"
        | "r_water_stars" | "r_water_ripples" | "r_surge_front" | "r_surge_arcs"
        | "r_surge_blend" | "r_cloud_cell_scale" | "r_cloud_shadow_edge"
        | "r_cloud_shadow_debug" | "r_cloud_moon_shadow" | "r_cloud_front"
        | "r_cloud_front_width" | "r_cloud_front_speed" | "r_cloud_front_offset"
        | "r_water_refraction" | "r_water_shallow" | "r_water_swell"
        | "r_water_displacement" | "r_water_rain_rings" | "r_water_rt_resolve" | "r_water_rt_debug"
        | "r_rain_dynamic_cover" | "r_cloud_rejection" | "r_cloud_time_response" | "r_cloud_stop_stability"
        | "r_water_impacts" | "r_water_rt" | "r_water_reflection_fade" | "r_cloud_structure"
        | "r_cloud_scatter" | "r_cloud_temporal" | "r_sky_lut"
        | "r_sky_multiscatter" | "r_aerial_perspective" | "r_fog_volume"
        | "r_terrain_stochastic" | "r_terrain_relief" | "r_wet_patches"
        | "r_rain_splashes" | "r_rain_slant" | "r_wet_drying"
        | "r_puddle_runoff" | "r_puddle_dynamic" | "r_puddle_layers" | "r_puddle_spill" | "r_puddle_async_update" | "r_puddle_depth" | "r_puddle_shelter" | "r_puddle_fill_time" | "r_puddle_evaporation_time"
        | "r_sky_stars" | "r_sky_moon" | "r_moon_phase" | "r_sky_twilight" | "r_sky_palette"
        | "r_surge_light" | "r_cloud_physics" | "r_cloud_humidity" | "r_cloud_updraft" => ChangeKind::VisualOptions,
        "r_rt_npc_detail" | "r_rt_gi_quality" | "r_rt_reflection_quality" | "r_rt_gi_strength" | "r_rt_reflection_strength" | "r_rt_history_weight" | "r_rt_target_fps" | "r_cloud_brightness" | "r_tree_wind" | "r_branch_wind" | "r_branch_spring" => ChangeKind::VisualOptions,
        "r_impact_profiles" | "r_smoke_flash" => ChangeKind::VisualOptions,
        "r_dynamic_model_light" => ChangeKind::VisualOptions,
        _ if cvars_app::RAY_CONTROLS.iter().any(|v| v.0 == name) => ChangeKind::VisualOptions,
        _ if cvars_app::VISUAL_SWITCHES.iter().any(|v| v.0 == name) => ChangeKind::VisualOptions,
        _ => ChangeKind::Ignored,
    }
}

/// Typed values the runtime layer applies, copied out of the registry under
/// the lock only when the revision changed. Plain data (numbers, enums and the
/// few weather strings) so the lock is released before any renderer / subsystem
/// setter runs.
#[derive(Clone, Debug)]
struct CvarValues {
    fixed_time: Option<f32>,
    scopes_3d: bool,
    view_far: Option<f32>,
    autosave_secs: f32,
    exposure: f32,
    tonemap_mode: TonemapMode,
    shadow_enabled: bool,
    shadow_resolution: u32,
    shadow_cascades: u32,
    shadow_distance: f32,
    shadow_pcf: u32,
    deferred: bool,
    contact_shadows: bool,
    contact_ao: bool,
    gtao: bool,
    local_bounce: bool,
    visual_options: cvars_app::VisualOptions,
    water: bool,
    water_ssr: bool,
    water_mode: WaterMode,
    details: details::DetailsOptions,
    profile: Option<gwe_profiler::ProfileMode>,
    sky: bool,
    rain: bool,
    clouds: bool,
    cloud_overrides: CloudOverrides,
    weather_name: Option<String>,
    weather_hour: u8,
    weather_fx: WeatherFxMode,
    lightning: bool,
    flares: bool,
    clouds_mode: String,
    weather_opts: weather_app::WeatherRuntimeCvars,
}

impl CvarValues {
    /// Copies the typed values of `reg` (called on a revision change only,
    /// while the registry lock is held).
    fn read(reg: &gwe_core::CVars) -> Self {
        let f = |name: &str, default: f32| reg.get_f32(name).unwrap_or(default);
        let b = |name: &str, default: bool| reg.get_bool(name).unwrap_or(default);
        Self {
            fixed_time: cvars_app::fixed_time_from_cvars(reg),
            scopes_3d: reg.get_bool("g_3d_scopes").unwrap_or(true),
            view_far: cvars_app::view_far_from_cvars(reg),
            autosave_secs: cvars_app::autosave_secs_from_cvars(reg),
            exposure: f("r_exposure", 1.0),
            tonemap_mode: cvars_app::tonemap_from_cvar(
                reg.get_enum("r_tonemap").unwrap_or("none"),
            ),
            shadow_enabled: b("r_shadows", false),
            shadow_resolution: reg.get_i32("r_shadow_res").unwrap_or(2048).clamp(256, 8192) as u32,
            shadow_cascades: reg
                .get_i32("r_shadow_cascades")
                .unwrap_or(2)
                .clamp(1, gwe_render::MAX_SHADOW_CASCADES as i32) as u32,
            shadow_distance: f("r_shadow_distance", 120.0),
            shadow_pcf: reg.get_i32("r_shadow_pcf").unwrap_or(1).clamp(0, 2) as u32,
            contact_ao: b("r_contact_ao", false),
            gtao: b("r_gtao", false),
            contact_shadows: b("r_contact_shadows", false),
            local_bounce: b("r_local_bounce", false),
            visual_options: cvars_app::VisualOptions::read(reg),
            deferred: b("r_deferred", false),
            water: b("r_water", true),
            water_ssr: b("r_water_ssr", false),
            water_mode: cvars_app::water_mode_from_cvar(
                reg.get_enum("r_water_mode").unwrap_or("xray"),
            ),
            details: details::DetailsOptions {
                radius: f("r_detail_radius", details::DEFAULT_RADIUS),
                density: f(
                    "r_detail_density",
                    gwe_assets_xray::details::DEFAULT_DETAIL_DENSITY,
                ),
                scale: f("r_detail_scale", details::DEFAULT_SCALE),
                height: f("r_detail_height", details::DEFAULT_HEIGHT),
                trample: b("r_detail_trample", true),
            },
            profile: gwe_profiler::ProfileMode::parse(reg.get_enum("r_profile").unwrap_or("off")),
            sky: b("r_sky", true),
            rain: b("r_rain", true),
            clouds: b("r_clouds", true),
            cloud_overrides: cvars_app::cloud_overrides_from_cvars(reg),
            weather_name: reg
                .get("r_weather")
                .map(str::to_owned)
                .filter(|s| !s.is_empty()),
            weather_hour: reg.get_i32("r_weather_hour").unwrap_or(12).clamp(0, 23) as u8,
            weather_fx: match reg.get_enum("r_weather_fx").unwrap_or("low") {
                "high" => WeatherFxMode::High,
                _ => WeatherFxMode::Low,
            },
            lightning: b("r_lightning", true),
            flares: b("r_flares", true),
            clouds_mode: reg.get_enum("r_clouds_mode").unwrap_or("auto").to_owned(),
            weather_opts: cvars_app::weather_from_cvars(reg),
        }
    }
}

/// Change set of one registry revision bump: the typed values to apply and the
/// changed cvar names (`(name, stored value)` sorted, empty when only untracked
/// / hidden cvars changed).
struct CvarChanges {
    values: CvarValues,
    changed: Vec<(String, String)>,
}

/// Runtime cvar state of the application: the applied revision, the typed
/// values and the app-level values the frame loops read every frame.
#[derive(Clone, Debug)]
pub struct RuntimeCvars {
    revision: u64,
    /// Raw text of [`TRACKED_CVARS`] as last seen (diagnostics / [`Self::value`]).
    seen: Vec<(&'static str, String)>,
    warned: HashSet<String>,
    /// Frozen animation clock (`r_fixed_time`; `None` = off).
    pub fixed_time: Option<f32>,
    /// Live selection. Only a compatible weapon reserves the two views.
    pub scopes_3d: bool,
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
    /// Registry revision checks performed (`apply` calls; plan 52 §4.1
    /// diagnostics).
    pub checks: u64,
    /// Times the cvar value set was rebuilt because the registry revision
    /// changed. Unchanged frames keep this at `0`: no list build, no copy.
    pub builds: u64,
    /// Times a rebuild produced at least one changed tracked cvar (i.e. a
    /// change was handed to the apply path). Exactly one per cvar change;
    /// zero for unchanged frames and for hidden / untracked cvar changes.
    pub applies: u64,
}

impl RuntimeCvars {
    /// Snapshots the current registry state as the already-applied baseline
    /// (the start-up configuration came from the same values).
    pub fn new(registry: &gwe_core::SharedCVars) -> Self {
        let (revision, seen, values) = {
            let reg = cvars_app::lock(registry);
            (reg.revision(), read_seen(&reg), CvarValues::read(&reg))
        };
        Self {
            revision,
            seen,
            warned: HashSet::new(),
            fixed_time: values.fixed_time,
            scopes_3d: values.scopes_3d,
            view_far: values.view_far,
            autosave_secs: values.autosave_secs,
            weather_opts: values.weather_opts,
            weather_opts_rev: 0,
            weather_generation: 0,
            applied_changes: 0,
            checks: 0,
            builds: 0,
            applies: 0,
        }
    }

    /// Raw value of a runtime-tracked cvar as last seen (tests / diagnostics).
    pub fn value(&self, name: &str) -> Option<&str> {
        self.seen
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }

    /// Checks the registry revision under the lock; returns `None` (after one
    /// compare, zero builds, zero allocations) when nothing changed since the
    /// last call. On a revision bump it copies the typed values and the raw
    /// text of the tracked cvars, releases the lock, updates the applied
    /// revision and returns the pending change set.
    fn poll_changes(&mut self, registry: &gwe_core::SharedCVars) -> Option<CvarChanges> {
        self.checks += 1;
        let (revision, values, mut changed) = {
            let reg = cvars_app::lock(registry);
            let revision = reg.revision();
            if revision == self.revision {
                return None;
            }
            let values = CvarValues::read(&reg);
            let mut changed: Vec<(String, String)> = Vec::new();
            for (name, seen) in self.seen.iter_mut() {
                let current = reg.get(name).unwrap_or("");
                if current != seen.as_str() {
                    changed.push(((*name).to_owned(), current.to_owned()));
                    seen.clear();
                    seen.push_str(current);
                }
            }
            (revision, values, changed)
        };
        self.revision = revision;
        self.builds += 1;
        changed.sort();
        if !changed.is_empty() {
            self.applies += 1;
        }
        Some(CvarChanges { values, changed })
    }

    /// Applies every cvar changed since the previous call to the live
    /// subsystems. Returns `true` when something was applied. One mutex lock +
    /// revision compare per call when nothing changed (zero list builds, zero
    /// allocations); the subsystem setters run outside the lock.
    pub fn apply(
        &mut self,
        registry: &gwe_core::SharedCVars,
        renderer: &mut Renderer,
        mut details: Option<&mut details::DetailsSystem>,
        cfg: &Config,
    ) -> bool {
        let Some(CvarChanges { values, changed }) = self.poll_changes(registry)
        else {
            return false;
        };
        if changed.is_empty() {
            return false;
        }
        let mut tonemap = false;
        let mut shadows = false;
        let mut deferred = false;
        let mut visual_options = false;
        let mut weather = false;
        let mut weather_visual = false;
        let mut weather_dynamic = false;
        let mut water = false;
        let mut water_mode = false;
        let mut detail_live = false;
        let mut profile = false;
        for (name, value) in &changed {
            match classify_change(name) {
                ChangeKind::Tonemap => tonemap = true,
                ChangeKind::Shadows => shadows = true,
                ChangeKind::Deferred => deferred = true,
                ChangeKind::VisualOptions => visual_options = true,
                ChangeKind::Weather => weather = true,
                ChangeKind::WeatherVisual => weather_visual = true,
                ChangeKind::WeatherDynamic => weather_dynamic = true,
                ChangeKind::Water => water = true,
                ChangeKind::WaterMode => water_mode = true,
                ChangeKind::Details => detail_live = true,
                ChangeKind::Profile => profile = true,
                ChangeKind::FixedTime | ChangeKind::ViewFar | ChangeKind::Scopes3d => {}
                ChangeKind::Console => {}
                ChangeKind::Restart => {
                    if self.warned.insert(name.clone()) {
                        log::warn!("{name} requires restart (stored value {value})");
                    }
                }
                ChangeKind::Ignored => {}
            }
        }
        // App-level values of this change set.
        self.fixed_time = values.fixed_time;
        self.scopes_3d = values.scopes_3d;
        self.view_far = values.view_far;
        self.autosave_secs = values.autosave_secs;
        if weather || weather_visual || weather_dynamic {
            self.weather_opts = values.weather_opts;
            self.weather_opts_rev = self.weather_opts_rev.wrapping_add(1);
        }
        if weather {
            self.weather_generation = self.weather_generation.wrapping_add(1);
        }
        if tonemap {
            let settings = TonemapSettings {
                exposure: values.exposure,
                mode: values.tonemap_mode,
            };
            renderer.set_tonemap(settings);
            log::info!(
                "cvars: tonemap {} exposure {:.2}",
                tonemap_mode_name(values.tonemap_mode),
                settings.exposure
            );
        }
        if shadows {
            let mut s: ShadowSettings = renderer.shadows();
            s.enabled = values.shadow_enabled;
            s.resolution = values.shadow_resolution;
            s.cascades = values.shadow_cascades;
            s.max_distance = values.shadow_distance;
            s.pcf_radius = values.shadow_pcf;
            renderer.set_shadows(s);
            let s = renderer.shadows();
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
            renderer.set_water(values.water);
            renderer.set_water_ssr(values.water_ssr);
            log::info!(
                "cvars: water {}",
                if values.water { "on" } else { "off" }
            );
        }
        if water_mode {
            let mode = values.water_mode;
            match renderer.set_water_mode(mode) {
                Ok(()) => {
                    let status = renderer.water_status();
                    log::info!(
                        "cvars: water mode {} (requested {}, effective {})",
                        mode.as_str(),
                        status.requested.as_str(),
                        status.effective.as_str()
                    );
                }
                Err(e) => {
                    // `set_water_mode` keeps the working configuration
                    // (xray) on a recoverable failure; report what is really
                    // active, not only the requested mode.
                    let status = renderer.water_status();
                    log::warn!(
                        "cvars: water mode {} failed (requested {}, effective {}): {e}",
                        mode.as_str(),
                        status.requested.as_str(),
                        status.effective.as_str()
                    );
                }
            }
        }
        if detail_live {
            let opts = values.details;
            if let Some(d) = details.as_deref_mut() {
                if d.apply_live_options(opts) && self.warned.insert("r_detail_density".to_owned()) {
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
        if profile {
            if let Some(mode) = values.profile {
                gwe_profiler::set_mode(mode);
                log::info!("cvars: profile mode {}", mode.as_str());
            }
        }
        if weather {
            let clouds_mode = values.clouds_mode;
            let mut tmp = cfg.clone();
            tmp.sky = values.sky;
            tmp.rain = values.rain;
            tmp.clouds = values.clouds;
            tmp.cloud_overrides = values.cloud_overrides;
            tmp.weather = values.weather_name;
            tmp.weather_hour = values.weather_hour;
            tmp.weather_fx = values.weather_fx;
            tmp.lightning = values.lightning;
            tmp.flares = values.flares;
            crate::apply_sky_options(renderer, &tmp);
            log::info!(
                "cvars: weather '{}' hour {}, sky {}, rain {}, clouds {} ({})",
                tmp.weather.as_deref().unwrap_or("default"),
                tmp.weather_hour,
                if tmp.sky { "on" } else { "off" },
                if tmp.rain { "on" } else { "off" },
                if tmp.clouds { "on" } else { "off" },
                clouds_mode
            );
        }
        if visual_options {
            values.visual_options.apply(renderer);
        }
        if deferred {
            renderer.set_contact_shadows(values.contact_shadows);
            renderer.set_contact_ao(values.contact_ao);
            renderer.set_gtao(values.gtao);
            renderer.set_local_bounce(values.local_bounce);
            let deferred_on = values.deferred;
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

/// Raw text of the tracked cvars and the renderer feature switches.
fn read_seen(reg: &gwe_core::CVars) -> Vec<(&'static str, String)> {
    TRACKED_CVARS
        .iter()
        .copied()
        .chain(cvars_app::RAY_CONTROLS.iter().map(|v| v.0))
        .chain(cvars_app::VISUAL_SWITCHES.iter().map(|v| v.0))
        .map(|name| (name, reg.get(name).unwrap_or("").to_owned()))
        .collect()
}

/// Canonical log name of a tone mapping mode.
fn tonemap_mode_name(mode: TonemapMode) -> &'static str {
    match mode {
        TonemapMode::None => "none",
        TonemapMode::Reinhard => "reinhard",
        TonemapMode::Aces => "aces",
        TonemapMode::Xray => "xray",
    }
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
        assert_eq!(classify_change("r_local_bounce"), ChangeKind::Deferred);
        assert_eq!(classify_change("r_cloud_density"), ChangeKind::Weather);
        assert_eq!(classify_change("r_weather"), ChangeKind::Weather);
        assert_eq!(classify_change("r_weather_fx"), ChangeKind::Weather);
        assert_eq!(classify_change("r_lightning"), ChangeKind::Weather);
        assert_eq!(classify_change("r_flares"), ChangeKind::Weather);
        assert_eq!(classify_change("r_water"), ChangeKind::Water);
        assert_eq!(classify_change("r_water_ssr"), ChangeKind::Water);
        assert_eq!(classify_change("r_water_mode"), ChangeKind::WaterMode);
        assert_eq!(classify_change("r_fixed_time"), ChangeKind::FixedTime);
        assert_eq!(classify_change("g_3d_scopes"), ChangeKind::Scopes3d);
        assert_eq!(classify_change("r_view_far"), ChangeKind::ViewFar);
        assert_eq!(classify_change("r_detail_scale"), ChangeKind::Details);
        assert_eq!(classify_change("r_detail_trample"), ChangeKind::Details);
        assert_eq!(classify_change("r_portal_cull"), ChangeKind::Ignored);
        assert_eq!(classify_change("r_profile"), ChangeKind::Profile);
        assert_eq!(classify_change("con_height"), ChangeKind::Console);
        assert_eq!(classify_change("r_showfps"), ChangeKind::Console);
        assert_eq!(classify_change("r_hdr"), ChangeKind::Restart);
        assert_eq!(classify_change("r_vsync"), ChangeKind::Restart);
        assert_eq!(classify_change("r_backend"), ChangeKind::Restart);
        assert_eq!(classify_change("net_port"), ChangeKind::Ignored);
        assert_eq!(classify_change("in_sensitivity"), ChangeKind::Restart);
    }

    #[test]
    fn climate_changes_refresh_the_live_weather_settings() {
        let registry = cvars_app::new_registry();
        cvars_app::lock(&registry).set("g_swim_npc", "1").unwrap();
        let mut runtime = RuntimeCvars::new(&registry);
        for (name, value) in [
            ("r_snow_drift", "0.75"),
            ("r_snow_drift_shape", "1"),
            ("r_snow_mesh", "2"),
            ("r_snow_mesh_height", "1.5"),
            ("r_snow_mesh_tracks", "0.5"),
            ("r_snow_mesh_budget_kib", "64"),
            ("g_water_freeze", "1"),
            ("g_ice_heat_exchange", "20"),
            ("g_ice_support", "1"),
            ("g_ice_snow_load", "1"),
            ("g_ice_min_cm", "8"),
            ("g_ice_load_kg", "120"),
            ("g_ice_npc_exit_time", "1.5"),
            ("g_ice_npc_exit_reach", "2"),
            ("g_ice_npc_exit", "0"),
            ("g_water_current_x", "1"),
            ("g_water_current_z", "-1"),
            ("g_ice_break_radius", "0.8"),
            ("r_ice_snow", "0.5"),
            ("g_water_initial_c", "0"),
            ("r_ice_quality", "0"),
            ("r_cold_breath", "0.5"),
            ("r_season_foliage", "0"),
            ("r_season_foliage_strength", "0.5"),
            ("r_winter_branches", "0.5"),
            ("r_leaf_litter", "0.5"),
            ("r_leaf_drift", "0.5"),
        ] {
            assert_eq!(classify_change(name), ChangeKind::WeatherVisual);
            cvars_app::lock(&registry).set(name, value).unwrap();
            let changes = runtime.poll_changes(&registry).expect("revision changed");
            assert_eq!(changes.changed, [(name.to_owned(), value.to_owned())]);
            assert_ne!(changes.values.weather_opts, runtime.weather_opts);
            runtime.weather_opts = changes.values.weather_opts;
        }
    }

    #[test]
    fn gtao_preserves_the_independent_contact_ao_setting() {
        let registry = cvars_app::new_registry();
        let mut reg = cvars_app::lock(&registry);
        assert_eq!(classify_change("r_gtao"), ChangeKind::Deferred);
        assert!(!CvarValues::read(&reg).gtao);
        reg.set("r_contact_ao", "1").unwrap();
        reg.set("r_gtao", "1").unwrap();
        let values = CvarValues::read(&reg);
        assert!(values.gtao && values.contact_ao && !values.deferred);
        reg.set("r_gtao", "0").unwrap();
        let values = CvarValues::read(&reg);
        assert!(!values.gtao && values.contact_ao);
    }

    #[test]
    fn visual_switches_match_startup_and_runtime_bits() {
        let registry = cvars_app::new_registry();
        let mut runtime = RuntimeCvars::new(&registry);
        let mut cfg = Config::default();
        let defaults = (1 << 0) | (1 << 6) | (1 << 8) | (1 << 11) | (1 << 12) | (1 << 14) | (1 << 15) | (1 << 17) | (1 << 18) | (1 << 19);
        assert_eq!(cfg.visual_options.flags, defaults);
        for (bit, &(name, enabled, _)) in cvars_app::VISUAL_SWITCHES.iter().enumerate() {
            assert_eq!(classify_change(name), ChangeKind::VisualOptions);
            {
                let mut reg = cvars_app::lock(&registry);
                reg.set(name, if enabled { "0" } else { "1" }).unwrap();
                cvars_app::sync_cfg_from_cvars(&mut cfg, &reg);
            }
            let change = runtime.poll_changes(&registry).unwrap();
            assert!(change.changed.iter().any(|v| v.0 == name));
            assert_eq!(change.values.visual_options, cfg.visual_options);
            assert_eq!(cfg.visual_options.flags, defaults ^ (1 << bit));
            cvars_app::lock(&registry).set(name, if enabled { "1" } else { "0" }).unwrap();
        }
    }

    #[test]
    fn sky_controls_match_startup_and_live_changes() {
        let registry = cvars_app::new_registry();
        let mut runtime = RuntimeCvars::new(&registry);
        let mut cfg = Config::default();
        let initial = CvarValues::read(&cvars_app::lock(&registry)).visual_options.sky;
        assert_eq!(initial, Default::default());
        for name in [
            "r_sky_day",
            "r_sky_milky_way",
            "r_sky_twinkle",
            "r_sky_scattering",
            "r_sky_haze",
            "r_water_moon_path",
            "r_water_stars",
            "r_water_ripples",
            "r_surge_front",
            "r_surge_arcs",
            "r_surge_blend",
            "r_cloud_cell_scale",
            "r_cloud_shadow_edge",
            "r_cloud_shadow_debug",
            "r_cloud_moon_shadow",
            "r_cloud_front",
            "r_cloud_front_width",
            "r_cloud_front_speed",
            "r_cloud_front_offset",
            "r_water_refraction",
            "r_water_shallow",
            "r_water_swell",
            "r_water_impacts",
            "r_water_displacement",
            "r_water_rain_rings",
            "r_water_rt_resolve",
            "r_water_rt_debug",
            "r_rain_dynamic_cover",
            "r_cloud_rejection",
            "r_cloud_time_response",
            "r_water_rt",
            "r_water_reflection_fade",
            "r_cloud_structure",
            "r_cloud_scatter",
            "r_cloud_temporal",
            "r_sky_lut",
            "r_sky_multiscatter",
            "r_aerial_perspective",
            "r_fog_volume",
            "r_terrain_stochastic",
            "r_terrain_relief",
            "r_wet_patches",
            "r_rain_splashes",
            "r_rain_slant",
            "r_wet_drying",
            "r_puddle_runoff",
            "r_puddle_layers",
            "r_puddle_spill",
            "r_puddle_async_update",
            "r_puddle_dynamic",
            "r_puddle_depth",
            "r_puddle_shelter",
            "r_puddle_fill_time",
            "r_puddle_evaporation_time",
        ] {
            assert_eq!(classify_change(name), ChangeKind::VisualOptions);
            {
                let mut reg = cvars_app::lock(&registry);
                reg.set(name, if name == "r_cloud_front_width" { "880" } else { "0.37" }).unwrap();
                cvars_app::sync_cfg_from_cvars(&mut cfg, &reg);
            }
            let change = runtime.poll_changes(&registry).unwrap();
            assert!(change.changed.iter().any(|v| v.0 == name), "{name}");
            assert_eq!(change.values.visual_options.sky, cfg.visual_options.sky);
        }
    }

    #[test]
    fn live_ray_controls_have_documented_defaults() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../plans/visual-controls-31.md");
        let text = std::fs::read_to_string(path).unwrap();
        for &(name, default, _, _) in cvars_app::RAY_CONTROLS {
            let prefix = format!("| `{name}` |");
            let row = text.lines().find(|line| line.starts_with(&prefix))
                .unwrap_or_else(|| panic!("missing documentation for {name}"));
            assert_eq!(row.split('|').nth(3).unwrap().trim(), default, "{name}");
        }
    }

    #[test]
    fn rt_profile_and_budget_are_bounded_and_independent_of_bounce() {
        let registry = cvars_app::new_registry();
        let mut reg = cvars_app::lock(&registry);
        assert_eq!(classify_change("r_rt_profile"), ChangeKind::Restart);
        let defaults = CvarValues::read(&reg).visual_options.advanced;
        assert_eq!(defaults, Default::default());
        for &(name, default, _, _) in cvars_app::RAY_CONTROLS {
            assert_eq!(classify_change(name), ChangeKind::VisualOptions);
            assert!(read_seen(&reg).iter().any(|v| v.0 == name));
            assert!(reg.set(name, "9999").is_err(), "{name}");
            let other = if name == "r_rt_resolution_scale" { "0.5" }
                else if default == "1" { "0" } else { "1" };
            reg.set(name, other).unwrap();
            assert_ne!(CvarValues::read(&reg).visual_options.advanced, defaults, "{name}");
            reg.set(name, default).unwrap();
        }
        assert!(reg.set("r_volumetric_lights", "4").is_err());
        reg.set("r_volumetric_lights", "3").unwrap();
        assert_eq!(CvarValues::read(&reg).visual_options.advanced.volume, 3);
        assert_eq!(classify_change("r_rt_target_fps"), ChangeKind::VisualOptions);
        assert_eq!(CvarValues::read(&reg).visual_options.target_fps, 60);
        assert!(reg.set_from_cli("r_rt_profile", "4").is_err());
        assert!(reg.set("r_rt_target_fps", "59").is_err());
        assert!(reg.set("r_rt_target_fps", "1001").is_err());
        reg.set_from_cli("r_rt_profile", "2").unwrap();
        for key in ["r_rt_npc_detail", "r_rt_gi_quality", "r_rt_reflection_quality"] {
            assert_eq!(classify_change(key), ChangeKind::VisualOptions);
            assert!(reg.set(key, "3").is_err());
            reg.set(key, "2").unwrap();
        }
        for (key, max) in [("r_rt_gi_strength", "4"), ("r_rt_reflection_strength", "2")] {
            assert_eq!(classify_change(key), ChangeKind::VisualOptions);
            assert!(reg.set(key, "-1").is_err());
            assert!(reg.set(key, "5").is_err());
            reg.set(key, max).unwrap();
        }
        assert_eq!(CvarValues::read(&reg).visual_options.strength, [80, 40]);
        let air = CvarValues::read(&reg).visual_options.convection;
        assert_eq!(air, gwe_render::clouds_profile::CloudConvection::default());
        for (key, val) in [("r_cloud_physics", "0"), ("r_cloud_humidity", "0.8"), ("r_cloud_updraft", "2")] {
            assert_eq!(classify_change(key), ChangeKind::VisualOptions);
            reg.set(key, val).unwrap();
        }
        let air = CvarValues::read(&reg).visual_options.convection;
        assert_eq!((air.enabled, air.humidity, air.updraft), (false, 0.8, 2.0));
        assert!(reg.set("r_cloud_humidity", "0").is_err());
        assert!(reg.set("r_cloud_updraft", "3.01").is_err());
        assert_eq!(classify_change("r_cloud_brightness"), ChangeKind::VisualOptions);
        assert_eq!(CvarValues::read(&reg).visual_options.cloud_brightness, 1.0);
        assert!(reg.set("r_cloud_brightness", "2.5").is_err());
        reg.set("r_cloud_brightness", "1.35").unwrap();
        assert_eq!(CvarValues::read(&reg).visual_options.cloud_brightness, 1.35);
        assert!(reg.set("r_rt_history_weight", "1").is_err());
        reg.set("r_rt_history_weight", "0.4").unwrap();
        let visual = CvarValues::read(&reg).visual_options;
        assert_eq!(visual.detail, [2; 3]);
        assert_eq!(f32::from_bits(visual.history_bits), 0.4);
        reg.set("r_rt_target_fps", "1000").unwrap();
        reg.set("r_local_bounce", "1").unwrap();
        let mut cfg = Config::default();
        cvars_app::sync_cfg_from_cvars(&mut cfg, &reg);
        assert_eq!(cfg.rt_profile, 2);
        assert_eq!(cfg.visual_options.target_fps, 1000);
        assert!(cfg.local_bounce);
        assert_eq!(cfg.visual_options.flags & (1 << 2), 0);
    }

    #[test]
    fn local_bounce_is_opt_in_and_independent_of_contact_effects() {
        let registry = cvars_app::new_registry();
        let mut reg = cvars_app::lock(&registry);
        assert!(!CvarValues::read(&reg).local_bounce);
        reg.set("r_local_bounce", "1").unwrap();
        let values = CvarValues::read(&reg);
        assert!(values.local_bounce);
        assert!(!values.contact_shadows && !values.contact_ao && !values.deferred);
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

    /// Plan 52 §4.1: unchanged frames do not rebuild the cvar value set
    /// (previously every frame built the full `CVarRow` list before the
    /// revision compare).
    #[test]
    fn unchanged_frames_build_nothing() {
        let registry = cvars_app::new_registry();
        let mut rt = RuntimeCvars::new(&registry);
        for _ in 0..10_000 {
            assert!(rt.poll_changes(&registry).is_none());
        }
        assert_eq!(rt.checks, 10_000);
        assert_eq!(rt.builds, 0, "no value-set rebuild on unchanged frames");
        assert_eq!(rt.applies, 0);
        assert_eq!(rt.applied_changes, 0);
    }

    /// Plan 52 §4.1: one cvar change = exactly one rebuild + one apply, then
    /// the unchanged frames return to zero work.
    #[test]
    fn single_cvar_change_applies_exactly_once() {
        let registry = cvars_app::new_registry();
        let mut rt = RuntimeCvars::new(&registry);
        assert!(rt.poll_changes(&registry).is_none());

        {
            let mut reg = cvars_app::lock(&registry);
            reg.set("r_exposure", "0.5").unwrap();
        }
        let changes = rt.poll_changes(&registry).expect("revision changed");
        assert_eq!(
            changes.changed,
            vec![("r_exposure".to_owned(), "0.5".to_owned())]
        );
        assert_eq!(changes.values.exposure, 0.5);
        assert_eq!((rt.builds, rt.applies), (1, 1));
        for _ in 0..1000 {
            assert!(rt.poll_changes(&registry).is_none());
        }
        assert_eq!((rt.builds, rt.applies), (1, 1), "no repeat work");

        // A second change is a second apply; a set to the same value does not
        // even bump the revision.
        {
            let mut reg = cvars_app::lock(&registry);
            reg.set("r_exposure", "0.5").unwrap();
            reg.set("r_fixed_time", "12.5").unwrap();
        }
        let changes = rt.poll_changes(&registry).expect("second change");
        assert_eq!(
            changes.changed,
            vec![("r_fixed_time".to_owned(), "12.5".to_owned())]
        );
        assert_eq!((rt.builds, rt.applies), (2, 2));

        // A change of an untracked cvar (`net_port` is registered, classified
        // Ignored, and not part of the runtime value set) is consumed without
        // an apply.
        {
            let mut reg = cvars_app::lock(&registry);
            reg.set("net_port", "27016").unwrap();
        }
        let changes = rt.poll_changes(&registry).expect("untracked change");
        assert!(changes.changed.is_empty());
        assert_eq!((rt.builds, rt.applies), (3, 2));
    }

    /// Plan 52 §4.1: hidden cvars keep their semantics — not visible in the
    /// tracked values, their change is consumed once and never applied.
    #[test]
    fn hidden_cvar_change_is_consumed_without_a_build_loop_or_apply() {
        use gwe_core::{CVarDef, CVarFlags, CVarKind};
        let registry = cvars_app::new_registry();
        {
            let mut reg = cvars_app::lock(&registry);
            reg.register(
                CVarDef::new("r_hidden_probe", "1", CVarKind::Bool, "hidden probe")
                    .flags(CVarFlags::new().hidden()),
            );
        }
        let mut rt = RuntimeCvars::new(&registry);
        assert_eq!(rt.value("r_hidden_probe"), None, "hidden cvar not tracked");
        assert!(cvars_app::lock(&registry)
            .list(None)
            .iter()
            .all(|row| row.name != "r_hidden_probe"));

        {
            let mut reg = cvars_app::lock(&registry);
            reg.set("r_hidden_probe", "0").unwrap();
        }
        let changes = rt.poll_changes(&registry).expect("revision changed");
        assert!(changes.changed.is_empty(), "hidden cvar is not applied");
        assert_eq!((rt.builds, rt.applies), (1, 0));
        assert!(rt.poll_changes(&registry).is_none());
        assert_eq!((rt.builds, rt.applies), (1, 0), "no rebuild loop");
        assert_eq!(rt.value("r_hidden_probe"), None);
        // The stored value did change in the registry (semantics kept).
        assert_eq!(cvars_app::lock(&registry).get("r_hidden_probe"), Some("0"));
    }

    /// Plan 52 §4.1: `apply` runs the setters once per change outside the
    /// registry lock. Skipped without a GPU device.
    #[test]
    fn apply_runs_once_per_change_and_updates_the_renderer() {
        use gwe_rhi::{DeviceDesc, RhiInstance};
        let Ok(inst) = gwe_rhi_wgpu::WgpuInstance::new() else {
            eprintln!("skip: no GPU instance");
            return;
        };
        let Ok(dev) = inst.open_device(None, &DeviceDesc::default()) else {
            eprintln!("skip: no GPU device");
            return;
        };
        let device: std::sync::Arc<dyn gwe_rhi::Device> = std::sync::Arc::from(dev);
        let Ok(mut renderer) = Renderer::new(
            device,
            gwe_render::RendererConfig {
                width: 320,
                height: 180,
                surface_format: None,
                hdr: true,
            },
        ) else {
            eprintln!("skip: renderer creation failed");
            return;
        };
        let registry = cvars_app::new_registry();
        let mut rt = RuntimeCvars::new(&registry);
        let cfg = Config::default();

        for _ in 0..100 {
            assert!(!rt.apply(&registry, &mut renderer, None, &cfg));
        }
        assert_eq!((rt.builds, rt.applies, rt.checks), (0, 0, 100));
        assert!(rt.scopes_3d);

        {
            let mut reg = cvars_app::lock(&registry);
            reg.set("r_exposure", "0.5").unwrap();
            reg.set("g_3d_scopes", "0").unwrap();
        }
        assert!(rt.apply(&registry, &mut renderer, None, &cfg));
        assert_eq!(renderer.tonemap().exposure, 0.5);
        assert!(!rt.scopes_3d);
        assert_eq!((rt.builds, rt.applies), (1, 1));
        for _ in 0..10 {
            assert!(!rt.apply(&registry, &mut renderer, None, &cfg));
        }
        assert_eq!((rt.builds, rt.applies), (1, 1), "one apply per change");

        {
            let mut reg = cvars_app::lock(&registry);
            reg.set("r_fixed_time", "12.5").unwrap();
            reg.set("r_shadows", "1").unwrap();
            reg.set("r_shadow_distance", "30").unwrap();
            reg.toggle("g_3d_scopes").unwrap();
        }
        assert!(rt.apply(&registry, &mut renderer, None, &cfg));
        assert_eq!(rt.fixed_time, Some(12.5));
        assert!(rt.scopes_3d);
        assert_eq!(renderer.shadows().max_distance, 30.0);
        assert!(!rt.apply(&registry, &mut renderer, None, &cfg));
        assert_eq!((rt.builds, rt.applies), (2, 2));
        assert_eq!(rt.applied_changes, 2 + 4);

        // Plan 68 §7 W1: the water mode cvar goes through the atomic mode
        // switch; the log/status report the effective mode, and the repeated
        // value is idempotent.
        assert_eq!(renderer.water_mode(), WaterMode::Xray);
        assert_eq!(renderer.water_status().effective, WaterMode::Xray);
        // `water_high_active` also requires the water branch itself.
        renderer.set_water(true);
        {
            let mut reg = cvars_app::lock(&registry);
            reg.set("r_water_mode", "high").unwrap();
        }
        assert!(rt.apply(&registry, &mut renderer, None, &cfg));
        let high = renderer.water_status();
        assert_eq!(high.requested, WaterMode::High);
        assert_eq!(high.effective, WaterMode::High, "high became effective");
        assert!(renderer.water_high_active());
        assert!(high.error.is_none());
        assert!(!rt.apply(&registry, &mut renderer, None, &cfg));
        assert_eq!(renderer.water_mode(), WaterMode::High, "repeat is idempotent");
        {
            let mut reg = cvars_app::lock(&registry);
            reg.set("r_water_mode", "xray").unwrap();
        }
        assert!(rt.apply(&registry, &mut renderer, None, &cfg));
        let xray = renderer.water_status();
        assert_eq!(xray.requested, WaterMode::Xray);
        assert_eq!(xray.effective, WaterMode::Xray);
        assert!(!renderer.water_high_active());
        assert_eq!(renderer.water_high_bytes(), 0);
    }
}
