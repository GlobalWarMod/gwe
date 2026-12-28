//! Render views: first-class cameras/targets of a frame (multi-camera, R9).

use glam::{Mat4, Vec3};

/// Stable view identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ViewId(pub u32);

impl ViewId {
    pub const PRIMARY: ViewId = ViewId(0);
    pub const SCOPE_LENS: ViewId = ViewId(1);
    pub const REAR_VIEW: ViewId = ViewId(2);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewPriority {
    Critical,
    High,
    Low,
}

/// Where a view's final image goes.
#[derive(Clone, Debug, PartialEq)]
pub enum ViewTarget {
    /// Primary view presented to the window swapchain (rendered offscreen
    /// internally so it can be blitted and read back).
    Swapchain,
    /// Offscreen render target with explicit logical size.
    Offscreen { width: u32, height: u32 },
}

impl ViewTarget {
    pub fn logical_size(&self, primary: (u32, u32)) -> (u32, u32) {
        match self {
            ViewTarget::Swapchain => primary,
            ViewTarget::Offscreen { width, height } => (*width, *height),
        }
    }
}

/// Perspective camera.
#[derive(Clone, Copy, Debug)]
pub struct Camera {
    pub position: Vec3,
    pub target: Vec3,
    pub up: Vec3,
    pub fov_y_deg: f32,
    pub near: f32,
    pub far: f32,
}

impl Camera {
    pub fn look_at(position: Vec3, target: Vec3, fov_y_deg: f32) -> Self {
        Self {
            position,
            target,
            up: Vec3::Y,
            fov_y_deg,
            near: 0.05,
            far: 300.0,
        }
    }

    pub fn view_proj(&self, aspect: f32) -> Mat4 {
        let view = glam::camera::rh::view::look_at_mat4(self.position, self.target, self.up);
        let proj = glam::camera::rh::proj::directx::perspective(
            self.fov_y_deg.to_radians(),
            aspect.max(0.01),
            self.near,
            self.far,
        );
        proj * view
    }
}

/// Per-view parameters (independent of the shared world snapshot).
#[derive(Clone, Debug)]
pub struct ViewParams {
    /// Optical zoom multiplier applied to the camera FOV.
    pub zoom: f32,
    /// Exposure multiplier (reserved for post-processing).
    pub exposure: f32,
}

impl Default for ViewParams {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            exposure: 1.0,
        }
    }
}

/// One camera/target pair rendered by the multi-view renderer.
#[derive(Clone, Debug)]
pub struct RenderView {
    pub id: ViewId,
    pub name: String,
    pub camera: Camera,
    pub target: ViewTarget,
    /// Layer mask selecting which scene layers are visible.
    pub layer_mask: u32,
    /// Resolution scale applied to the offscreen target size.
    pub resolution_scale: f32,
    /// Render every Nth frame (1 = every frame).
    pub frame_interval: u32,
    pub priority: ViewPriority,
    pub lod_bias: f32,
    pub max_distance: f32,
    pub params: ViewParams,
}

impl RenderView {
    /// Offscreen target size after `resolution_scale`.
    pub fn render_size(&self, primary: (u32, u32)) -> (u32, u32) {
        let (lw, lh) = self.target.logical_size(primary);
        let s = self.resolution_scale.clamp(0.05, 4.0);
        (
            ((lw as f32) * s).round().max(1.0) as u32,
            ((lh as f32) * s).round().max(1.0) as u32,
        )
    }

    /// Whether this view is due on the given (0-based) frame index.
    pub fn is_due(&self, frame_index: u64) -> bool {
        if self.priority == ViewPriority::Critical {
            return true;
        }
        frame_index % (self.frame_interval.max(1) as u64) == 0
    }
}

pub(crate) fn primary_view() -> RenderView {
    RenderView {
        id: ViewId::PRIMARY,
        name: "Primary".to_string(),
        camera: Camera::look_at(Vec3::new(7.0, 2.2, 0.0), Vec3::new(0.0, 1.0, 0.0), 60.0),
        target: ViewTarget::Swapchain,
        layer_mask: 0xFFFF_FFFF,
        resolution_scale: 1.0,
        frame_interval: 1,
        priority: ViewPriority::Critical,
        lod_bias: 0.0,
        max_distance: 200.0,
        params: ViewParams::default(),
    }
}

