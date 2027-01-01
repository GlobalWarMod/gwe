//! CVars wiring of the application (plan 40): the one shared registry, the
//! CLI → cvar mapping recorded by `parse_args_from` (`Config::cli_cvars`) and
//! `--cvar name=value` entries, the archive file
//! (`<root>/appdata/gwe_settings.ltx`), syncing the parsed [`Config`] from the
//! effective cvar values, and the cloud overrides derived from the cloud
//! cvars (shared by the start-up configuration and the runtime apply).
//!
//! Precedence: **CLI (`--flag`, `--cvar`) > archive file > default** (a
//! preset file fills only the settings not given on the CLI; an archive
//! value overrides the preset unless the flag was passed, see
//! `docs/console.md`).

use std::path::PathBuf;

use gwe_core::{register_engine_cvars, CVarKind, CVars, SharedCVars};
use gwe_render::{CloudOverrides, CloudQuality, TonemapMode, WaterMode, WeatherFxMode};
use gwe_ui::OverlayMode;

use super::Config;

/// Archive path relative to `--root`.
pub const SETTINGS_FILE: &str = "appdata/gwe_settings.ltx";
/// Console history path relative to `--root`.
pub const HISTORY_FILE: &str = "appdata/gwe_console_history.txt";
/// Console log ring buffer size (lines).
pub const CONSOLE_LOG_LINES: usize = 512;
/// Maximum UTF-8 byte length of one `Weather/Time` string value (plan 68
/// D2): the single byte limit shared by the save codec (`save_app::meta`
/// reads and writes at most this many bytes per value) and the
/// `r_weather_dynamic_state` cvar (`CVarKind::StrBytes` counts UTF-8 bytes),
/// so a cvar value always fits the slot field it is saved into.
pub const WEATHER_VALUE_MAX_BYTES: usize = 512;

/// `<root>/appdata/gwe_settings.ltx`.
pub fn settings_path(root: &str) -> PathBuf {
    PathBuf::from(root).join(SETTINGS_FILE)
}

/// `<root>/appdata/gwe_console_history.txt`.
pub fn history_path(root: &str) -> PathBuf {
    PathBuf::from(root).join(HISTORY_FILE)
}

// The index of each switch is its bit in Renderer::set_visual_options.
pub(super) const VISUAL_SWITCHES: &[(&str, bool, &str)] = &[
    ("r_pcss", true, "Contact-hardening shadow filtering"),
    ("r_rt_soft", false, "Ray-traced soft shadows"),
    ("r_ssgi", false, "Screen-space indirect lighting"),
    ("r_rt_gi", false, "Ray-traced indirect lighting"),
    ("r_rt_reflections", false, "Ray-traced reflections"),
    ("r_rt_lamps", false, "Trace additional local lights"),
    ("r_rt_npc", true, "Include NPCs in ray tracing"),
    ("r_rt_temporal", false, "Temporal filtering for ray tracing"),
    ("r_terrain_detail", true, "Enhanced terrain detail"),
    ("r_rt_temporal_reactive", false, "Filter moving RT history by subpixel position, depth and color"),
    ("r_terrain_variation", false, "Vary terrain grain across distances and sharpen near ground"),
    ("r_sky_horizon", true, "Project X-Ray weather cube side faces above the horizon"),
    ("r_cloud_relief", true, "Wind-driven cloud relief and translucent shadows from all decks"),
    ("r_cloud_volume", false, "Integrate cumulus depth along the sky ray at high cloud quality"),
    ("r_sky_clear", true, "Replace painted weather clouds with a clear sky outside legacy mode"),
    ("r_water_clouds", true, "Reflect procedural clouds on X-Ray and high water"),
    ("r_encode_primary_inline", false, "Record Primary on the caller while workers record other views"),
    ("r_floor_probe_cache", true, "Reuse exact static floor lighting at unchanged NPC positions"),
    ("r_rain_share_views", true, "Build and upload rain streaks once per camera position in a frame"),
    ("r_shadow_share_views", true, "Reuse current primary cascades for a contained, aligned multi-view lens"),
];

