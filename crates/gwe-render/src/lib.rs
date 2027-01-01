//! `gwe-render` — FrameGraph, render views and the multi-camera renderer.
//!
//! Depends only on the `gwe-rhi` contract; no backend types leak in.

mod atmosphere;
pub mod environment;
pub mod bullet_fx;
pub mod celestial;
mod cloud_motion;
pub mod clouds;
pub mod clouds_profile;
pub mod cutaway;
pub mod crowd;
pub mod depth_pyramid;
pub use crowd::{CrowdOptions, CrowdStats};
pub mod details_render;
pub mod clouds_wgsl;
pub mod frame_bits;
pub mod framegraph;
pub mod gpu_marks;
pub mod hud_skinned;
mod ice_support;
pub mod laser_dot;
pub mod shader_cache;
pub mod shader_files;
pub mod preset;
pub mod renderer;
pub mod scene;
pub mod size_budget;
pub mod shader_names;
pub mod shadow;
pub mod shaders;
pub mod skinned;
pub mod sky;
pub mod ui;
pub mod view;
pub mod water;
pub mod weather_fx;
pub mod weather_dynamic;
pub mod world;
pub mod rain_cover;
mod snow_field;
mod snow_grid;
pub mod snow_tracks;
pub mod weather_visual;
mod world_ranges;
pub use world_ranges::WorldBatchRange;
// Domain registries (plan 45 section 4.8, stage API-2b): additive, data only.
pub mod cloud_registry;
pub mod fx_registry;
pub mod material_registry;
pub mod pass_registry;
pub mod render_registry;
pub mod shader_registry;
pub mod view_registry;
pub mod water_registry;
pub mod weather_registry;

