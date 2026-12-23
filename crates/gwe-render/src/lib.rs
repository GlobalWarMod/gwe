//! `gwe-render` — FrameGraph, render views and the multi-camera renderer.
//!
//! Depends only on the `gwe-rhi` contract; no backend types leak in.

pub mod framegraph;
pub mod renderer;
pub mod scene;
pub mod shaders;
pub mod skinned;
pub mod view;
pub mod world;

pub use framegraph::{FrameGraph, PassNode, Schedule, TransientPool};
pub use renderer::{
    FrameReport, GpuPassStat, RenderStats, Renderer, RendererConfig, ViewFrameStat, ViewPass,
    ViewStats,
};
pub use view::{
    animate_default_views, animate_views, default_views, Camera, RenderView, ViewId, ViewParams,
    ViewPriority, ViewTarget,
};
pub use world::{
    MaterialBatch, ViewFocus, WorldMesh, WorldStats, WorldTexture, WORLD_VERTEX_FLOATS,
    WORLD_VERTEX_STRIDE,
};
pub use skinned::{
    SkinnedInstance, SkinnedMesh, SkinnedStats, SkinnedVertex, SKIN_MAX_BONES, SKIN_VERTEX_STRIDE,
};