pub(super) const RAY_CONTROLS: &[(&str, &str, CVarKind, &str)] = &[
    ("r_material_pbr", "0", CVarKind::Bool, "Deferred GGX sun and flashlight response for world materials"),
    ("r_rt_geometry_debug", "0", CVarKind::Int { min: 0, max: 2 }, "Visualize RT hits: off, NPCs, moving objects"),
    ("r_rt_npc_geometry", "0", CVarKind::Bool, "Skin nearby opaque NPC triangles for ray tracing"),
    ("r_rt_npc_distance", "6", CVarKind::Float { min: 1.0, max: 24.0 }, "Maximum distance for skinned ray geometry in metres"),
    ("r_rt_dynamic_objects", "0", CVarKind::Bool, "Trace moving doors and physics meshes"),
    ("r_rt_gi_dynamic", "0", CVarKind::Bool, "Evaluate local light at indirect hits"),
    ("r_rt_gi_surface", "0", CVarKind::Bool, "Sample visible indirect hits from the G-buffer"),
    ("r_rt_gi_second_strength", "1", CVarKind::Float { min: 0.0, max: 2.0 }, "Second diffuse bounce gain, zero skips the secondary ray"),
    ("r_rt_gi_bounces", "1", CVarKind::Int { min: 0, max: 2 }, "Maximum diffuse ray bounces"),
    ("r_shadow_radius", "1", CVarKind::Float { min: 0.0, max: 4.0 }, "Local emitter radius multiplier"),
    ("r_rt_shadow_filter", "0", CVarKind::Bool, "Refine partial visibility across the flashlight lens"),
    ("r_shadow_isolation", "0", CVarKind::Bool, "Limit occlusion to the shadowed lamp contribution"),
    ("r_rt_reflection_temporal", "0", CVarKind::Bool, "Accumulate reflection radiance with receiver and hit depth validation"),
    ("r_rt_reflection_hybrid", "0", CVarKind::Bool, "Try screen-space reflections before tracing opaque surfaces"),
    ("r_rt_reflection_roughness", "0", CVarKind::Float { min: 0.0, max: 2.0 }, "Gloss-dependent reflection filtering"),
    ("r_rt_motion_vectors", "0", CVarKind::Bool, "Reproject nearby skinned receivers using bone motion"),
    ("r_rt_resolution_scale", "1", CVarKind::Float { min: 0.5, max: 1.0 }, "Diffuse ray buffer linear resolution"),
    ("r_rt_checkerboard", "0", CVarKind::Bool, "Interleave diffuse ray samples across alternate rows"),
    ("r_contact_fine", "0", CVarKind::Bool, "Resolve close contacts using a pixel-scaled receiver bias"),
    ("r_rt_history_guard", "0", CVarKind::Float { min: 0.0, max: 1.0 }, "Reject stale GI and reflection history on moving or relit surfaces"),
    ("r_rt_gi_edge_guard", "0", CVarKind::Bool, "Attenuate poorly supported indirect samples near silhouettes"),
    ("r_rt_gi_fast_half", "0", CVarKind::Bool, "Skip zero-weight GI samples at exact half resolution"),
    ("r_rt_denoiser", "0", CVarKind::Bool, "Depth-guided reconstruction of diffuse rays"),
    ("r_rt_budget_guard", "0", CVarKind::Bool, "React to sustained RT overload and back off failed quality increases"),
    ("r_rt_budget_profile", "0", CVarKind::Int { min: 0, max: 3 }, "Adaptive RT quality: range only, balanced, preserve reflections, preserve diffuse GI"),
    ("r_rt_budget_ms", "0", CVarKind::Float { min: 0.0, max: 16.0 }, "Primary Lighting GPU budget in ms, zero disables this limit"),
    ("r_volumetric_lights", "0", CVarKind::Int { min: 0, max: 3 }, "Volumetric lights: off, low, high or high with shadowed sunlight"),
    ("r_volumetric_ground_mist", "0", CVarKind::Float { min: 0.0, max: 1.0 }, "Height-dependent scattering around lamps and the flashlight"),
    ("r_volumetric_density", "1", CVarKind::Float { min: 0.0, max: 2.0 }, "Volumetric scattering density multiplier"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct VisualOptions {
    pub impact_profiles: bool,
    pub smoke_flash: bool,
    pub dynamic_model_light: bool,
    pub advanced: gwe_render::renderer::RayOptions,
    pub flags: u32,
    pub target_fps: u32,
    pub detail: [u32; 3],
    pub strength: [u32; 2],
    pub history_bits: u32,
    pub sky: gwe_render::celestial::SkyControls,
    pub cloud_brightness: f32,
    pub tree_wind: f32,
    pub branch_wind: f32,
    pub branch_spring: f32,
    pub convection: gwe_render::clouds_profile::CloudConvection,
}

impl VisualOptions {
    pub fn read(reg: &CVars) -> Self {
        let mut flags = 0;
        for (bit, &(name, default, _)) in VISUAL_SWITCHES.iter().enumerate() {
            if reg.get_bool(name).unwrap_or(default) {
                flags |= 1 << bit;
            }
        }
        Self {
            flags,
            impact_profiles: reg.get_bool("r_impact_profiles").unwrap_or(false),
            smoke_flash: reg.get_bool("r_smoke_flash").unwrap_or(false),
            dynamic_model_light: reg.get_bool("r_dynamic_model_light").unwrap_or(false),
            detail: ["r_rt_npc_detail", "r_rt_gi_quality", "r_rt_reflection_quality"]
                .map(|name| reg.get_i32(name).unwrap_or(1) as u32),
            strength: ["r_rt_gi_strength", "r_rt_reflection_strength"]
                .map(|name| (reg.get_f32(name).unwrap_or(1.0) * 20.0).round() as u32),
            advanced: gwe_render::renderer::RayOptions {
                material_pbr: reg.get_bool("r_material_pbr").unwrap_or(false),
                geometry_debug: reg.get_i32("r_rt_geometry_debug").unwrap_or(0) as u32,
                npc_geometry: reg.get_bool("r_rt_npc_geometry").unwrap_or(false),
                npc_distance: reg.get_f32("r_rt_npc_distance").unwrap_or(6.0),
                dynamic_objects: reg.get_bool("r_rt_dynamic_objects").unwrap_or(false),
                gi_surface: reg.get_bool("r_rt_gi_surface").unwrap_or(false),
                gi_dynamic: reg.get_bool("r_rt_gi_dynamic").unwrap_or(false),
                gi_second_strength: reg.get_f32("r_rt_gi_second_strength").unwrap_or(1.0),
                gi_bounces: reg.get_i32("r_rt_gi_bounces").unwrap_or(1) as u32,
                shadow_radius: reg.get_f32("r_shadow_radius").unwrap_or(1.0),
                shadow_filter: reg.get_bool("r_rt_shadow_filter").unwrap_or(false),
                shadow_isolation: reg.get_bool("r_shadow_isolation").unwrap_or(false),
                reflection_temporal: reg.get_bool("r_rt_reflection_temporal").unwrap_or(false),
                reflection_hybrid: reg.get_bool("r_rt_reflection_hybrid").unwrap_or(false),
                roughness: reg.get_f32("r_rt_reflection_roughness").unwrap_or(0.0),
                motion_vectors: reg.get_bool("r_rt_motion_vectors").unwrap_or(false),
                resolution_scale: reg.get_f32("r_rt_resolution_scale").unwrap_or(1.0),
                checkerboard: reg.get_bool("r_rt_checkerboard").unwrap_or(false),
                contact_fine: reg.get_bool("r_contact_fine").unwrap_or(false),
                history_guard: reg.get_f32("r_rt_history_guard").unwrap_or(0.0),
                gi_edge_guard: reg.get_bool("r_rt_gi_edge_guard").unwrap_or(false),
                gi_fast_half: reg.get_bool("r_rt_gi_fast_half").unwrap_or(false),
                denoiser: reg.get_bool("r_rt_denoiser").unwrap_or(false),
                budget_guard: reg.get_bool("r_rt_budget_guard").unwrap_or(false),
                budget_profile: reg.get_i32("r_rt_budget_profile").unwrap_or(0) as u32,
                budget_ms: reg.get_f32("r_rt_budget_ms").unwrap_or(0.0),
                volume: reg.get_i32("r_volumetric_lights").unwrap_or(0) as u32,
                ground_mist: reg.get_f32("r_volumetric_ground_mist").unwrap_or(0.0),
                density: reg.get_f32("r_volumetric_density").unwrap_or(1.0),
            },
            sky: gwe_render::celestial::SkyControls {
                stars: reg.get_f32("r_sky_stars").unwrap_or(1.0),
                moon: reg.get_f32("r_sky_moon").unwrap_or(1.0),
                phase: reg.get_f32("r_moon_phase").unwrap_or(0.5),
                twilight: reg.get_f32("r_sky_twilight").unwrap_or(1.0),
                palette: reg.get_f32("r_sky_palette").unwrap_or(-1.0),
                surge: reg.get_f32("r_surge_light").unwrap_or(1.0),
                day: reg.get_f32("r_sky_day").unwrap_or(-1.0),
                milky: reg.get_f32("r_sky_milky_way").unwrap_or(0.6),
                twinkle: reg.get_f32("r_sky_twinkle").unwrap_or(0.25),
                scattering: reg.get_f32("r_sky_scattering").unwrap_or(1.0),
                haze: reg.get_f32("r_sky_haze").unwrap_or(1.0),
                moon_path: reg.get_f32("r_water_moon_path").unwrap_or(1.0),
                water_stars: reg.get_f32("r_water_stars").unwrap_or(1.0),
                water_ripples: reg.get_f32("r_water_ripples").unwrap_or(1.0),
                surge_front: reg.get_f32("r_surge_front").unwrap_or(1.0),
                surge_arcs: reg.get_f32("r_surge_arcs").unwrap_or(1.0),
                surge_blend: reg.get_f32("r_surge_blend").unwrap_or(1.0),
                cell_scale: reg.get_f32("r_cloud_cell_scale").unwrap_or(0.62),
                shadow_edge: reg.get_f32("r_cloud_shadow_edge").unwrap_or(0.58),
                shadow_debug: reg.get_f32("r_cloud_shadow_debug").unwrap_or(0.0),
                moon_shadow: reg.get_f32("r_cloud_moon_shadow").unwrap_or(1.0),
                front: reg.get_f32("r_cloud_front").unwrap_or(0.0),
                front_width: reg.get_f32("r_cloud_front_width").unwrap_or(1500.0),
                front_speed: reg.get_f32("r_cloud_front_speed").unwrap_or(1.0),
                front_offset: reg.get_f32("r_cloud_front_offset").unwrap_or(0.0),
                water_refraction: reg.get_f32("r_water_refraction").unwrap_or(0.0),
                water_shallow: reg.get_f32("r_water_shallow").unwrap_or(0.0),
                water_swell: reg.get_f32("r_water_swell").unwrap_or(0.0),
                water_displacement: reg.get_f32("r_water_displacement").unwrap_or(0.0),
                water_rain_rings: reg.get_f32("r_water_rain_rings").unwrap_or(0.0),
                water_rt_resolve: reg.get_f32("r_water_rt_resolve").unwrap_or(0.0),
                water_rt_debug: reg.get_f32("r_water_rt_debug").unwrap_or(0.0),
                rain_dynamic_cover: reg.get_f32("r_rain_dynamic_cover").unwrap_or(0.0),
                cloud_rejection: reg.get_f32("r_cloud_rejection").unwrap_or(0.0),
                cloud_stop_stability: reg.get_f32("r_cloud_stop_stability").unwrap_or(1.0),
                cloud_time_response: reg.get_f32("r_cloud_time_response").unwrap_or(1.0),
                water_impacts: reg.get_f32("r_water_impacts").unwrap_or(0.0),
                water_rt: reg.get_f32("r_water_rt").unwrap_or(0.0),
                water_reflection_fade: reg.get_f32("r_water_reflection_fade").unwrap_or(0.0),
                cloud_structure: reg.get_f32("r_cloud_structure").unwrap_or(0.0),
                cloud_scatter: reg.get_f32("r_cloud_scatter").unwrap_or(0.0),
                cloud_temporal: reg.get_f32("r_cloud_temporal").unwrap_or(0.0),
                sky_lut: reg.get_f32("r_sky_lut").unwrap_or(0.0),
                sky_multiscatter: reg.get_f32("r_sky_multiscatter").unwrap_or(0.0),
                aerial_perspective: reg.get_f32("r_aerial_perspective").unwrap_or(0.0),
                fog_volume: reg.get_f32("r_fog_volume").unwrap_or(0.0),
                terrain_stochastic: reg.get_f32("r_terrain_stochastic").unwrap_or(0.0),
                terrain_relief: reg.get_f32("r_terrain_relief").unwrap_or(0.0),
                wet_patches: reg.get_f32("r_wet_patches").unwrap_or(1.0),
                puddle_runoff: reg.get_f32("r_puddle_runoff").unwrap_or(1.0),
                puddle_dynamic: reg.get_f32("r_puddle_dynamic").unwrap_or(1.0) >= 0.5,
                puddle_layers: reg.get_f32("r_puddle_layers").unwrap_or(0.0) >= 0.5,
                puddle_async_update: reg.get_f32("r_puddle_async_update").unwrap_or(1.0) >= 0.5,
                puddle_spill: reg.get_f32("r_puddle_spill").unwrap_or(0.0) >= 0.5,
                puddle_depth: reg.get_f32("r_puddle_depth").unwrap_or(0.0),
                puddle_shelter: reg.get_f32("r_puddle_shelter").unwrap_or(0.0),
                rain_splashes: reg.get_f32("r_rain_splashes").unwrap_or(0.0),
                rain_slant: reg.get_f32("r_rain_slant").unwrap_or(0.0),
                wet_drying: reg.get_f32("r_wet_drying").unwrap_or(0.0),
                puddle_fill_time: reg.get_f32("r_puddle_fill_time").unwrap_or(12.0),
                puddle_evaporation_time: reg.get_f32("r_puddle_evaporation_time").unwrap_or(45.0),
            },
            convection: gwe_render::clouds_profile::CloudConvection {
                enabled: reg.get_bool("r_cloud_physics").unwrap_or(true),
                humidity: reg.get_f32("r_cloud_humidity").unwrap_or(0.6),
                updraft: reg.get_f32("r_cloud_updraft").unwrap_or(1.0),
            },
            cloud_brightness: reg.get_f32("r_cloud_brightness").unwrap_or(1.0),
            tree_wind: reg.get_f32("r_tree_wind").unwrap_or(1.0),
            branch_wind: reg.get_f32("r_branch_wind").unwrap_or(1.0),
            branch_spring: reg.get_f32("r_branch_spring").unwrap_or(1.0),
            history_bits: reg.get_f32("r_rt_history_weight").unwrap_or(0.65).to_bits(),
            target_fps: reg.get_i32("r_rt_target_fps").unwrap_or(60) as u32,
        }
    }

    pub fn apply(self, renderer: &mut gwe_render::Renderer) {
        renderer.set_visual_options(self.flags, self.target_fps);
        renderer.set_combat_fx_profiles(self.impact_profiles, self.smoke_flash);
        renderer.set_dynamic_model_light(self.dynamic_model_light);
        renderer.set_cloud_brightness(self.cloud_brightness);
        renderer.set_tree_wind(self.tree_wind);
        renderer.set_branch_wind(self.branch_wind);
        renderer.set_branch_spring(self.branch_spring);
        renderer.set_cloud_convection(self.convection);
        renderer.set_sky_controls(self.sky);
        renderer.set_ray_options(self.advanced);
        renderer.set_ray_strength(self.strength);
        renderer.set_ray_npc_detail(self.detail[0]);
        renderer.set_indirect_options([self.detail[1], self.detail[2]], f32::from_bits(self.history_bits));
    }
}

fn register_visual_cvars(reg: &mut CVars) {
    use gwe_core::{CVarDef, CVarFlags};
    let archive = CVarFlags::new().archive();
    reg.register(CVarDef::new(
        "r_body_sole_probes", "0", CVarKind::Bool,
        "Sample heel and toe support, plant flat soles and account for packed snow",
    ).flags(archive));
    for (name, description) in [
        ("r_impact_profiles", "Distinct motion and silhouettes for bullet impacts by material"),
        ("r_smoke_flash", "Nearby muzzle flashes illuminate lingering muzzle smoke"),
    ] {
        reg.register(CVarDef::new(name, "0", CVarKind::Bool, description).flags(archive));
    }
    reg.register(CVarDef::new("r_dynamic_model_light", "0", CVarKind::Bool,
        "Sample baked local lighting for moving models in underground deferred views").flags(archive));
    reg.register(CVarDef::new("r_npc_face_material", "1", CVarKind::Bool,
        "Bind the separate NPC face texture at level load when available").flags(archive));
    reg.register(CVarDef::new("g_swim_sound", "1", CVarKind::Bool, "Swimming sounds").flags(archive));
    reg.register(CVarDef::new("g_swim_sound_volume", "1", CVarKind::Float { min: 0.0, max: 1.0 }, "Swimming sound volume").flags(archive));
    reg.register(CVarDef::new("g_step_length", "1.1", CVarKind::Float { min: 1., max: 2.2 },
        "Metres per walking contact, synchronized with gait, footsteps and snow").flags(archive));
    reg.register(CVarDef::new("r_tree_wind", "1", CVarKind::Float { min: 0.0, max: 3.0 },
        "Tree canopy wind strength, zero disables sway").flags(archive));
    reg.register(CVarDef::new("r_branch_wind", "1", CVarKind::Float { min: 0.0, max: 3.0 },
        "Local branch and bush wind strength within canopy sway").flags(archive));
    reg.register(CVarDef::new("r_branch_spring", "1", CVarKind::Float { min: 0.0, max: 1.0 },
        "Blend from procedural branch movement to a damped wind spring").flags(archive));
    for &(name, default, kind, help) in RAY_CONTROLS {
        reg.register(CVarDef::new(name, default, kind, help).flags(archive));
    }
    for (name, help) in [
        ("r_rt_npc_detail", "Detailed NPC ray proxies within 3, 6 or 12 metres"),
        ("r_rt_gi_quality", "Static indirect light rays per pixel: 0, 1 or 3"),
        ("r_rt_reflection_quality", "Reflection lighting: baked, direct or shadowed"),
    ] {
        reg.register(CVarDef::new(name, "1", CVarKind::Int { min: 0, max: 2 }, help).flags(archive));
    }
    for (name, max, help) in [
        ("r_rt_gi_strength", 4.0, "Static ray bounce strength in 0.05 steps"),
        ("r_rt_reflection_strength", 2.0, "Ray reflection strength in 0.05 steps"),
    ] {
        reg.register(CVarDef::new(name, "1", CVarKind::Float { min: 0.0, max }, help).flags(archive));
    }
    for (name, value, min, max, help) in [
        ("r_sky_day", "-1", -1.0, 364.0, "Calendar day from January 1, negative keeps the fixed winter sky"),
        ("r_sky_milky_way", "0.6", 0.0, 2.0, "Milky Way brightness at night"),
        ("r_sky_twinkle", "0.25", 0.0, 2.0, "Star scintillation strength"),
        ("r_sky_scattering", "1", 0.0, 2.0, "Atmospheric scattering strength"),
        ("r_sky_haze", "1", 0.0, 2.0, "Aerosol haze multiplier"),
        ("r_water_moon_path", "1", 0.0, 2.0, "Moon glitter strength on water"),
        ("r_water_stars", "1", 0.0, 2.0, "Reflected star brightness"),
        ("r_water_ripples", "1", 0.0, 2.0, "Fine wind ripples on water"),
        ("r_surge_front", "1", 0.0, 2.0, "Surge front strength"),
        ("r_surge_arcs", "1", 0.0, 2.0, "Surge electrical arc intensity"),
        ("r_surge_blend", "1", 0.0, 1.0, "Fraction of the key interval used to blend event skies"),
        ("r_cloud_cell_scale", "0.62", 0.25, 2.0, "Fair-weather cloud size relative to the clear profile"),
        ("r_cloud_shadow_edge", "0.58", 0.2, 2.0, "Cloud penumbra width relative to the density transition"),
        ("r_cloud_shadow_debug", "0", 0.0, 1.0, "Show the cloud shadow footprint on visible world surfaces"),
        ("r_cloud_moon_shadow", "1", 0.0, 1.0, "Local moonlight occlusion by cloud decks"),
        ("r_cloud_front", "0", 0.0, 1.0, "Moving weather front strength"),
        ("r_cloud_front_width", "1500", 250.0, 6000.0, "Half-width of the cloud front in metres"),
        ("r_cloud_front_speed", "1", 0.0, 4.0, "Weather front speed relative to wind"),
        ("r_cloud_front_offset", "0", -50000.0, 50000.0, "Initial cloud front position downwind in metres"),
        ("r_water_refraction", "0", 0.0, 1.0, "Depth-tested refraction on high water"),
        ("r_water_shallow", "0", 0.0, 1.0, "Transmission in shallow water"),
        ("r_water_swell", "0", 0.0, 1.0, "Wind-driven Gerstner wave slopes"),
        ("r_water_displacement", "0", 0.0, 1.0, "Displace the high water mesh along the wind waves"),
        ("r_water_rain_rings", "0", 0.0, 1.0, "Highlight expanding rain wavelets on high water"),
        ("r_water_rt_resolve", "0", 0.0, 1.0, "Resolve low-confidence water reflections from static ray hits"),
        ("r_water_rt_debug", "0", 0.0, 1.0, "Show water reflection sources on the primary view"),
        ("r_rain_dynamic_cover", "0", 0.0, 1.0, "Shelter wet surfaces from rain under moving objects"),
        ("r_cloud_stop_stability", "1", 0.0, 1.0, "Stabilize the first stationary cloud sample after a long frame"),
        ("r_cloud_time_response", "1", 0.0, 1.0, "Adapt cloud history to elapsed time and changing wind"),
        ("r_cloud_rejection", "0", 0.0, 1.0, "Reject stale cloud history during camera and wind motion"),
        ("r_water_impacts", "0", 0.0, 1.0, "Rain rings and player wakes on water"),
        ("r_water_rt", "0", 0.0, 1.0, "Ray-query fallback for off-screen water reflections"),
        ("r_water_reflection_fade", "0", 0.0, 1.0, "Roughness and edge-aware water SSR fallback"),
        ("r_cloud_structure", "0", 0.0, 1.0, "Three-dimensional cloud erosion"),
        ("r_cloud_scatter", "0", 0.0, 1.0, "Light scattering in cumuliform clouds"),
        ("r_cloud_temporal", "0", 0.0, 1.0, "Reuse the primary view cloud history"),
        ("r_sky_lut", "0", 0.0, 1.0, "Atmospheric transmittance lookup"),
        ("r_sky_multiscatter", "0", 0.0, 1.0, "Multiple scattering of daylight"),
        ("r_aerial_perspective", "0", 0.0, 1.0, "Atmospheric colour on distant geometry"),
        ("r_fog_volume", "0", 0.0, 1.0, "Patchy low mist around the height fog base (0 m when height fog is off)"),
        ("r_terrain_stochastic", "0", 0.0, 1.0, "Blend offset patches of the terrain detail texture"),
        ("r_terrain_relief", "0", 0.0, 1.0, "Filtered local terrain relief"),
        ("r_wet_patches", "1", 0.0, 1.0, "World-space puddles on level surfaces and a drained wet film on slopes"),
        ("r_puddle_runoff", "1", 0.0, 1.0, "Blend puddles towards runoff and pooling in terrain depressions (requires r_wet_patches)"),
        ("r_puddle_dynamic", "1", 0.0, 1.0, "Simulate downhill puddle flow, rainfall and evaporation (requires r_puddle_runoff and r_wet_patches)"),
        ("r_puddle_depth", "0", 0.0, 1.0, "Show dynamic puddle depth, receding edges and reflections"),
        ("r_puddle_layers", "0", 0.0, 1.0, "Simulate separate ground and elevated runoff (requires r_puddle_dynamic)"),
        ("r_puddle_async_update", "1", 0.0, 1.0, "Parallel runoff and bounded uploads (0: serial, full maps)"),
        ("r_puddle_spill", "0", 0.0, 1.0, "Drain elevated runoff over edges onto exposed ground (requires r_puddle_layers)"),
        ("r_puddle_shelter", "0", 0.0, 1.0, "Retain runoff at shelter edges and limit puddle filling beneath moving cover"),
        ("r_rain_splashes", "0", 0.0, 1.0, "Close raindrop splashes on exposed ground"),
        ("r_rain_slant", "0", 0.0, 1.0, "Wind exposure of wet surfaces"),
        ("r_wet_drying", "0", 0.0, 1.0, "Sun and wind dependent evaporation"),
        ("r_puddle_fill_time", "12", 0.0, 600.0, "Seconds to fill puddles at full rain intensity, zero applies immediately"),
        ("r_puddle_evaporation_time", "45", 0.0, 600.0, "Seconds for full puddles to evaporate in dry weather, zero applies immediately"),
        ("r_sky_stars", "1", 0., 3., "Night star brightness, zero skips the star field"),
        ("r_sky_moon", "1", 0., 2., "Moon disk and outdoor moonlight strength"),
        ("r_moon_phase", "0.5", 0., 1., "Lunar phase from new through full (0.5) to new"),
        ("r_sky_twilight", "1", 0., 2., "Atmospheric dawn and dusk tint strength"),
        ("r_sky_palette", "-1", -1., 1., "Twilight palette from amber to violet, negative follows weather"),
        ("r_surge_light", "1", 0., 2., "Outdoor red light during a blowout"),
    ] {
        reg.register(CVarDef::new(name, value, CVarKind::Float { min, max }, help).flags(archive));
    }
    reg.register(CVarDef::new("r_cloud_physics", "1", CVarKind::Bool,
        "Derive convective cloud base, thickness and evolution from humidity and solar heating").flags(archive));
    reg.register(CVarDef::new("r_cloud_humidity", "0.6",
        CVarKind::Float { min: 0.05, max: 1.0 }, "Relative humidity of the cloud-forming air mass").flags(archive));
    reg.register(CVarDef::new("r_cloud_updraft", "1",
        CVarKind::Float { min: 0.0, max: 3.0 }, "Cloud updraft multiplier in daytime heating").flags(archive));
    reg.register(CVarDef::new("r_cloud_brightness", "1",
        CVarKind::Float { min: 0.25, max: 2.0 }, "Procedural cloud radiance, independent of opacity").flags(archive));
    reg.register(CVarDef::new("r_rt_history_weight", "0.65",
        CVarKind::Float { min: 0.0, max: 0.9 }, "Maximum temporal history weight").flags(archive));
    for &(name, enabled, help) in VISUAL_SWITCHES {
        let default = if enabled { "1" } else { "0" };
        reg.register(CVarDef::new(name, default, CVarKind::Bool, help).flags(archive));
    }
    reg.register(CVarDef::new(
        "r_rt_target_fps", "60", CVarKind::Int { min: 60, max: 1000 },
        "Frame rate target for the ray tracing budget",
    ).flags(archive));
    let profile = match gwe_rhi_wgpu::default_rt_profile() {
        1 => "1",
        2 => "2",
        3 => "3",
        _ => "0",
    };
    reg.register(CVarDef::new(
        "r_rt_profile", profile, CVarKind::Int { min: 0, max: 3 },
        "Ray tracing profile (0 off, 1 performance, 2 quality, 3 experimental, restart required)",
    ).flags(archive.no_runtime()));
}

/// Fresh shared registry with the built-in engine cvars (`register_engine_cvars`)
/// plus the app-level save cvars (`save_autosave`) and the weather
/// integration cvars (`r_weather_visual*`, `r_weather_dynamic*`).
pub fn new_registry() -> SharedCVars {
    use gwe_core::{CVarDef, CVarFlags};
    let mut registry = CVars::new();
    register_engine_cvars(&mut registry);
    register_visual_cvars(&mut registry);
    register_save_cvars(&mut registry);
    registry.register(
        gwe_core::CVarDef::new(
            "world_preload_neighbors",
            "1",
            CVarKind::Int { min: 0, max: 2 },
            "Preload adjacent levels (0 = off, 1 = one destination, 2 = all within budget)",
        )
        .flags(gwe_core::CVarFlags::new().archive()),
    );
    for (name, default, min, max, help) in [
        ("hud_fov", "52", 30.0, 110.0, "Vertical weapon and hands FOV in degrees"),
        ("hud_offset_z", "-0.09", -0.15, 0.30, "Equipment offset in metres, positive forward"),
    ] {
        registry.register(
            gwe_core::CVarDef::new(name, default, CVarKind::Float { min, max }, help)
                .flags(gwe_core::CVarFlags::new().archive()),
        );
    }
    registry.register(CVarDef::new(
        "weapon_suppressor_attached", "1", CVarKind::Bool,
        "Attach the suppressor selected with --weapon-suppressor",
    ));
    registry.register(CVarDef::new(
        "camera_shot_shake", "70", CVarKind::Int { min: 0, max: 100 },
        "First-person firing camera shake in percent",
    ).flags(CVarFlags::new().archive()));
    registry.register(CVarDef::new(
        "accessibility_reduced_motion", "0", CVarKind::Bool,
        "Reduce decorative camera motion",
    ).flags(CVarFlags::new().archive()));
    registry.register(CVarDef::new(
        "audio_flyby_volume", "100", CVarKind::Int { min: 0, max: 100 },
        "Bullet flyby volume in percent",
    ).flags(CVarFlags::new().archive()));
    registry.register(CVarDef::new(
        "audio_blast_muffle", "1", CVarKind::Bool,
        "Temporarily lower environmental audio after nearby blasts",
    ).flags(CVarFlags::new().archive()));
    registry.register(CVarDef::new(
        "audio_npc_shot_voices", "12", CVarKind::Int { min: 0, max: 24 },
        "Maximum concurrent NPC shot voices",
    ).flags(CVarFlags::new().archive()));
    registry.register(CVarDef::new(
        "audio_npc_step_voices", "6", CVarKind::Int { min: 0, max: 16 },
        "Maximum concurrent NPC footstep voices including secondary layers",
    ).flags(CVarFlags::new().archive()));
    register_weather_cvars(&mut registry);
    std::sync::Arc::new(std::sync::Mutex::new(registry))
}

/// Sample alongside the frame cap so console changes take effect next frame.
pub fn world_preload_neighbors(registry: &CVars) -> u8 {
    registry.get_i32("world_preload_neighbors").unwrap_or(1) as u8
}

/// Registers the application save cvars: `save_autosave` (seconds, `0` =
/// off, `0..=3600`, archived).
pub fn register_save_cvars(registry: &mut CVars) {
    use gwe_core::{CVarDef, CVarFlags, CVarKind};
    registry.register(
        CVarDef::new(
            "save_autosave",
            "0.0",
            CVarKind::Float { min: 0.0, max: 3600.0 },
            "Autosave interval in seconds (0 = off)",
        )
        .flags(CVarFlags::new().archive()),
    );
}

/// Registers the weather integration cvars (plan 38 §2 remaining phase):
/// visual v2 settings (`r_weather_visual`, `r_weather_fog*`,
/// `r_weather_wet`, `r_weather_rain_layers`, `r_weather_gust*`) and dynamic
/// weather (`r_weather_dynamic`, seed, hold/blend), all archived except the
/// runtime machine state (`r_weather_dynamic_state`, carried by saves in the
/// `Weather/Time` section). Automatic wetness is on by default. Dynamic weather stays off.
pub fn register_weather_cvars(registry: &mut CVars) {
    crate::climate::register(registry);
    use gwe_core::{CVarDef, CVarFlags, CVarKind};
    // A one-shot event is never persisted in the settings archive.
    registry.register(CVarDef::new("r_weather_effect", "off", CVarKind::Str { max_len: 96 },
        "Play a weather effect by LTX stem, optionally followed by :section, or off to restore weather"));
    let arch = || CVarFlags::new().archive();
    let mut def = |name: &'static str,
                   default: &'static str,
                   kind: CVarKind,
                   help: &'static str| {
        registry.register(CVarDef::new(name, default, kind, help).flags(arch()));
    };
    def(
        "r_weather_visual",
        "1",
        CVarKind::Bool,
        "Weather visual v2 master switch (height fog, wet surfaces, 2nd rain layer, gusts)",
    );
    def(
        "r_weather_fog",
        "0",
        CVarKind::Bool,
        "Height fog (with r_weather_visual)",
    );
    def(
        "r_weather_fog_density",
        "0.0",
        CVarKind::Float { min: 0.0, max: 1.0 },
        "Height fog density at base height 1/m (0 = auto from the weather fog_density/fog_distance)",
    );
    def(
        "r_weather_fog_falloff",
        "0.12",
        CVarKind::Float { min: 0.0, max: 10.0 },
        "Height fog exponential falloff 1/m",
    );
    def(
        "r_weather_fog_base",
        "0.0",
        CVarKind::Float { min: -1000.0, max: 5000.0 },
        "Height fog base height in metres",
    );
    def(
        "r_weather_fog_top",
        "300.0",
        CVarKind::Float { min: -1000.0, max: 10000.0 },
        "Height fog top height clamp in metres",
    );
    def(
        "r_weather_wet",
        "-1.0",
        CVarKind::Float { min: -1.0, max: 1.0 },
        "Wet surface factor (-1 = auto from weather rain_density, 0..1 explicit)",
    );
    def(
        "r_weather_rain_layers",
        "1",
        CVarKind::Int { min: 1, max: 2 },
        "Rain layers: 1 legacy single layer, 2 near streaks + far thin veil",
    );
    def(
        "r_weather_gust",
        "0.0",
        CVarKind::Float { min: 0.0, max: 1.0 },
        "Wind gust factor modulating rain speed / opacity / slant",
    );
    def(
        "r_weather_gust_period",
        "4.0",
        CVarKind::Float { min: 0.5, max: 60.0 },
        "Wind gust period in seconds",
    );
    def(
        "r_cloud_weather_blend",
        "1",
        CVarKind::Bool,
        "Fade automatic cloud decks and their shadows with dynamic weather",
    );
    def(
        "r_weather_dynamic",
        "0",
        CVarKind::Bool,
        "Dynamic weather transitions (hold/blend classes clear|pasmurno|rain|groza)",
    );
    def(
        "r_weather_dynamic_seed",
        "1",
        CVarKind::Int { min: 0, max: i32::MAX },
        "Dynamic weather PRNG seed (deterministic schedule)",
    );
    def(
        "r_weather_dynamic_hold",
        "240",
        CVarKind::Float { min: 1.0, max: 3600.0 },
        "Dynamic weather dwell duration in seconds (default 240)",
    );
    def(
        "r_weather_dynamic_blend",
        "10",
        CVarKind::Float { min: 0.5, max: 120.0 },
        "Dynamic weather transition blend duration in seconds (default 10)",
    );
    def("r_puddle_save", "1", CVarKind::Bool, "Keep surface wetness and puddle volume in local saves");
    registry.register(CVarDef::new("r_puddle_state", "", CVarKind::StrBytes { max_len: 32 },
        "Weather/Time snapshot of surface film and standing water"));
    registry.register(CVarDef::new(
        "r_weather_dynamic_state",
        "",
        // Byte-limited like the `Weather/Time` slot field (plan 68 D2).
        CVarKind::StrBytes {
            max_len: WEATHER_VALUE_MAX_BYTES,
        },
        "Dynamic weather machine state (saved in Weather/Time, not archived)",
    ));
}

/// Weather integration cvar snapshot (see `weather_app::WeatherRuntimeCvars`).
pub fn weather_from_cvars(registry: &CVars) -> crate::weather_app::WeatherRuntimeCvars {
    crate::weather_app::WeatherRuntimeCvars::from_cvars(registry)
}

/// Autosave interval in seconds from `save_autosave` (`0` = off, clamped to
/// `0..=3600`, non-finite values treated as off).
pub fn autosave_secs_from_cvars(registry: &CVars) -> f32 {
    let secs = registry.get_f32("save_autosave").unwrap_or(0.0);
    if secs.is_finite() {
        secs.clamp(0.0, 3600.0)
    } else {
        0.0
    }
}

/// Locks the registry (a poisoned mutex is recovered).
pub fn lock(registry: &SharedCVars) -> std::sync::MutexGuard<'_, CVars> {
    registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Loads the archive file into `registry` (a missing file is fine); returns
/// the warnings to log.
pub fn load_archive(registry: &mut CVars, root: &str) -> Vec<String> {
    registry.load_archive(&settings_path(root))
}

/// Applies the CLI cvar values (`--flag` mappings recorded in
/// `Config::cli_cvars` first, then the raw `--cvar name=value` arguments):
/// every one of them is `set_from_cli`-locked, so the archive never overrides
/// it.
pub fn apply_cli(
    registry: &mut CVars,
    cli: &[(String, String)],
    cvar_args: &[String],
) -> Result<usize, String> {
    let mut applied = 0usize;
    for (name, value) in cli {
        registry
            .set_from_cli(name, value)
            .map_err(|error| format!("{error} (from the --{} flag)", flag_of(name)))?;
        applied += 1;
    }
    for spec in cvar_args {
        let Some((name, value)) = spec.split_once('=') else {
            return Err(format!("bad --cvar '{spec}' (expected name=value)"));
        };
        registry
            .set_from_cli(name.trim(), value)
            .map_err(|error| format!("bad --cvar '{spec}': {error}"))?;
        applied += 1;
    }
    Ok(applied)
}

/// Approximate inverse of [`cvar_name_for_flag`] for error messages: the cvar
/// name with `_` → `-` (`r_exposure` → `r-exposure`).
fn flag_of(cvar: &str) -> String {
    cvar.replace('_', "-")
}

/// Archived cvars that differ from the default and were **not** pinned by the
/// CLI: the runtime-modified settings a clean exit persists.
pub fn runtime_modified(registry: &CVars) -> Vec<(String, String)> {
    registry
        .list(None)
        .into_iter()
        .filter(|row| {
            row.flags.archive && row.value != row.default && !registry.is_cli_locked(&row.name)
        })
        .map(|row| (row.name, row.value))
        .collect()
}

/// LTX archive text of the runtime-modified archived cvars (CLI-pinned values
/// are never persisted). `None` when nothing changed at runtime.
pub fn runtime_archive_text(registry: &CVars) -> Option<String> {
    let rows = runtime_modified(registry);
    if rows.is_empty() {
        return None;
    }
    let mut rows = rows;
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::from("; GWE settings (written by the console `save` command)\n[cvars]\n");
    for (name, value) in rows {
        out.push_str(&format!("{name} = {value}\n"));
    }
    Some(out)
}

/// Preserve values masked by a one-run flag (e.g. `--backend dx12`) when
/// saving other settings. Resetting the last override to its default must
/// also be able to write an empty [cvars] section.
fn updated_archive_text(registry: &CVars, previous: &str) -> Option<String> {
    if previous.is_empty() {
        return runtime_archive_text(registry);
    }
    let mut saved = registry.clone();
    saved.reset_all();
    saved.apply_archive(previous);
    let before = saved.archive_text();
    for name in registry.names() {
        if !registry.is_cli_locked(name) && saved.get(name) != registry.get(name) {
            if let Some(value) = registry.get(name) {
                // Both registries have identical definitions.
                saved.set(name, value).expect("validated cvar value");
            }
        }
    }
    let after = saved.archive_text();
    (before != after).then_some(after)
}

/// Clean-exit persistence: writes the archive file when some archived cvar
/// was changed at runtime (CLI-pinned values alone never touch the file).
/// Returns a log line when the file was written.
pub fn save_on_exit(registry: &SharedCVars, root: &str) -> Option<String> {
    let path = settings_path(root);
    let previous = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            log::warn!("cvars: read {} before save: {e}", path.display());
            return None;
        }
    };
    let text = updated_archive_text(&lock(registry), &previous)?;
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            log::warn!("cvars: save {}: {error}", path.display());
            return None;
        }
    }
    match std::fs::write(&path, text) {
        Ok(()) => Some(format!("cvars: saved runtime changes to {}", path.display())),
        Err(error) => {
            log::warn!("cvars: save {}: {error}", path.display());
            None
        }
    }
}