/// Default multi-camera set: Primary (swapchain), ScopeLens (3D scope, own
/// FOV, square target), RearView (view from the back, updated every 2nd frame).
pub fn default_views(_primary: (u32, u32)) -> Vec<RenderView> {
    vec![
        primary_view(),
        RenderView {
            id: ViewId::SCOPE_LENS,
            name: "ScopeLens".to_string(),
            camera: Camera::look_at(Vec3::new(-3.2, 2.4, 2.6), Vec3::new(0.0, 1.0, 0.0), 28.0),
            target: ViewTarget::Offscreen {
                width: 320,
                height: 320,
            },
            layer_mask: 0xFFFF_FFFF,
            resolution_scale: 1.0,
            frame_interval: 1,
            priority: ViewPriority::High,
            lod_bias: 0.0,
            max_distance: 200.0,
            params: ViewParams {
                zoom: 2.0,
                exposure: 1.0,
            },
        },
        RenderView {
            id: ViewId::REAR_VIEW,
            name: "RearView".to_string(),
            camera: Camera::look_at(Vec3::new(-7.0, 2.8, 0.0), Vec3::new(0.0, 1.0, 0.0), 70.0),
            target: ViewTarget::Offscreen {
                width: 320,
                height: 180,
            },
            layer_mask: 0xFFFF_FFFF,
            resolution_scale: 1.0,
            frame_interval: 2,
            priority: ViewPriority::Low,
            lod_bias: 1.0,
            max_distance: 120.0,
            params: ViewParams {
                zoom: 1.0,
                exposure: 1.0,
            },
        },
    ]
}

/// Both optical surfaces need the current pose on their first visible frame.
pub(crate) fn optic_views(primary: (u32, u32)) -> Vec<RenderView> {
    let mut views = default_views(primary);
    for (view, side) in views[1..].iter_mut().zip([512, 256]) {
        view.target = ViewTarget::Offscreen { width: side, height: side };
        view.frame_interval = 1;
    }
    views
}

/// Animate the default views around the default focus (test scene: the cube
/// cluster at the origin) for the given time in seconds.
pub fn animate_default_views(views: &mut [RenderView], time_s: f32) {
    animate_views(views, crate::world::ViewFocus::default(), time_s);
}

/// Orbit radius / height of the default views, as fractions of the scene radius.
const PRIMARY_ORBIT: f32 = 0.72;
const PRIMARY_HEIGHT: f32 = 0.11;
const SCOPE_ORBIT: f32 = 0.42;
const SCOPE_HEIGHT: f32 = 0.09;
const REAR_ORBIT: f32 = 0.85;
const REAR_HEIGHT: f32 = 0.20;

/// Places all default views around `focus` and animates them for the given
/// time (seconds): primary orbits the scene, scope lens orbits closer with a
/// narrow FOV, rear view watches from the opposite side.
///
/// The layout is the same for the test scene and for real levels — only the
/// focus point/radius change, so near/far planes and orbit distances scale
/// with the scene size.
pub fn animate_views(views: &mut [RenderView], focus: crate::world::ViewFocus, time_s: f32) {
    let center = focus.center;
    let r = focus.radius.max(1.0);
    let near = (r * 0.002).max(0.05);
    let far = (r * 12.0).max(300.0);
    if let Some(v) = views.iter_mut().find(|v| v.id == ViewId::PRIMARY) {
        let a = time_s * 0.32;
        let orbit = r * PRIMARY_ORBIT;
        v.camera.position = Vec3::new(
            center.x + a.cos() * orbit,
            center.y + r * PRIMARY_HEIGHT + (time_s * 0.5).sin() * r * 0.04,
            center.z + a.sin() * orbit,
        );
        v.camera.target = center;
        v.camera.fov_y_deg = 58.0;
        v.camera.near = near;
        v.camera.far = far;
    }
    if let Some(v) = views.iter_mut().find(|v| v.id == ViewId::SCOPE_LENS) {
        let a = -time_s * 0.55 + 1.1;
        let orbit = r * SCOPE_ORBIT;
        v.camera.position = Vec3::new(
            center.x + a.cos() * orbit,
            center.y + r * SCOPE_HEIGHT + (time_s * 0.8).sin() * r * 0.03,
            center.z + a.sin() * orbit,
        );
        v.camera.target = center;
        // Narrow FOV * zoom => clear magnified 3D scope image.
        v.camera.fov_y_deg = 24.0;
        v.camera.near = near;
        v.camera.far = far;
    }
    if let Some(v) = views.iter_mut().find(|v| v.id == ViewId::REAR_VIEW) {
        let a = time_s * 0.32 + std::f32::consts::PI;
        let orbit = r * REAR_ORBIT;
        v.camera.position = Vec3::new(
            center.x + a.cos() * orbit,
            center.y + r * REAR_HEIGHT,
            center.z + a.sin() * orbit,
        );
        v.camera.target = center;
        v.camera.fov_y_deg = 68.0;
        v.camera.near = near;
        v.camera.far = far;
    }
}