pub use bullet_fx::{
    build_bullet_fx_vertices, flash_alpha, impact_alpha, tracer_alpha, tracer_end, tracer_head,
    tracer_tail, BulletFx, BulletFxSettings, ImpactFx, ImpactKind, MuzzleFlash, Tracer,
    BULLET_FX_MAX_QUADS, BULLET_FX_UNIFORM_BYTES, BULLET_FX_VERTEX_FLOATS,
    BULLET_FX_VERTEX_STRIDE, FLASH_DEFAULT_COLOR, FLASH_DEFAULT_LIFE, FLASH_DEFAULT_SIZE,
    FLASH_LIFE_MAX, FLASH_LIFE_MIN, FLASH_MAX, FLASH_SIZE_MAX, FLASH_SIZE_MIN,
    IMPACT_DEFAULT_COLOR, IMPACT_DEFAULT_LIFE, IMPACT_DEFAULT_SIZE, IMPACT_LIFE_MAX,
    IMPACT_LIFE_MIN, IMPACT_MAX, IMPACT_SIZE_MAX, IMPACT_SIZE_MIN, TRACER_DEFAULT_COLOR,
    TRACER_DEFAULT_LIFE, TRACER_DEFAULT_SPEED, TRACER_DEFAULT_WIDTH, TRACER_LIFE_MAX,
    TRACER_LIFE_MIN, TRACER_MAX, TRACER_SPEED_MAX, TRACER_SPEED_MIN, TRACER_WIDTH_MAX,
    TRACER_WIDTH_MIN,
};
pub use clouds::{
    cloud_coverage, cloud_noise_texture, cloud_shadow_multiplier, cloud_shadow_wgsl,
    cloud_shadow_strength, cloud_sky_wgsl, coverage_fraction, effective_profile, noise_sample,
    pack_cloud_uniform, resolve_clouds, CloudLayer, CloudMode, CloudOverrides, CloudPreset,
    CloudProfile, CloudProfileKind, CloudProfiles, CloudQuality, CloudSettings, CloudType,
    CloudWeather, CLOUD_LAYERS_MAX, CLOUD_MODE_LEGACY, CLOUD_NOISE_SIZE, CLOUD_UNIFORM_BYTES,
    CLOUD_UNIFORM_FLOATS,
};
pub use cutaway::{
    cutaway_bayer_threshold, cutout_fade, cutout_should_discard, pack_cutaway_uniform,
    CutawayCasts, CutawayMode, CutawaySettings, CutawayUniform, CutPoint, CUTAWAY_BAYER4X4,
    CUTAWAY_FALLOFF_INNER, CUTAWAY_MAX_POINTS, CUTAWAY_MAX_POINTS_CAP, CUTAWAY_MAX_RADIUS,
    CUTAWAY_MAX_RECAST_MS, CUTAWAY_MAX_TARGETS, CUTAWAY_MIN_RADIUS, CUTAWAY_UNIFORM_BYTES,
    CUTAWAY_UNIFORM_FLOATS,
};
pub use environment::Environment;
pub use preset::{
    is_applied_key, shadow_quality_to_pcf, PresetValue, RenderPreset, RenderSpec, APPLIED_KEYS,
    RPRESET_NAMES,
};
pub use shader_names::{
    classify, normalize_shader_name, FamilyCoverage, GweShaderFamily, ShaderCoverage,
};
pub use shadow::{
    cascade_splits, compute_shadow_cascades, frustum_slice_corners, pack_environment_with_tonemap,
    pack_shadow_uniform, ShadowCascade, ShadowCascades, ShadowSettings, TonemapMode,
    TonemapSettings, MAX_EXPOSURE, MAX_SHADOW_CASCADES, MIN_EXPOSURE,
    SHADOW_BATCH_UNIFORM_BYTES, SHADOW_PASS_UNIFORM_BYTES, SHADOW_UNIFORM_BYTES,
};
pub use framegraph::{FrameGraph, PassNode, Schedule, TransientPool};
pub use gpu_marks::{
    GpuMarkAccounting, GpuMarksReport, HarvestOutcome, MarkSlot, PendingMarkFrame,
    GPU_MAX_SAMPLES, GPU_MIN_PASS_MS,
};
pub use hud_skinned::{
    HudLayer, HudSkinnedStats, HUD_INSTANCE_UNIFORM_BYTES, HUD_LAYER_COUNT, HUD_SCENE_UNIFORM_BYTES,
};
pub use laser_dot::{
    build_laser_dot_vertices, laser_dot_half_size, LaserDot, LASER_DOT_DEFAULT_COLOR,
    LASER_DOT_DEFAULT_INTENSITY, LASER_DOT_DEFAULT_MAX_PX, LASER_DOT_DEFAULT_MIN_PX,
    LASER_DOT_DEFAULT_RADIUS_M, LASER_DOT_INTENSITY_MAX, LASER_DOT_INTENSITY_MIN,
    LASER_DOT_KIND, LASER_DOT_MAX_PX_MAX, LASER_DOT_MAX_PX_MIN, LASER_DOT_MIN_PX_MAX,
    LASER_DOT_MIN_PX_MIN, LASER_DOT_QUADS, LASER_DOT_RADIUS_MAX_M, LASER_DOT_RADIUS_MIN_M,
    LASER_DOT_VERTEX_BYTES, LASER_DOT_VERTEX_FLOATS, LASER_DOT_VERTICES,
};
pub use renderer::{
    build_rain_vertices, rain_quad_count, FrameReport, GpuPassStat, RainSettings, RenderStats,
    Renderer, RendererConfig, ShadowFrameStat, SkyTextures, TestSceneFrameStat, TestSceneMode,
    ViewFrameStat, ViewPass, ViewStats,
    RAIN_DROP_LENGTH, RAIN_DROP_WIDTH, RAIN_MAX_QUADS, RAIN_SOURCE_OFFSET, RAIN_SOURCE_RADIUS,
};
pub use size_budget::{
    classify_window_size, largest_fitting_size, validate_plan, PlanSummary, ResolutionBounds,
    SizeLimitError, TargetPlanOptions, TargetSize, WindowSize, MAX_SAMPLE_COUNT,
};
pub use sky::{
    dir_from_hp, pack_sky_uniform, pack_sky_uniform_ex, SkySettings, Weather, WeatherDay,
    SKY_UNIFORM_BYTES, SKY_UNIFORM_FLOATS,
};
pub use weather_fx::{
    build_fx_vertices, flash_at, parse_flare_section, push_flares, push_lightning, FlareSettings,
    FlashState, FxCamera, ThunderboltSettings, WeatherFxMode, WeatherFxSettings, BOLT_COLOR,
    FX_MAX_QUADS, FX_UNIFORM_BYTES, FX_VERTEX_FLOATS, FX_VERTEX_STRIDE,
};
pub use weather_visual::{
    build_rain_vertices_visual, height_fog_antiderivative, height_fog_mix_cpu,
    height_fog_optical_depth, height_fog_transmittance, henyey_greenstein_phase, pack_env_uniform,
    rain_layer_quads, wet_albedo_factor, wet_gloss, wet_normal, wet_ripple, wet_spec_weight,
    wind_gust, wind_gust_envelope, HeightFogSettings, WeatherVisualSettings, ENV_UNIFORM_BYTES,
    ENV_UNIFORM_FLOATS, HEIGHT_FOG_EPS, HEIGHT_FOG_MAX_TAU, RAIN_FAR_FRACTION, RAIN_NEAR_FRACTION,
    RAIN_TWO_LAYER_MAX_QUADS, SKY_FOG_DISTANCE, WET_ALBEDO_DARKEN, WET_GLOSS_GAIN, WET_RIPPLE,
    WET_SPEC_ADD,
};
pub use weather_dynamic::{
    blend_weather, clamp_blend_secs, clamp_hold_secs, DynamicWeather, DynamicWeatherHour,
    DynamicWeatherSection, DynamicWeatherSections, EnvironmentDynamics, WeatherDynamicConfig,
    WeatherGraph, WeatherRegistry, WeatherWeight, DEFAULT_BLEND_SECS, DEFAULT_GRAPH_WEIGHTS,
    DEFAULT_HOLD_SECS, MAX_BLEND_SECS, MAX_HOLD_SECS, MAX_UPDATE_DT, MIN_BLEND_SECS,
    MIN_HOLD_SECS,
};
pub use view::{
    animate_default_views, animate_views, default_views, Camera, RenderView, ViewId, ViewParams,
    ViewPriority, ViewTarget,
};
pub use world::{
    WinterLeaves,
    MaterialBatch, ViewFocus, WorldBlendMode, WorldBumpEncoding, WorldDrawRange, WorldMesh,
    WorldStats, WorldTexture, WorldTextureFormat, WORLD_NO_TEXTURE, WORLD_VERTEX_FLOATS,
    WORLD_VERTEX_STRIDE,
};
pub use ui::{
    UiBatch, UiClip, UiDrawCmd, UiFrame, UiVertex, UI_MODE_SDF, UI_VERTEX_FLOATS, UI_VERTEX_STRIDE,
};
pub use water::{
    fresnel_schlick, water_depth_copy_wgsl, water_depth_opacity, water_high_wgsl,
    water_shoreline_fade, water_transmittance, water_wave_params, WaterMode, WaterWaveParams,
    WATER_ABSORPTION_RGB, WATER_DEPTH_UNIFORM_BYTES, WATER_F0, WATER_UNIFORM_BYTES,
    WATER_UNIFORM_FLOATS,
};
pub use details_render::{
    DetailDraw, DetailInstanceGpu, DetailMesh, DetailModelRange, DetailsStats,
    DETAIL_INSTANCE_FLOATS, DETAIL_INSTANCE_STRIDE, DETAIL_MAX_MODELS, DETAIL_VERTEX_FLOATS,
    DETAIL_VERTEX_STRIDE,
};
pub use skinned::{
    SkinnedInstance, SkinnedMaterial, SkinnedMesh, SkinnedStats, SkinnedVertex, SKIN_MAX_BONES,
    SKIN_VERTEX_STRIDE,
};
pub use cloud_registry::{cloud_layer_value, CloudLayerDef, CloudLayerRegistry};
pub use fx_registry::{fx_value, FxDef, FxRegistry};
pub use material_registry::{material_value, MaterialDef, MaterialRegistry};
pub use pass_registry::{
    post_fx_value, render_pass_value, PostFxDef, PostFxRegistry, RenderPassDef, RenderPassRegistry,
};
pub use render_registry::{RenderRegistries, RenderRegistryCounts, RenderRegistryRemoved};
pub use shader_registry::{shader_source_value, ShaderSourceDef, ShaderSourceRegistry};
pub use view_registry::{view_value, RenderViewRegistry, ViewDef};
pub use water_registry::{water_preset_value, WaterPresetDef, WaterPresetRegistry};
pub use weather_registry::{
    weather_class_cloud_kind, weather_profile_value, WeatherProfileDef, WeatherProfileRegistry,
};