/// `--showfps` / `stats <mode>` text (`0|1|2|3|off|compact|detailed|full`) →
/// the canonical `r_showfps` value (`"0"`..`"3"`).
pub fn showfps_value(text: &str) -> Result<String, String> {
    let mode = OverlayMode::parse(text).ok_or_else(|| {
        format!("bad --showfps: {text} (expected off|compact|detailed|full or 0..3)")
    })?;
    Ok(overlay_mode_value(mode).to_string())
}

/// `r_showfps` value of `mode` (`0` = off .. `3` = full).
pub fn overlay_mode_value(mode: OverlayMode) -> i32 {
    match mode {
        OverlayMode::Off => 0,
        OverlayMode::Compact => 1,
        OverlayMode::Detailed => 2,
        OverlayMode::Full => 3,
    }
}

/// Overlay mode stored in `r_showfps` (`Off` when unknown).
pub fn overlay_mode_from_cvars(registry: &CVars) -> OverlayMode {
    match registry.get_i32("r_showfps").unwrap_or(0) {
        1 => OverlayMode::Compact,
        2 => OverlayMode::Detailed,
        3 => OverlayMode::Full,
        _ => OverlayMode::Off,
    }
}

/// Cloud overrides (`--clouds` / `--cloud-*` / `--clouds-quality`) derived
/// from the cvars `r_clouds`, `r_clouds_mode`, `r_cloud_density`,
/// `r_cloud_opacity`, `r_cloud_shadow`, `r_cloud_shadow_strength`,
/// `r_cloud_speed`, `r_cloud_scale`, `r_clouds_quality`.
pub fn cloud_overrides_from_cvars(registry: &CVars) -> CloudOverrides {
    let mut ov = CloudOverrides::default();
    let enabled = registry.get_bool("r_clouds").unwrap_or(true);
    let mode = registry.get_enum("r_clouds_mode").unwrap_or("auto");
    if !enabled {
        let _ = ov.set_mode("off");
    } else if !mode.eq_ignore_ascii_case("auto") {
        let _ = ov.set_mode(mode);
    }
    // A neutral archived slider inherits the weather/preset. CLI values
    // are explicit even when they happen to match the registry default.
    let explicit = |key| registry.is_modified(key) || registry.is_cli_locked(key);
    let scalar = |key| if explicit(key) { registry.get_f32(key) } else { None };
    ov.density_scale = scalar("r_cloud_density");
    ov.opacity_scale = scalar("r_cloud_opacity");
    ov.shadow_strength_scale = match registry.get_bool("r_cloud_shadow") {
        Some(false) => Some(0.0),
        _ if registry.is_cli_locked("r_cloud_shadow") => registry.get_f32("r_cloud_shadow_strength"),
        _ => scalar("r_cloud_shadow_strength"),
    };
    ov.speed_scale = scalar("r_cloud_speed");
    ov.scale = scalar("r_cloud_scale");
    if explicit("r_clouds_quality") {
        ov.quality = registry.get_enum("r_clouds_quality").and_then(CloudQuality::parse);
    }
    ov
}

