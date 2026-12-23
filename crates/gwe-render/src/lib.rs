//! `gwe-render` — FrameGraph, render views and the multi-camera renderer.
//!
//! Depends only on the `gwe-rhi` contract; no backend types leak in.

pub mod framegraph;
pub mod renderer;
pub mod scene;
pub mod shaders;
pub mod view;

pub use framegraph::{FrameGraph, PassNode, Schedule, TransientPool};
pub use renderer::{
    FrameReport, RenderStats, Renderer, RendererConfig, ViewFrameStat, ViewPass, ViewStats,
};
pub use view::{
    animate_default_views, default_views, Camera, RenderView, ViewId, ViewParams, ViewPriority,
    ViewTarget,
};