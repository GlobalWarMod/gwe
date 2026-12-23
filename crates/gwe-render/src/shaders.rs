//! WGSL sources for the test scene (mesh pipeline) and textured quads
//! (multi-view compositing and swapchain blit).

pub const SCENE_WGSL: &str = r#"
struct ObjectUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> obj: ObjectUniform;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var tex_sampler: sampler;

struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    let world = obj.model * vec4<f32>(in.pos, 1.0);
    out.clip = obj.view_proj * world;
    out.uv = in.uv;
    out.normal = (obj.model * vec4<f32>(in.normal, 0.0)).xyz;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let albedo = textureSample(tex, tex_sampler, in.uv);
    let n = normalize(in.normal);
    let l1 = normalize(vec3<f32>(0.45, 0.85, 0.35));
    let l2 = normalize(vec3<f32>(-0.6, 0.25, -0.7));
    var shade = 0.22 + 0.70 * max(dot(n, l1), 0.0) + 0.28 * max(dot(n, l2), 0.0);
    shade = clamp(shade, 0.0, 1.25);
    return vec4<f32>(albedo.rgb * shade, 1.0);
}
"#;

/// World geometry shader: the same lighting as [`SCENE_WGSL`], but the
/// per-view transform lives in group 0 while the material texture + sampler
/// live in group 1, so one shared vertex/index buffer can be drawn as many
/// material batches (one bind group per texture, no per-batch uniform copy).
pub const WORLD_WGSL: &str = r#"
struct WorldUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> obj: WorldUniform;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var tex_sampler: sampler;

struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    let world = obj.model * vec4<f32>(in.pos, 1.0);
    out.clip = obj.view_proj * world;
    out.uv = in.uv;
    out.normal = (obj.model * vec4<f32>(in.normal, 0.0)).xyz;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let albedo = textureSample(tex, tex_sampler, in.uv);
    let n = normalize(in.normal);
    let l1 = normalize(vec3<f32>(0.45, 0.85, 0.35));
    let l2 = normalize(vec3<f32>(-0.6, 0.25, -0.7));
    var shade = 0.22 + 0.70 * max(dot(n, l1), 0.0) + 0.28 * max(dot(n, l2), 0.0);
    shade = clamp(shade, 0.0, 1.25);
    return vec4<f32>(albedo.rgb * shade, 1.0);
}
"#;

pub const QUAD_WGSL: &str = r#"
struct QuadUniform {
    rect: vec4<f32>,
};
@group(0) @binding(0) var<uniform> quad: QuadUniform;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var tex_sampler: sampler;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
    );
    let p = corners[vi];
    var out: VsOut;
    out.clip = vec4<f32>(quad.rect.x + p.x * quad.rect.z, quad.rect.y - p.y * quad.rect.w, 0.0, 1.0);
    out.uv = p;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(tex, tex_sampler, in.uv);
}
"#;

/// Vertex/fragment shader of skinned (skeleton-bound) models.
///
/// Group 0 is the shared per-view scene binding (view_proj + albedo texture +
/// sampler); group 1 holds the per-instance transform/tint and the skinning
/// palette (`var<storage, read>` array of `global * inverse(bind)` matrices).
/// Each vertex blends up to 4 bone influences; bone ids are clamped to the
/// palette length so a malformed model cannot read out of bounds.
pub const SKINNED_WGSL: &str = r#"
struct SceneUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> scene: SceneUniform;
@group(0) @binding(1) var albedo_tex: texture_2d<f32>;
@group(0) @binding(2) var albedo_sampler: sampler;

struct InstanceUniform {
    model: mat4x4<f32>,
    tint: vec4<f32>,
};
@group(1) @binding(0) var<uniform> inst: InstanceUniform;
@group(1) @binding(1) var<storage, read> skin: array<mat4x4<f32>>;

struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) bones: vec4<u32>,
    @location(4) weights: vec4<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    // Weights arrive normalized; defend against degenerate input anyway.
    var w = in.weights;
    let wsum = w.x + w.y + w.z + w.w;
    if (wsum > 1e-6) {
        w = w / wsum;
    } else {
        w = vec4<f32>(1.0, 0.0, 0.0, 0.0);
    }
    let count = arrayLength(&skin);
    let last = select(0u, count - 1u, count > 0u);
    let b0 = min(in.bones.x, last);
    let b1 = min(in.bones.y, last);
    let b2 = min(in.bones.z, last);
    let b3 = min(in.bones.w, last);
    let p = vec4<f32>(in.pos, 1.0);
    let n = vec4<f32>(in.normal, 0.0);
    let skinned_p = skin[b0] * p * w.x + skin[b1] * p * w.y + skin[b2] * p * w.z + skin[b3] * p * w.w;
    let skinned_n = skin[b0] * n * w.x + skin[b1] * n * w.y + skin[b2] * n * w.z + skin[b3] * n * w.w;
    let world = inst.model * vec4<f32>(skinned_p.xyz, 1.0);
    out.clip = scene.view_proj * world;
    out.uv = in.uv;
    out.normal = (inst.model * vec4<f32>(skinned_n.xyz, 0.0)).xyz;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let albedo = textureSample(albedo_tex, albedo_sampler, in.uv);
    let n = normalize(in.normal);
    let l1 = normalize(vec3<f32>(0.45, 0.85, 0.35));
    let l2 = normalize(vec3<f32>(-0.6, 0.25, -0.7));
    var shade = 0.30 + 0.72 * max(dot(n, l1), 0.0) + 0.30 * max(dot(n, l2), 0.0);
    shade = clamp(shade, 0.0, 1.3);
    return vec4<f32>(albedo.rgb * inst.tint.rgb * shade, 1.0);
}
"#;