/// Tone mapping curve of the `r_tonemap` enum value.
pub fn tonemap_from_cvar(value: &str) -> TonemapMode {
    match value.trim().to_ascii_lowercase().as_str() {
        "reinhard" => TonemapMode::Reinhard,
        "aces" => TonemapMode::Aces,
        "xray" => TonemapMode::Xray,
        _ => TonemapMode::None,
    }
}

/// `r_water_mode` enum value → [`WaterMode`].
pub fn water_mode_from_cvar(value: &str) -> WaterMode {
    WaterMode::parse(value).unwrap_or(WaterMode::Xray)
}

/// Parses a `WIDTHxHEIGHT` resolution string (`r_resolution`,
/// `--resolution`): separators `x`, `X` or `*`; width 320..=7680, height
/// 240..=4320. Returns `None` for anything else.
pub fn parse_resolution(text: &str) -> Option<(u32, u32)> {
    let trimmed = text.trim();
    let sep = trimmed.find(['x', 'X', '*'])?;
    let w: u32 = trimmed[..sep].trim().parse().ok()?;
    let h: u32 = trimmed[sep + 1..].trim().parse().ok()?;
    ((320..=7680).contains(&w) && (240..=4320).contains(&h)).then_some((w, h))
}

/// Parses the `r_window_mode` cvar (`windowed|borderless|fullscreen`).
pub fn window_mode_from_cvar(value: &str) -> gwe_platform::WindowMode {
    gwe_platform::WindowMode::parse(value).unwrap_or_default()
}

/// Frozen time from `r_fixed_time` (`< 0` = off).
pub fn fixed_time_from_cvars(registry: &CVars) -> Option<f32> {
    let v = registry.get_f32("r_fixed_time").unwrap_or(-1.0);
    (v >= 0.0).then_some(v)
}

/// Far plane override from `r_view_far`: `Some` only when the cvar was changed
/// from its default (`250 m`, the orbit camera's own far plane) or pinned by
/// the CLI — so the play camera keeps its own 700 m default.
pub fn view_far_from_cvars(registry: &CVars) -> Option<f32> {
    if registry.is_modified("r_view_far") || registry.is_cli_locked("r_view_far") {
        Some(registry.get_f32("r_view_far").unwrap_or(250.0))
    } else {
        None
    }
}

