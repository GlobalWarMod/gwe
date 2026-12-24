//! `gwe-render` — FrameGraph, render views and the multi-camera renderer.
//!
//! Depends only on the `gwe-rhi` contract; no backend types leak in.

pub mod environment;
pub mod framegraph;
pub mod preset;
pub mod renderer;
pub mod scene;
pub mod shader_names;
pub mod shadow;
pub mod shaders;
pub mod skinned;
pub mod sky;
pub mod ui;
pub mod view;
pub mod water;
pub mod world;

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
    TonemapSettings, MAX_SHADOW_CASCADES, SHADOW_BATCH_UNIFORM_BYTES, SHADOW_PASS_UNIFORM_BYTES,
    SHADOW_UNIFORM_BYTES,
};
pub use framegraph::{FrameGraph, PassNode, Schedule, TransientPool};
pub use renderer::{
    build_rain_vertices, rain_quad_count, FrameReport, GpuPassStat, RainSettings, RenderStats,
    Renderer, RendererConfig, ShadowFrameStat, SkyTextures, ViewFrameStat, ViewPass, ViewStats,
    RAIN_DROP_LENGTH, RAIN_DROP_WIDTH, RAIN_MAX_QUADS, RAIN_SOURCE_OFFSET, RAIN_SOURCE_RADIUS,
};
pub use sky::{
    dir_from_hp, pack_sky_uniform, pack_sky_uniform_ex, SkySettings, Weather, SKY_UNIFORM_BYTES,
    SKY_UNIFORM_FLOATS,
};
pub use view::{
    animate_default_views, animate_views, default_views, Camera, RenderView, ViewId, ViewParams,
    ViewPriority, ViewTarget,
};
pub use world::{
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
pub use skinned::{
    SkinnedInstance, SkinnedMesh, SkinnedStats, SkinnedVertex, SKIN_MAX_BONES, SKIN_VERTEX_STRIDE,
};