/// Copies the effective cvar values into `cfg`: the parsed CLI structure
/// becomes the renderer/game configuration actually used at start-up.
pub fn sync_cfg_from_cvars(cfg: &mut Config, registry: &CVars) {
    cfg.body_cut_caps = registry.get_bool("g_body_cut_caps").unwrap_or(false);
    let b = |n: &str| registry.get_bool(n).unwrap_or(false);
    let i = |n: &str| registry.get_i32(n).unwrap_or(0);
    let f = |n: &str| registry.get_f32(n).unwrap_or(0.0);
    let text = |n: &str| registry.get(n).unwrap_or("").to_owned();

    // ---- window (video options) -------------------------------------------
    // One priority per axis (plan 87 R2): explicit `--width` / `--height` on
    // the CLI win over `r_resolution` (`--resolution` is its CLI alias and
    // locks the cvar, so CLI > archive is decided by the registry); otherwise
    // the effective `r_resolution` fills the axis.
    cfg.window_mode = window_mode_from_cvar(registry.get_enum("r_window_mode").unwrap_or("windowed"));
    if !cfg.cli_width || !cfg.cli_height {
        if let Some((w, h)) = parse_resolution(&text("r_resolution")) {
            if !cfg.cli_width {
                cfg.width = w;
            }
            if !cfg.cli_height {
                cfg.height = h;
            }
        }
    }
    // ---- render ----------------------------------------------------------
    cfg.backend = registry
        .get_enum("r_backend")
        .unwrap_or("auto")
        .parse()
        .expect("r_backend is a validated engine enum");
    cfg.vsync = b("r_vsync");
    cfg.local_bounce = b("r_local_bounce");
    cfg.visual_options = VisualOptions::read(registry);
    cfg.rt_profile = i("r_rt_profile") as u32;
    cfg.optic_views = b("g_3d_scopes");
    cfg.contact_ao = b("r_contact_ao");
    cfg.gtao = b("r_gtao");
    cfg.contact_shadows = b("r_contact_shadows");
    cfg.deferred = b("r_deferred");
    cfg.shadows = b("r_shadows");
    cfg.shadow_res = i("r_shadow_res").clamp(256, 8192) as u32;
    cfg.shadow_cascades =
        i("r_shadow_cascades").clamp(1, gwe_render::MAX_SHADOW_CASCADES as i32) as u32;
    cfg.shadow_distance = f("r_shadow_distance");
    cfg.shadow_pcf = i("r_shadow_pcf").clamp(0, 2) as u32;
    cfg.cli_shadows = registry.is_cli_locked("r_shadows");
    cfg.cli_shadow_distance = registry.is_cli_locked("r_shadow_distance");
    cfg.cli_shadow_pcf = registry.is_cli_locked("r_shadow_pcf");
    cfg.cli_tonemap = registry.is_cli_locked("r_tonemap");
    cfg.tonemap = tonemap_from_cvar(registry.get_enum("r_tonemap").unwrap_or("none"));
    cfg.exposure = f("r_exposure");
    cfg.hdr = b("r_hdr");
    cfg.pbr = b("r_pbr");
    cfg.no_statics = !b("r_statics");
    cfg.draw_colliders = b("r_draw_colliders");
    cfg.no_cull = !b("r_cull");
    cfg.cull_budget = i("r_cull_budget").max(0) as u32;
    cfg.cull_stats = b("r_cull_stats");
    cfg.view_far = view_far_from_cvars(registry);
    cfg.fixed_time = fixed_time_from_cvars(registry);
    cfg.sky = b("r_sky");
    cfg.rain = b("r_rain");
    cfg.water = b("r_water");
    cfg.water_ssr = b("r_water_ssr");
    cfg.water_mode = water_mode_from_cvar(registry.get_enum("r_water_mode").unwrap_or("xray"));
    cfg.clouds = b("r_clouds");
    cfg.cloud_overrides = cloud_overrides_from_cvars(registry);
    cfg.weather = {
        let w = text("r_weather");
        (!w.is_empty()).then_some(w)
    };
    cfg.weather_hour = i("r_weather_hour").clamp(0, 23) as u8;
    cfg.weather_fx = match registry.get_enum("r_weather_fx").unwrap_or("low") {
        "high" => WeatherFxMode::High,
        _ => WeatherFxMode::Low,
    };
    cfg.lightning = b("r_lightning");
    cfg.flares = b("r_flares");
    // ---- details -----------------------------------------------------------
    cfg.details = b("r_details");
    cfg.detail_trample = b("r_detail_trample");
    cfg.detail_radius = f("r_detail_radius");
    cfg.detail_density = f("r_detail_density");
    cfg.detail_scale = f("r_detail_scale");
    cfg.detail_height = f("r_detail_height");
    // ---- sim / game --------------------------------------------------------
    cfg.play = b("g_play");
    // The host owns the world in these network modes. A campaign client
    // still loads its Lua UI and the replicated player journal.
    cfg.sim = b("g_sim")
        && !(cfg.net_connect.is_some()
            && (cfg.lua_campaign || cfg.level_transitions || cfg.moving_prop.is_some()));
    cfg.sim_agents = i("g_sim_agents").max(0) as usize;
    cfg.sim_render = i("g_sim_render").max(0) as usize;
    cfg.sim_distance = f("g_sim_distance");
    cfg.sim_combat = b("g_sim_combat");
    cfg.npcs = i("g_npcs").max(0) as u32;
    cfg.test_scene = b("g_test_scene");
    // ---- sound ---------------------------------------------------------------
    cfg.no_audio = !b("snd_enabled");
    cfg.audio_volume = f("snd_volume");
    // ---- network -----------------------------------------------------------
    cfg.net_port = i("net_port").clamp(1, 65535) as u16;
    cfg.net_max_clients = i("net_max_clients").clamp(1, 64) as usize;
    // ---- UI --------------------------------------------------------------------
    cfg.ui = Some(text("ui_xray")).filter(|s| !s.is_empty());
    cfg.ui_lua = Some(text("ui_lua")).filter(|s| !s.is_empty());
    cfg.ui_screen = Some(text("ui_lua_screen")).filter(|s| !s.is_empty());
    cfg.ui_lang = registry.get_enum("ui_lang").unwrap_or("rus").to_owned();
    cfg.ui_hud = b("ui_hud");
    cfg.hud_inventory = b("ui_hud_inventory");
    // ---- profiler / preset: only the CLI-provided values ------------------
    if registry.is_cli_locked("r_profile") {
        if let Some(mode) =
            gwe_profiler::ProfileMode::parse(registry.get_enum("r_profile").unwrap_or("off"))
        {
            cfg.profile = mode;
        }
    }
    let preset = text("r_preset");
    if !preset.is_empty() {
        cfg.rpreset = Some(preset.to_ascii_lowercase());
    }
    let rspec = text("r_rspec");
    if !rspec.is_empty() {
        cfg.rspec = Some(rspec);
    }
}

/// Merge late startup writes (UI module, save, --exec) before constructing
/// the renderer. Assets, game session and scripts are already initialized.
/// Their settings stay in the registry for the next run.
pub fn sync_first_frame(cfg: &mut Config, startup: CVars, registry: &CVars) {
    if registry.revision() == startup.revision() {
        return;
    }
    let mut effective = registry.clone();
    for name in startup.names() {
        // Optical targets and the split HUD mesh are created only after
        // this sync, so a startup console command can still select PiP.
        let already_used = (name.starts_with("g_") && !matches!(name, "g_3d_scopes" | "g_step_length"))
            || name.starts_with("ui_")
            || name.starts_with("net_")
            || matches!(
                name,
                "r_pbr" | "r_statics" | "r_draw_colliders" | "r_preset" | "r_rspec"
                    | "r_sync_shaders" | "r_shader_dir" | "r_shader_cache" | "r_profile"
                    | "r_resolution"
            );
        if already_used && startup.get(name) != registry.get(name) {
            log::warn!("cvars: {name} has already been used for startup and requires restart");
            if let Some(value) = startup.get(name) {
                effective.set(name, value).expect("validated startup value");
            }
        }
    }
    sync_cfg_from_cvars(cfg, &effective);
}

/// Writes the settings a loaded render preset derived (`apply_preset_to_config`)
/// back into the registry, skipping CLI-locked cvars (CLI > preset), so the
/// start-up configuration and the runtime apply agree. Returns the warnings.
pub fn write_preset_to_cvars(cfg: &Config, registry: &mut CVars) -> Vec<String> {
    let mut warnings = Vec::new();
    let temporary = registry.is_cli_locked("r_preset") || registry.is_cli_locked("r_rspec");
    let mut put = |registry: &mut CVars, name: &str, value: String| {
        if registry.is_cli_locked(name) {
            return;
        }
        // Preserve the archived value when a one-off launch profile changes it.
        let result = if temporary && registry.get(name) != Some(value.as_str()) {
            registry.set_from_cli(name, &value)
        } else {
            registry.set(name, &value)
        };
        if let Err(error) = result {
            warnings.push(format!("preset {name}: {error}"));
        }
    };
    put(registry, "r_shadows", if cfg.shadows { "1" } else { "0" }.to_owned());
    put(registry, "r_shadow_distance", format!("{}", cfg.shadow_distance));
    put(registry, "r_shadow_pcf", cfg.shadow_pcf.to_string());
    put(
        registry,
        "r_tonemap",
        match cfg.tonemap {
            TonemapMode::None => "none",
            TonemapMode::Reinhard => "reinhard",
            TonemapMode::Aces => "aces",
            TonemapMode::Xray => "xray",
        }
        .to_owned(),
    );
    warnings
}

/// Normalized CLI flag → cvar entries of one argument list (the CLI wins over
/// the archive file: every entry is applied with `set_from_cli`).
///
/// `args` must already be normalized the way `parse_args_from` normalizes
/// them (`main::normalize_args`: `--water <mode>` / `--water-quality` →
/// `--water-mode <mode>`, `--clouds <mode>` → `--clouds-mode <mode>`).
/// Value-less flags (`--shadows`, `--no-pbr`, ...) map to their constant;
/// action / positional flags (`--root`, `--level`, `--frames`, `--screenshot`,
/// `--camera`, `--free-cam`, `--dialog`, `--exec`, `--bind`, `--cvar`, ...)
/// produce no cvar. Numbers are clamped into the cvar domain (the parser
/// accepts a wider range than the cvar, e.g. `--exposure 0..100` vs
/// `r_exposure 0.05..8`).
pub fn cli_cvars_from_args(args: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        i += 1;
        // Value-taking flags consume the next argument.
        let take = |i: &mut usize, flag: &str| -> Result<String, String> {
            let v = args
                .get(*i)
                .cloned()
                .ok_or_else(|| format!("missing value for {flag}"))?;
            *i += 1;
            Ok(v)
        };
        let mut set = |name: &str, value: String| out.push((name.to_owned(), value));
        match arg {
            // ---- render: toggles -------------------------------------------
            "--window-mode" => {
                let v = take(&mut i, arg)?;
                let canonical = gwe_platform::WindowMode::parse(&v)
                    .map(|m| m.as_str().to_owned())
                    .unwrap_or_else(|| v.trim().to_ascii_lowercase());
                set("r_window_mode", canonical);
            }
            "--fullscreen" => set("r_window_mode", "fullscreen".into()),
            "--borderless" => set("r_window_mode", "borderless".into()),
            "--windowed" => set("r_window_mode", "windowed".into()),
            "--resolution" => {
                let v = take(&mut i, arg)?;
                let (w, h) = parse_resolution(&v).ok_or_else(|| {
                    format!("bad --resolution: {v} (expected WIDTHxHEIGHT, e.g. 1920x1080)")
                })?;
                set("r_resolution", format!("{w}x{h}"));
            }
            "--backend" => set("r_backend", take(&mut i, arg)?),
            "--no-vsync" => set("r_vsync", "0".into()),
            "--shadows" => set("r_shadows", "1".into()),
            "--shadow-res" => {
                let v = take(&mut i, arg)?;
                set("r_shadow_res", clamp_i32(&v, 256, 8192));
            }
            "--shadow-cascades" => {
                let v = take(&mut i, arg)?;
                set("r_shadow_cascades", clamp_i32(&v, 1, 4));
            }
            "--shadow-distance" => {
                let v = take(&mut i, arg)?;
                set("r_shadow_distance", clamp_f32(&v, 1.0, 5000.0));
            }
            "--shadow-pcf" => {
                let v = take(&mut i, arg)?;
                set("r_shadow_pcf", clamp_i32(&v, 0, 2));
            }
            "--tonemap" => {
                let v = take(&mut i, arg)?;
                set("r_tonemap", v.trim().to_ascii_lowercase());
            }
            "--exposure" => {
                let v = take(&mut i, arg)?;
                // Same floor as `TonemapSettings::sanitized` and the
                // `r_exposure` cvar domain (plan 87 T1): zero / negative
                // exposure clamps to MIN_EXPOSURE instead of reaching the
                // renderer as 0.
                set("r_exposure", clamp_f32(&v, gwe_render::MIN_EXPOSURE, 8.0));
            }
            "--hdr" => set("r_hdr", "1".into()),
            "--no-hdr" => set("r_hdr", "0".into()),
            "--3d-scopes" => set("g_3d_scopes", "1".into()),
            "--no-3d-scopes" => set("g_3d_scopes", "0".into()),
            "--local-bounce" => set("r_local_bounce", "1".into()),
            "--no-local-bounce" => set("r_local_bounce", "0".into()),
            "--gtao" => set("r_gtao", "1".into()),
            "--no-gtao" => set("r_gtao", "0".into()),
            "--contact-ao" => set("r_contact_ao", "1".into()),
            "--no-contact-ao" => set("r_contact_ao", "0".into()),
            "--contact-shadows" => set("r_contact_shadows", "1".into()),
            "--no-contact-shadows" => set("r_contact_shadows", "0".into()),
            "--deferred" => set("r_deferred", "1".into()),
            "--no-deferred" => set("r_deferred", "0".into()),
            "--no-pbr" => set("r_pbr", "0".into()),
            "--sky" => set("r_sky", "1".into()),
            "--no-sky" => set("r_sky", "0".into()),
            "--weather" => {
                let v = take(&mut i, arg)?;
                set("r_weather", v.trim().to_owned());
            }
            "--weather-hour" => {
                let v = take(&mut i, arg)?;
                set("r_weather_hour", clamp_i32(&v, 0, 23));
            }
            "--weather-fx" => {
                let v = take(&mut i, arg)?;
                let lower = v.trim().to_ascii_lowercase();
                set(
                    "r_weather_fx",
                    if WeatherFxMode::parse(&lower) == Some(WeatherFxMode::High) {
                        "high".into()
                    } else {
                        "low".into()
                    },
                );
            }
            "--lightning" => set("r_lightning", "1".into()),
            "--no-lightning" => set("r_lightning", "0".into()),
            "--flares" => set("r_flares", "1".into()),
            "--no-flares" => set("r_flares", "0".into()),
            "--clouds" => set("r_clouds", "1".into()),
            "--no-clouds" => set("r_clouds", "0".into()),
            "--clouds-mode" => {
                let v = take(&mut i, arg)?;
                let lower = v.trim().to_ascii_lowercase();
                if lower != "off" {
                    set("r_clouds", "1".into());
                }
                set("r_clouds_mode", lower);
            }
            "--cloud-density" => {
                let v = take(&mut i, arg)?;
                set("r_cloud_density", clamp_f32(&v, 0.0, 4.0));
            }
            "--cloud-opacity" => {
                let v = take(&mut i, arg)?;
                set("r_cloud_opacity", clamp_f32(&v, 0.0, 1.0));
            }
            "--cloud-shadow" => {
                let v = take(&mut i, arg)?;
                let strength = clamp_f32(&v, 0.0, 1.0);
                let off = strength.parse::<f32>().map(|s| s <= 0.0).unwrap_or(false);
                set("r_cloud_shadow", if off { "0".into() } else { "1".into() });
                set("r_cloud_shadow_strength", strength);
            }
            "--cloud-speed" => {
                let v = take(&mut i, arg)?;
                set("r_cloud_speed", clamp_f32(&v, 0.0, 8.0));
            }
            "--cloud-scale" => {
                let v = take(&mut i, arg)?;
                set("r_cloud_scale", clamp_f32(&v, 0.05, 20.0));
            }
            "--clouds-quality" => {
                let v = take(&mut i, arg)?;
                set("r_clouds_quality", v.trim().to_ascii_lowercase());
            }
            "--water" => set("r_water", "1".into()),
            "--no-water" => set("r_water", "0".into()),
            "--water-ssr" => set("r_water_ssr", "1".into()),
            "--no-water-ssr" => set("r_water_ssr", "0".into()),
            "--water-mode" => {
                let v = take(&mut i, arg)?;
                let lower = v.trim().to_ascii_lowercase();
                set("r_water_mode", if lower == "high" { "high".into() } else { "xray".into() });
                set("r_water", "1".into());
            }
            // ---- cutaway occlusion (plan 39) ---------------------------------
            "--cutaway" => {
                let v = take(&mut i, arg)?;
                let canonical = CVarKind::Bool
                    .parse(&v)
                    .unwrap_or_else(|| v.trim().to_ascii_lowercase());
                set("cutaway", canonical);
            }
            "--no-cutaway" => set("cutaway", "0".into()),
            "--cutaway-mode" => {
                let v = take(&mut i, arg)?;
                set("cutaway_mode", v.trim().to_ascii_lowercase());
            }
            "--cutaway-alpha" => {
                let v = take(&mut i, arg)?;
                set("cutaway_alpha", clamp_f32(&v, 0.0, 1.0));
            }
            "--cutaway-radius" => {
                let v = take(&mut i, arg)?;
                set("cutaway_radius", clamp_f32(&v, 0.05, 256.0));
            }
            "--cutaway-rays" => {
                let v = take(&mut i, arg)?;
                set("cutaway_rays", v.trim().to_ascii_lowercase());
            }
            "--cutaway-recast-ms" => {
                let v = take(&mut i, arg)?;
                set("cutaway_recast_ms", clamp_i32(&v, 0, 10000));
            }
            "--cutaway-max-height" => {
                let v = take(&mut i, arg)?;
                set("cutaway_max_height", clamp_f32(&v, 0.1, 1000.0));
            }
            "--cutaway-max-targets" => {
                let v = take(&mut i, arg)?;
                set("cutaway_max_targets", clamp_i32(&v, 0, 8));
            }
            "--cutaway-max-points" => {
                let v = take(&mut i, arg)?;
                set("cutaway_max_points", clamp_i32(&v, 0, 32));
            }
            "--cutaway-all-npcs" => set("cutaway_all_npcs", "1".into()),
            "--no-cutaway-all-npcs" => set("cutaway_all_npcs", "0".into()),
            "--rain" => set("r_rain", "1".into()),
            "--no-rain" => set("r_rain", "0".into()),
            "--details" => {
                let v = take(&mut i, arg)?;
                let lower = v.trim().to_ascii_lowercase();
                let on = matches!(lower.as_str(), "on" | "true" | "1" | "yes");
                set("r_details", if on { "1".into() } else { "0".into() });
            }
            "--no-details" => set("r_details", "0".into()),
            "--detail-radius" => {
                let v = take(&mut i, arg)?;
                set("r_detail_radius", clamp_f32(&v, 5.0, 60.0));
            }
            "--detail-density" => {
                let v = take(&mut i, arg)?;
                set("r_detail_density", clamp_f32(&v, 0.1, 0.99));
            }
            "--detail-scale" => {
                let v = take(&mut i, arg)?;
                set("r_detail_scale", clamp_f32(&v, 0.2, 4.0));
            }
            "--detail-height" => {
                let v = take(&mut i, arg)?;
                set("r_detail_height", clamp_f32(&v, 0.01, 16.0));
            }
            "--view-far" => {
                let v = take(&mut i, arg)?;
                set("r_view_far", clamp_f32(&v, 10.0, 5000.0));
            }
            "--fixed-time" => {
                let v = take(&mut i, arg)?;
                set("r_fixed_time", clamp_f32(&v, 0.0, 100000.0));
            }
            "--cull-budget" => {
                let v = take(&mut i, arg)?;
                set("r_cull_budget", clamp_i32(&v, 0, 1000));
            }
            "--no-cull" => set("r_cull", "0".into()),
            "--no-portal-cull" => set("r_portal_cull", "0".into()),
            "--cull-stats" => set("r_cull_stats", "1".into()),
            "--no-statics" => set("r_statics", "0".into()),
            "--draw-colliders" => set("r_draw_colliders", "1".into()),
            "--rpreset" => {
                let v = take(&mut i, arg)?;
                set("r_preset", v.trim().to_ascii_lowercase());
            }
            "--rspec" => {
                let v = take(&mut i, arg)?;
                set("r_rspec", v.trim().to_owned());
            }
            "--shader-dir" => {
                let v = take(&mut i, arg)?;
                set("r_shader_dir", v.trim().to_owned());
            }
            "--shader-cache" => {
                let v = take(&mut i, arg)?;
                if let Some(canonical) = CVarKind::Bool.parse(&v) {
                    set("r_shader_cache", canonical);
                }
            }
            "--profile" => {
                let v = take(&mut i, arg)?;
                set("r_profile", v.trim().to_ascii_lowercase());
            }
            // ---- game / sim -------------------------------------------------
            "--play" => set("g_play", "1".into()),
            "--sim" | "--lua-campaign" => set("g_sim", "1".into()),
            "--sim-agents" => {
                let v = take(&mut i, arg)?;
                set("g_sim_agents", clamp_i32(&v, 0, 100000));
            }
            "--sim-render" => {
                let v = take(&mut i, arg)?;
                set("g_sim_render", clamp_i32(&v, 0, 100000));
            }
            "--sim-distance" => {
                let v = take(&mut i, arg)?;
                set("g_sim_distance", clamp_f32(&v, 0.0, 5000.0));
            }
            "--combat" => set("g_sim_combat", "1".into()),
            "--npcs" => {
                let v = take(&mut i, arg)?;
                set("g_npcs", clamp_i32(&v, 0, 100000));
            }
            "--test-scene" => set("g_test_scene", "1".into()),
            // ---- network ------------------------------------------------------
            "--port" => {
                let v = take(&mut i, arg)?;
                set("net_port", clamp_i32(&v, 1, 65535));
            }
            "--max-clients" => {
                let v = take(&mut i, arg)?;
                set("net_max_clients", clamp_i32(&v, 1, 64));
            }
            // ---- sound --------------------------------------------------------
            "--no-audio" => set("snd_enabled", "0".into()),
            "--audio-volume" => {
                let v = take(&mut i, arg)?;
                set("snd_volume", clamp_f32(&v, 0.0, 2.0));
            }
            // ---- UI -------------------------------------------------------------
            "--ui" => {
                let v = take(&mut i, arg)?;
                set("ui_xray", v.trim().to_owned());
            }
            "--ui-lang" => {
                let v = take(&mut i, arg)?;
                set("ui_lang", v.trim().to_ascii_lowercase());
            }
            "--ui-lua" => {
                let v = take(&mut i, arg)?;
                set("ui_lua", v.trim().to_owned());
            }
            "--ui-screen" => {
                let v = take(&mut i, arg)?;
                set("ui_lua_screen", v.trim().to_owned());
            }
            "--ui-hud" => set("ui_hud", "1".into()),
            "--hud-inventory" => set("ui_hud_inventory", "1".into()),
            // ---- console / overlay ------------------------------------------------
            "--console" => set("con_open", "1".into()),
            "--showfps" => {
                let v = take(&mut i, arg)?;
                set("r_showfps", showfps_value(&v)?);
            }
            // Value-taking flags without a cvar (the value is consumed so it
            // is never mistaken for a flag).
            "--root" | "--level" | "--frames" | "--width" | "--height" | "--screenshot"
            | "--metrics-out" | "--log-level" | "--camera" | "--dialog" | "--dialog-profile"
            | "--bind" | "--cvar" | "--exec" | "--pipeline-cache" | "--weather-cycle"
            | "--cutaway-entity" | "--autosave"
            | "--connect" | "--name" => {
                let _ = take(&mut i, arg)?;
            }
            // Value-less action flags (no cvar).
            "--headless" | "--free-cam" | "--dump-bindings" | "--reset-bindings"
            | "--items-selftest" | "--report-shaders" | "--shader-cache-clear" | "--sync-shaders-force"
            | "--sync-shaders" | "--no-sync-shaders" | "--force-sync-shaders" | "--help" | "-h" | "--host" | "--save-menu"
            | "--allow-fallback" => {}
            _ => {}
        }
    }
    Ok(out)
}

/// Clamps a numeric CLI value into the cvar's integer domain (`text` kept
/// when it does not parse, so `set_from_cli` reports the error).
fn clamp_i32(text: &str, lo: i32, hi: i32) -> String {
    match text.trim().parse::<i32>() {
        Ok(v) => v.clamp(lo, hi).to_string(),
        Err(_) => text.trim().to_owned(),
    }
}

/// Clamps a numeric CLI value into the cvar's float domain.
fn clamp_f32(text: &str, lo: f32, hi: f32) -> String {
    match text.trim().parse::<f32>() {
        Ok(v) if v.is_finite() => format!("{}", v.clamp(lo, hi)),
        _ => text.trim().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_core::CVarFlags;

    #[test]
    fn runoff_defaults_follow_rain_and_allow_explicit_opt_out() {
        let registry = new_registry();
        let mut reg = lock(&registry);
        let weather = weather_from_cvars(&reg);
        assert!(weather.visual.enabled);
        assert_eq!(weather.visual.wet, -1.0);
        let sky = VisualOptions::read(&reg).sky;
        assert_eq!((sky.wet_patches, sky.puddle_runoff), (1.0, 1.0));
        assert!(sky.puddle_dynamic);
        assert!(sky.puddle_async_update);
        reg.set("r_puddle_async_update", "0").unwrap();
        assert!(!VisualOptions::read(&reg).sky.puddle_async_update);
        assert!(!sky.puddle_spill);
        reg.set("r_puddle_spill", "1").unwrap();
        assert!(VisualOptions::read(&reg).sky.puddle_spill);
        assert_eq!(sky.puddle_depth, 0.0);
        assert_eq!(sky.puddle_shelter, 0.0);
        reg.set("r_puddle_shelter", "0.5").unwrap();
        assert_eq!(VisualOptions::read(&reg).sky.puddle_shelter, 0.5);
        reg.set("r_puddle_depth", "0.75").unwrap();
        assert_eq!(VisualOptions::read(&reg).sky.puddle_depth, 0.75);
        reg.set("r_puddle_dynamic", "0").unwrap();
        assert!(!VisualOptions::read(&reg).sky.puddle_dynamic);
        reg.set("r_weather_visual", "0").unwrap();
        assert!(!weather_from_cvars(&reg).visual.enabled);
    }

    #[test]
    fn cvar_reference_covers_each_registered_setting_once() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/cvars.md");
        let text = std::fs::read_to_string(path).unwrap();
        let mut documented = Vec::new();
        for row in text.lines().filter(|s| s.trim_start().starts_with("| `")) {
            let columns: Vec<_> = row.trim().trim_matches('|').split('|').map(str::trim).collect();
            assert_eq!(columns.len(), 4, "{row}");
            assert!(columns.iter().all(|cell| !cell.is_empty()), "{row}");
            documented.push(columns[0].trim_matches('`'));
        }
        let shared = new_registry();
        let registry = lock(&shared);
        let mut registered = registry.names();
        registered.sort_unstable();
        documented.sort_unstable();
        assert_eq!(documented, registered, "update docs/cvars.md with the CVar registry");
    }

    #[test]
    fn world_preload_neighbors_validates_and_round_trips() {
        let shared = new_registry();
        let mut reg = lock(&shared);
        let key = "world_preload_neighbors";
        assert_eq!(world_preload_neighbors(&reg), 1);
        reg.set(key, "0").unwrap();
        assert_eq!(world_preload_neighbors(&reg), 0);
        for bad in ["-1", "3", "1.5"] {
            assert!(reg.set(key, bad).is_err());
            assert_eq!(world_preload_neighbors(&reg), 0);
        }
        reg.set(key, "2").unwrap();
        let archive = runtime_archive_text(&reg).unwrap();
        let fresh = new_registry();
        let mut restored = lock(&fresh);
        restored.apply_archive(&archive);
        assert_eq!(world_preload_neighbors(&restored), 2);
        apply_cli(&mut restored, &[], &[format!("{key}=0")]).unwrap();
        restored.apply_archive(&archive);
        assert_eq!(world_preload_neighbors(&restored), 0);
    }

    #[test]
    fn cli_apply_locks_and_reports_errors() {
        let mut reg = CVars::new();
        register_engine_cvars(&mut reg);
        let n = apply_cli(
            &mut reg,
            &[
                ("r_exposure".to_owned(), "1.5".to_owned()),
                ("r_showfps".to_owned(), "2".to_owned()),
            ],
            &["r_weather=weather_default_clear".to_owned()],
        )
        .expect("valid cli cvars");
        assert_eq!(n, 3);
        assert_eq!(reg.get_f32("r_exposure"), Some(1.5));
        assert_eq!(reg.get_i32("r_showfps"), Some(2));
        assert_eq!(reg.get("r_weather"), Some("weather_default_clear"));
        assert!(reg.is_cli_locked("r_exposure"));
        assert!(!reg.is_cli_locked("r_sky"));
        // The archive does not override a CLI-locked value.
        reg.apply_archive("[cvars]\nr_exposure = 2.5\nr_sky = 0\n");
        assert_eq!(reg.get_f32("r_exposure"), Some(1.5));
        assert_eq!(reg.get_bool("r_sky"), Some(false));
        // Errors: bad name / bad value / missing '='.
        assert!(apply_cli(&mut reg, &[], &["nope=1".to_owned()]).is_err());
        assert!(apply_cli(&mut reg, &[], &["r_exposure=99".to_owned()]).is_err());
        assert!(apply_cli(&mut reg, &[], &["r_exposure".to_owned()]).is_err());
    }

    #[test]
    fn showfps_value_maps_names_and_numbers() {
        assert_eq!(showfps_value("off").unwrap(), "0");
        assert_eq!(showfps_value("compact").unwrap(), "1");
        assert_eq!(showfps_value("detailed").unwrap(), "2");
        assert_eq!(showfps_value("full").unwrap(), "3");
        assert_eq!(showfps_value("2").unwrap(), "2");
        assert!(showfps_value("loud").is_err());
    }

    #[test]
    fn startup_console_can_select_3d_scopes_before_the_renderer_is_created() {
        for enabled in [true, false] {
            let shared = new_registry();
            let mut registry = lock(&shared);
            registry.set("g_3d_scopes", if enabled { "0" } else { "1" }).unwrap();
            let startup = registry.clone();
            registry.set("g_3d_scopes", if enabled { "1" } else { "0" }).unwrap();
            registry.set("g_play", "1").unwrap();
            let mut cfg = Config::default();
            sync_first_frame(&mut cfg, startup, &registry);
            assert_eq!(cfg.optic_views, enabled);
            assert!(!cfg.play, "the world has already been initialized");
        }
    }

    #[test]
    fn legacy_portal_profiles_and_cli_cannot_change_spatial_culling() {
        for legacy in [0, 1] {
            for spatial in [0, 1] {
                let mut reg = CVars::new();
                register_engine_cvars(&mut reg);
                let profile = format!("[cvars]\nr_portal_cull = {legacy}\nr_cull = {spatial}\n");
                assert!(reg.apply_archive(&profile).is_empty());
                assert_eq!(reg.get_bool("r_portal_cull"), Some(false));
                let cli = cli_cvars_from_args(&["--no-portal-cull".into()]).unwrap();
                apply_cli(&mut reg, &cli, &["r_portal_cull=1".into()]).unwrap();
                assert_eq!(reg.get("r_portal_cull"), Some("0"));
                let mut cfg = Config::default();
                sync_cfg_from_cvars(&mut cfg, &reg);
                assert_eq!(cfg.no_cull, spatial == 0);

                reg.set("r_exposure", "2").unwrap();
                let saved = updated_archive_text(&reg, &profile).unwrap();
                assert!(!saved.contains("r_portal_cull"));
                assert_eq!(saved.contains("r_cull = 0"), spatial == 0);
            }
        }
    }

    #[test]
    fn backend_override_survives_other_edits_and_resets_to_auto() {
        let mut reg = CVars::new();
        register_engine_cvars(&mut reg);
        let original = "[cvars]\nr_backend = vulkan\n";
        assert!(reg.apply_archive(original).is_empty());
        reg.set_from_cli("r_backend", "dx12").unwrap();
        assert!(updated_archive_text(&reg, original).is_none());
        reg.set("r_exposure", "2").unwrap();
        let text = updated_archive_text(&reg, original).unwrap();
        assert!(text.contains("r_exposure = 2"));
        assert!(text.contains("r_backend = vulkan"));
        assert!(!text.contains("dx12"));
        assert_eq!(reg.get_enum("r_backend"), Some("dx12"));
        reg.reset("r_exposure").unwrap();
        reg.reset("r_backend").unwrap();
        let reset = updated_archive_text(&reg, original).unwrap();
        assert!(reset.contains("[cvars]"));
        assert!(!reset.contains("r_backend"));
    }

    #[test]
    fn runtime_modified_ignores_cli_pinned_values() {
        let mut reg = CVars::new();
        register_engine_cvars(&mut reg);
        assert!(runtime_archive_text(&reg).is_none());
        reg.set_from_cli("r_exposure", "1.5").unwrap();
        assert!(
            runtime_archive_text(&reg).is_none(),
            "a CLI value alone is never persisted"
        );
        reg.set("r_cloud_density", "0.5").unwrap();
        let text = runtime_archive_text(&reg).expect("runtime change");
        assert!(text.contains("r_cloud_density = 0.5"), "{text}");
        assert!(!text.contains("r_exposure"), "{text}");
        // Non-archived cvars are never written.
        reg.set("r_showfps", "2").unwrap();
        let text = runtime_archive_text(&reg).unwrap();
        assert!(text.contains("r_showfps = 2"), "r_showfps is archived: {text}");
        let mut reg2 = CVars::new();
        register_engine_cvars(&mut reg2);
        reg2.register(
            gwe_core::CVarDef::new("x_session", "0", CVarKind::Int { min: 0, max: 9 }, "session")
                .flags(CVarFlags::new()),
        );
        reg2.set("x_session", "3").unwrap();
        assert!(runtime_archive_text(&reg2).is_none());
    }

    #[test]
    fn temporary_graphics_profile_does_not_replace_player_settings() {
        let mut reg = CVars::new();
        register_engine_cvars(&mut reg);
        let previous = "[cvars]\nr_shadow_distance = 123\n";
        assert!(reg.apply_archive(previous).is_empty());
        reg.set_from_cli("r_rspec", "session.ltx").unwrap();
        reg.set_from_cli("r_shadow_pcf", "1").unwrap();
        let mut cfg = Config::default();
        cfg.shadow_distance = 456.0;
        assert!(write_preset_to_cvars(&cfg, &mut reg).is_empty());
        assert_eq!(reg.get_f32("r_shadow_distance"), Some(456.0));
        assert_eq!(reg.get("r_shadow_pcf"), Some("1"));
        assert!(updated_archive_text(&reg, previous).is_none());
        reg.set("r_exposure", "2").unwrap();
        let saved = updated_archive_text(&reg, previous).unwrap();
        assert!(saved.contains("r_shadow_distance = 123"));
        assert!(saved.contains("r_exposure = 2"));
        assert!(!saved.contains("session.ltx"));
    }

    #[test]
    fn rts_cloud_defaults_survive_registry_sync_and_explicit_cli_wins() {
        use gwe_render::{resolve_clouds, CloudPreset, CloudSettings};
        let mut reg = CVars::new();
        register_engine_cvars(&mut reg);
        reg.set_from_cli("r_clouds_mode", "rts").unwrap();
        let resolve = |reg: &CVars| resolve_clouds(&CloudSettings::default(),
            &cloud_overrides_from_cvars(reg), &CloudOverrides::default(), None);
        let actual = resolve(&reg);
        let expected = CloudSettings::preset(CloudPreset::Rts);
        assert_eq!(actual.shadow_strength_scale, 0.0);
        assert_eq!(actual.density_scale, expected.density_scale);
        assert_eq!(actual.quality, expected.quality);
        reg.set_from_cli("r_cloud_shadow_strength", "1").unwrap();
        assert_eq!(resolve(&reg).shadow_strength_scale, 1.0);
    }

    #[test]
    fn cloud_overrides_follow_cloud_cvars() {
        let mut reg = CVars::new();
        register_engine_cvars(&mut reg);
        let ov = cloud_overrides_from_cvars(&reg);
        assert!(ov.enabled.is_none(), "defaults leave the mode to the weather");
        assert_eq!(ov.density_scale, None);
        assert_eq!(ov.shadow_strength_scale, None);
        reg.set("r_clouds", "0").unwrap();
        let ov = cloud_overrides_from_cvars(&reg);
        assert_eq!(ov.enabled, Some(false));
        reg.set("r_clouds", "1").unwrap();
        reg.set("r_clouds_mode", "cirrus").unwrap();
        reg.set("r_cloud_density", "0.4").unwrap();
        reg.set("r_cloud_shadow", "0").unwrap();
        let ov = cloud_overrides_from_cvars(&reg);
        assert!(ov.mode.is_some());
        assert_eq!(ov.density_scale, Some(0.4));
        assert_eq!(ov.shadow_strength_scale, Some(0.0));
    }

    #[test]
    fn view_far_and_fixed_time_helpers() {
        let mut reg = CVars::new();
        register_engine_cvars(&mut reg);
        assert_eq!(view_far_from_cvars(&reg), None, "default keeps the camera far");
        assert_eq!(fixed_time_from_cvars(&reg), None, "-1 = off");
        reg.set("r_view_far", "300").unwrap();
        assert_eq!(view_far_from_cvars(&reg), Some(300.0));
        reg.set("r_fixed_time", "0").unwrap();
        assert_eq!(fixed_time_from_cvars(&reg), Some(0.0));
        reg.reset("r_view_far").unwrap();
        reg.set_from_cli("r_view_far", "250").unwrap();
        assert_eq!(view_far_from_cvars(&reg), Some(250.0), "CLI equal to default still applies");
    }

    #[test]
    fn tonemap_and_water_parse_helpers() {
        assert_eq!(tonemap_from_cvar("aces"), TonemapMode::Aces);
        assert_eq!(tonemap_from_cvar("xray"), TonemapMode::Xray);
        assert_eq!(tonemap_from_cvar("none"), TonemapMode::None);
        assert_eq!(tonemap_from_cvar("bogus"), TonemapMode::None);
        assert_eq!(water_mode_from_cvar("high"), WaterMode::High);
        assert_eq!(water_mode_from_cvar("xray"), WaterMode::Xray);
        assert_eq!(water_mode_from_cvar("???"), WaterMode::Xray);
    }

    /// Maps `args` the way `main` does (normalize + CLI → cvar) and applies
    /// the result to a fresh engine registry with `set_from_cli`.
    fn mapped(args: &[&str]) -> Vec<(String, String)> {
        let raw: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let normalized = crate::normalize_args(raw);
        let list = cli_cvars_from_args(&normalized).expect("map cli");
        let mut reg = CVars::new();
        register_engine_cvars(&mut reg);
        apply_cli(&mut reg, &list, &[]).expect("apply cli");
        list
    }

    fn mapped_one(args: &[&str]) -> (String, String) {
        let list = mapped(args);
        assert_eq!(list.len(), 1, "{args:?} -> {list:?}");
        list.into_iter().next().unwrap()
    }

    #[test]
    fn every_switch_flag_maps_to_its_cvar() {
        // Value-less switches: every one maps to exactly one cvar = value and
        // the registry accepts it with `set_from_cli`.
        let switches: &[(&str, &str, &str)] = &[
            ("--no-vsync", "r_vsync", "0"),
            ("--shadows", "r_shadows", "1"),
            ("--hdr", "r_hdr", "1"),
            ("--no-hdr", "r_hdr", "0"),
            ("--3d-scopes", "g_3d_scopes", "1"),
            ("--no-3d-scopes", "g_3d_scopes", "0"),
            ("--local-bounce", "r_local_bounce", "1"),
            ("--no-local-bounce", "r_local_bounce", "0"),
            ("--gtao", "r_gtao", "1"),
            ("--no-gtao", "r_gtao", "0"),
            ("--contact-ao", "r_contact_ao", "1"),
            ("--no-contact-ao", "r_contact_ao", "0"),
            ("--contact-shadows", "r_contact_shadows", "1"),
            ("--no-contact-shadows", "r_contact_shadows", "0"),
            ("--deferred", "r_deferred", "1"),
            ("--no-deferred", "r_deferred", "0"),
            ("--no-pbr", "r_pbr", "0"),
            ("--sky", "r_sky", "1"),
            ("--no-sky", "r_sky", "0"),
            ("--clouds", "r_clouds", "1"),
            ("--no-clouds", "r_clouds", "0"),
            ("--water", "r_water", "1"),
            ("--no-water", "r_water", "0"),
            ("--water-ssr", "r_water_ssr", "1"),
            ("--no-water-ssr", "r_water_ssr", "0"),
            ("--rain", "r_rain", "1"),
            ("--no-rain", "r_rain", "0"),
            ("--no-details", "r_details", "0"),
            ("--no-cull", "r_cull", "0"),
            ("--no-portal-cull", "r_portal_cull", "0"),
            ("--cull-stats", "r_cull_stats", "1"),
            ("--no-statics", "r_statics", "0"),
            ("--draw-colliders", "r_draw_colliders", "1"),
            ("--play", "g_play", "1"),
            ("--sim", "g_sim", "1"),
            ("--lua-campaign", "g_sim", "1"),
            ("--combat", "g_sim_combat", "1"),
            ("--test-scene", "g_test_scene", "1"),
            ("--no-audio", "snd_enabled", "0"),
            ("--ui-hud", "ui_hud", "1"),
            ("--hud-inventory", "ui_hud_inventory", "1"),
            ("--console", "con_open", "1"),
        ];
        for (flag, cvar, value) in switches {
            assert_eq!(
                mapped_one(&[flag]),
                ((*cvar).to_owned(), (*value).to_owned()),
                "switch {flag}"
            );
        }
        // Action / positional flags never produce a cvar.
        for flag in [
            "--root",
            "--level",
            "--frames",
            "--width",
            "--height",
            "--screenshot",
            "--headless",
            "--free-cam",
            "--dump-bindings",
            "--reset-bindings",
            "--items-selftest",
            "--report-shaders",
        ] {
            let extra: &[&str] = match flag {
                "--root" | "--level" | "--frames" | "--width" | "--height" | "--screenshot" => {
                    &["1"]
                }
                _ => &[],
            };
            let mut args = vec![flag];
            args.extend_from_slice(extra);
            assert!(mapped(&args).is_empty(), "{flag} must stay CLI-only");
        }
    }

    #[test]
    fn value_flags_map_to_their_cvars() {
        let cases: &[(&[&str], &str, &str)] = &[
            (&["--shadow-res", "4096"], "r_shadow_res", "4096"),
            (&["--shadow-cascades", "3"], "r_shadow_cascades", "3"),
            (&["--shadow-distance", "200"], "r_shadow_distance", "200"),
            (&["--shadow-pcf", "2"], "r_shadow_pcf", "2"),
            (&["--tonemap", "ACES"], "r_tonemap", "aces"),
            (&["--exposure", "1.5"], "r_exposure", "1.5"),
            (&["--exposure", "99"], "r_exposure", "8"),
            (&["--weather", "weather_default_clear"], "r_weather", "weather_default_clear"),
            (&["--weather-hour", "20"], "r_weather_hour", "20"),
            (&["--cloud-density", "0.5"], "r_cloud_density", "0.5"),
            (&["--cloud-opacity", "0.7"], "r_cloud_opacity", "0.7"),
            (&["--cloud-speed", "2"], "r_cloud_speed", "2"),
            (&["--cloud-scale", "1.5"], "r_cloud_scale", "1.5"),
            (&["--clouds-quality", "LOW"], "r_clouds_quality", "low"),
            (&["--details", "off"], "r_details", "0"),
            (&["--detail-radius", "40"], "r_detail_radius", "40"),
            (&["--detail-density", "0.7"], "r_detail_density", "0.7"),
            (&["--detail-scale", "2"], "r_detail_scale", "2"),
            (&["--detail-height", "1.5"], "r_detail_height", "1.5"),
            (&["--view-far", "400"], "r_view_far", "400"),
            (&["--fixed-time", "12"], "r_fixed_time", "12"),
            (&["--cull-budget", "3"], "r_cull_budget", "3"),
            (&["--rpreset", "High"], "r_preset", "high"),
            (&["--rspec", "rspec_high.ltx"], "r_rspec", "rspec_high.ltx"),
            (&["--shader-dir", "shaders"], "r_shader_dir", "shaders"),
            (&["--shader-cache", "off"], "r_shader_cache", "0"),
            (&["--profile", "metrics"], "r_profile", "metrics"),
        ];
        for (args, cvar, value) in cases {
            assert_eq!(
                mapped_one(args),
                ((*cvar).to_owned(), (*value).to_owned()),
                "{args:?}"
            );
        }
        // 64A: `--pipeline-cache <on|off>` is consumed without a cvar
        // mapping, so the following `--shader-cache off` still maps (its
        // value is not mistaken for a flag).
        assert_eq!(
            mapped(&["--pipeline-cache", "on", "--shader-cache", "off"]),
            vec![("r_shader_cache".to_owned(), "0".to_owned())]
        );
        assert_eq!(mapped_one(&["--sim-agents", "300"]), ("g_sim_agents".into(), "300".into()));
        assert_eq!(mapped_one(&["--sim-render", "10"]), ("g_sim_render".into(), "10".into()));
        assert_eq!(mapped_one(&["--sim-distance", "50"]), ("g_sim_distance".into(), "50".into()));
        assert_eq!(mapped_one(&["--npcs", "4"]), ("g_npcs".into(), "4".into()));
        assert_eq!(mapped_one(&["--audio-volume", "0.5"]), ("snd_volume".into(), "0.5".into()));
        assert_eq!(mapped_one(&["--ui", "maingame_16"]), ("ui_xray".into(), "maingame_16".into()));
        assert_eq!(mapped_one(&["--ui-lang", "ENG"]), ("ui_lang".into(), "eng".into()));
        assert_eq!(mapped_one(&["--ui-lua", "ui_demo"]), ("ui_lua".into(), "ui_demo".into()));
        assert_eq!(mapped_one(&["--ui-screen", "scr"]), ("ui_lua_screen".into(), "scr".into()));
        // `--showfps` and its `stats <mode>` alias.
        assert_eq!(mapped_one(&["--showfps", "detailed"]), ("r_showfps".into(), "2".into()));
        assert_eq!(mapped_one(&["--showfps", "3"]), ("r_showfps".into(), "3".into()));
        assert_eq!(mapped_one(&["--showfps", "off"]), ("r_showfps".into(), "0".into()));
        // Normalized aliases: `--water <mode>` / `--water-quality` and `--clouds <mode>`.
        assert_eq!(
            mapped(&["--water", "high"]),
            vec![
                ("r_water_mode".to_owned(), "high".to_owned()),
                ("r_water".to_owned(), "1".to_owned())
            ]
        );
        assert_eq!(
            mapped(&["--water-quality", "high"]),
            vec![
                ("r_water_mode".to_owned(), "high".to_owned()),
                ("r_water".to_owned(), "1".to_owned())
            ],
            "--water-quality is rewritten to --water-mode (plus r_water)"
        );
        assert_eq!(
            mapped(&["--clouds", "cirrus"]),
            vec![
                ("r_clouds".to_owned(), "1".to_owned()),
                ("r_clouds_mode".to_owned(), "cirrus".to_owned())
            ]
        );
        assert_eq!(
            mapped(&["--cloud-shadow", "0"]),
            vec![
                ("r_cloud_shadow".to_owned(), "0".to_owned()),
                ("r_cloud_shadow_strength".to_owned(), "0".to_owned())
            ]
        );
        assert_eq!(
            mapped(&["--cloud-shadow", "0.4"]),
            vec![
                ("r_cloud_shadow".to_owned(), "1".to_owned()),
                ("r_cloud_shadow_strength".to_owned(), "0.4".to_owned())
            ]
        );
    }

    #[test]
    fn cli_wins_over_the_archive_file() {
        // Archive first, then the CLI values: `set_from_cli` wins and locks.
        let raw: Vec<String> = vec![
            "--exposure".to_owned(),
            "1.5".to_owned(),
            "--no-vsync".to_owned(),
            "--weather".to_owned(),
            "weather_default_clear".to_owned(),
        ];
        let normalized = crate::normalize_args(raw);
        let cli = cli_cvars_from_args(&normalized).unwrap();
        let mut reg = CVars::new();
        register_engine_cvars(&mut reg);
        reg.apply_archive("[cvars]\nr_exposure = 0.5\nr_vsync = 1\nr_weather = other\nr_sky = 0\n");
        apply_cli(&mut reg, &cli, &[]).unwrap();
        assert_eq!(reg.get_f32("r_exposure"), Some(1.5), "CLI --exposure beats archive");
        assert_eq!(reg.get_bool("r_vsync"), Some(false), "CLI --no-vsync beats archive");
        assert_eq!(reg.get("r_weather"), Some("weather_default_clear"));
        assert_eq!(reg.get_bool("r_sky"), Some(false), "archive value kept when not on CLI");
    }

    #[test]
    fn resolution_and_window_mode_cvars_parse_and_clamp() {
        assert_eq!(parse_resolution("1920x1080"), Some((1920, 1080)));
        assert_eq!(parse_resolution(" 800 X 600 "), Some((800, 600)));
        assert_eq!(parse_resolution("1024*768"), Some((1024, 768)));
        assert_eq!(parse_resolution("319x240"), None, "width below 320");
        assert_eq!(parse_resolution("320x239"), None, "height below 240");
        assert_eq!(parse_resolution("7681x1080"), None, "width above 7680");
        assert_eq!(parse_resolution("1920x"), None);
        assert_eq!(parse_resolution("abc"), None);
        assert_eq!(parse_resolution("1280x720x60"), None);
        assert_eq!(window_mode_from_cvar("borderless"), gwe_platform::WindowMode::Borderless);
        assert_eq!(window_mode_from_cvar("unknown"), gwe_platform::WindowMode::Windowed);
        // CLI aliases feed r_window_mode / r_resolution.
        let cli = cli_cvars_from_args(&[
            "--window-mode".into(),
            "exclusive".into(),
            "--resolution".into(),
            "2560x1440".into(),
        ])
        .unwrap();
        let mut reg = CVars::new();
        register_engine_cvars(&mut reg);
        apply_cli(&mut reg, &cli, &[]).unwrap();
        assert_eq!(reg.get_enum("r_window_mode"), Some("fullscreen"));
        assert_eq!(reg.get("r_resolution"), Some("2560x1440"));
    }

    #[test]
    fn cutaway_flags_map_to_cvars() {
        let cases: &[(&[&str], &str, &str)] = &[
            (&["--cutaway", "1"], "cutaway", "1"),
            (&["--cutaway"], "cutaway", "1"),
            (&["--cutaway", "off"], "cutaway", "0"),
            (&["--no-cutaway"], "cutaway", "0"),
            (&["--cutaway-mode", "hide"], "cutaway_mode", "hide"),
            (&["--cutaway-alpha", "0.5"], "cutaway_alpha", "0.5"),
            (&["--cutaway-radius", "2"], "cutaway_radius", "2"),
            (&["--cutaway-rays", "UP"], "cutaway_rays", "up"),
            (&["--cutaway-recast-ms", "100"], "cutaway_recast_ms", "100"),
            (&["--cutaway-max-height", "12"], "cutaway_max_height", "12"),
            (&["--cutaway-max-targets", "3"], "cutaway_max_targets", "3"),
            (&["--cutaway-max-points", "8"], "cutaway_max_points", "8"),
            (&["--cutaway-all-npcs"], "cutaway_all_npcs", "1"),
        ];
        for (args, cvar, value) in cases {
            assert_eq!(
                mapped_one(args),
                ((*cvar).to_owned(), (*value).to_owned()),
                "{args:?}"
            );
        }
        assert_eq!(mapped_one(&["--cutaway-alpha", "4"]), ("cutaway_alpha".into(), "1".into()));
        assert_eq!(mapped_one(&["--cutaway-radius", "1000"]), ("cutaway_radius".into(), "256".into()));
        assert!(mapped(&["--cutaway-entity", "player,1"]).is_empty(), "--cutaway-entity is CLI-only");
    }
}
