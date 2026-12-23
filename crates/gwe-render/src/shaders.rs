//! WGSL sources: scene / world / skinned pipelines with shared environment
//! lighting (Lambert sun + ambient + exponential depth fog), the UI pass and
//! the textured quads used for multi-view compositing / swapchain blit.

/// Environment uniform shared by all scene shaders (64 bytes):
/// `sun_dir.xyz = direction to sun, sun_dir.w = sun intensity`,
/// `sun_color.rgb`, `ambient.rgb`, `fog_color.rgb + density in .w`.
const ENV_STRUCT: &str = r#"
struct EnvironmentUniform {
    sun_dir: vec4<f32>,
    sun_color: vec4<f32>,
    ambient: vec4<f32>,
    fog_color: vec4<f32>,
};

fn safe_normalize(v: vec3<f32>) -> vec3<f32> {
    let len = length(v);
    return select(vec3<f32>(0.0, 1.0, 0.0), v / max(len, 1e-6), len > 1e-6);
}

fn shade_surface(albedo: vec3<f32>, normal: vec3<f32>, depth: f32, env: EnvironmentUniform) -> vec3<f32> {
    let n = safe_normalize(normal);
    let l = safe_normalize(env.sun_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    let light = env.ambient.rgb + env.sun_color.rgb * (env.sun_dir.w * ndl);
    let lit = albedo * light;
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(depth, 0.0)), 0.0, 1.0);
    return mix(lit, env.fog_color.rgb, fog);
}
"#;

/// Textured scene test object shader: group 0 holds the per-object uniform
/// (view_proj + model), the albedo texture, its sampler and the environment.
pub fn scene_wgsl() -> String {
    format!(
        r#"struct ObjectUniform {{
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
}};
@group(0) @binding(0) var<uniform> obj: ObjectUniform;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var tex_sampler: sampler;
@group(0) @binding(3) var<uniform> env: EnvironmentUniform;
{ENV_STRUCT}
struct VsIn {{
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
}};
struct VsOut {{
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) depth: f32,
}};

@vertex
fn vs_main(in: VsIn) -> VsOut {{
    var out: VsOut;
    let world = obj.model * vec4<f32>(in.pos, 1.0);
    out.clip = obj.view_proj * world;
    out.uv = in.uv;
    out.normal = (obj.model * vec4<f32>(in.normal, 0.0)).xyz;
    out.depth = max(out.clip.w, 0.0);
    return out;
}}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    let albedo = textureSample(tex, tex_sampler, in.uv);
    return vec4<f32>(shade_surface(albedo.rgb, in.normal, in.depth, env), 1.0);
}}"#
    )
}

/// World geometry shader: per-view transform in group 0 (binding 0 uniform,
/// binding 1 environment) and the per-material texture + sampler in group 1,
/// so one shared vertex/index buffer is drawn as many material batches (one
/// bind group per texture, no per-batch uniform copy).
pub fn world_wgsl() -> String {
    format!(
        r#"struct WorldUniform {{
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
}};
@group(0) @binding(0) var<uniform> obj: WorldUniform;
@group(0) @binding(1) var<uniform> env: EnvironmentUniform;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var tex_sampler: sampler;
{ENV_STRUCT}
struct VsIn {{
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
}};
struct VsOut {{
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) depth: f32,
}};

@vertex
fn vs_main(in: VsIn) -> VsOut {{
    var out: VsOut;
    let world = obj.model * vec4<f32>(in.pos, 1.0);
    out.clip = obj.view_proj * world;
    out.uv = in.uv;
    out.normal = (obj.model * vec4<f32>(in.normal, 0.0)).xyz;
    out.depth = max(out.clip.w, 0.0);
    return out;
}}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    let albedo = textureSample(tex, tex_sampler, in.uv);
    return vec4<f32>(shade_surface(albedo.rgb, in.normal, in.depth, env), 1.0);
}}"#
    )
}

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

/// Legacy per-instance skinned pipeline (one bind group per instance):
/// group 0 is the shared per-view scene binding (view_proj + albedo texture +
/// sampler + environment); group 1 holds the per-instance transform/tint and
/// the skinning palette (`var<storage, read>` array of `global *
/// inverse(bind)` matrices).
pub fn skinned_wgsl() -> String {
    format!(
        r#"struct SceneUniform {{
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
}};
@group(0) @binding(0) var<uniform> scene: SceneUniform;
@group(0) @binding(1) var albedo_tex: texture_2d<f32>;
@group(0) @binding(2) var albedo_sampler: sampler;
@group(0) @binding(3) var<uniform> env: EnvironmentUniform;

struct InstanceUniform {{
    model: mat4x4<f32>,
    tint: vec4<f32>,
}};
@group(1) @binding(0) var<uniform> inst: InstanceUniform;
@group(1) @binding(1) var<storage, read> skin: array<mat4x4<f32>>;
{ENV_STRUCT}
struct VsIn {{
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) bones: vec4<u32>,
    @location(4) weights: vec4<f32>,
}};
struct VsOut {{
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) depth: f32,
}};

@vertex
fn vs_main(in: VsIn) -> VsOut {{
    var out: VsOut;
    // Weights arrive normalized; defend against degenerate input anyway.
    var w = in.weights;
    let wsum = w.x + w.y + w.z + w.w;
    if (wsum > 1e-6) {{
        w = w / wsum;
    }} else {{
        w = vec4<f32>(1.0, 0.0, 0.0, 0.0);
    }}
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
    out.depth = max(out.clip.w, 0.0);
    return out;
}}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    let albedo = textureSample(albedo_tex, albedo_sampler, in.uv);
    return vec4<f32>(shade_surface(albedo.rgb * inst.tint.rgb, in.normal, in.depth, env), 1.0);
}}"#
    )
}

/// Batched skinned pipeline: every instance of the mesh is drawn with ONE
/// draw call. Group 0 is the per-view scene binding (`view_proj` + palette
/// stride in `bones.x`, albedo texture, sampler, environment); group 1 holds
/// two read-only storage buffers: `instances` (per-instance `model` + `tint`,
/// addressed by builtin `instance_index`) and `skin` (all palettes laid out
/// contiguously, `bones` matrices per instance).
pub fn skinned_batch_wgsl() -> String {
    format!(
        r#"struct BatchSceneUniform {{
    view_proj: mat4x4<f32>,
    bones: vec4<u32>,
}};
@group(0) @binding(0) var<uniform> scene: BatchSceneUniform;
@group(0) @binding(1) var albedo_tex: texture_2d<f32>;
@group(0) @binding(2) var albedo_sampler: sampler;
@group(0) @binding(3) var<uniform> env: EnvironmentUniform;

struct BatchInstance {{
    model: mat4x4<f32>,
    tint: vec4<f32>,
}};
@group(1) @binding(0) var<storage, read> instances: array<BatchInstance>;
@group(1) @binding(1) var<storage, read> skin: array<mat4x4<f32>>;
{ENV_STRUCT}
struct VsIn {{
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) bones: vec4<u32>,
    @location(4) weights: vec4<f32>,
}};
struct VsOut {{
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) depth: f32,
    @location(3) tint: vec4<f32>,
}};

@vertex
fn vs_main(in: VsIn, @builtin(instance_index) instance_index: u32) -> VsOut {{
    var out: VsOut;
    var w = in.weights;
    let wsum = w.x + w.y + w.z + w.w;
    if (wsum > 1e-6) {{
        w = w / wsum;
    }} else {{
        w = vec4<f32>(1.0, 0.0, 0.0, 0.0);
    }}
    let inst = instances[instance_index];
    let bones = scene.bones.x;
    let last = select(0u, bones - 1u, bones > 0u);
    let base = instance_index * max(bones, 1u);
    let b0 = min(in.bones.x, last);
    let b1 = min(in.bones.y, last);
    let b2 = min(in.bones.z, last);
    let b3 = min(in.bones.w, last);
    let p = vec4<f32>(in.pos, 1.0);
    let n = vec4<f32>(in.normal, 0.0);
    let skinned_p = skin[base + b0] * p * w.x + skin[base + b1] * p * w.y + skin[base + b2] * p * w.z + skin[base + b3] * p * w.w;
    let skinned_n = skin[base + b0] * n * w.x + skin[base + b1] * n * w.y + skin[base + b2] * n * w.z + skin[base + b3] * n * w.w;
    let world = inst.model * vec4<f32>(skinned_p.xyz, 1.0);
    out.clip = scene.view_proj * world;
    out.uv = in.uv;
    out.normal = (inst.model * vec4<f32>(skinned_n.xyz, 0.0)).xyz;
    out.depth = max(out.clip.w, 0.0);
    out.tint = inst.tint;
    return out;
}}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {{
    let albedo = textureSample(albedo_tex, albedo_sampler, in.uv);
    return vec4<f32>(shade_surface(albedo.rgb * in.tint.rgb, in.normal, in.depth, env), 1.0);
}}"#
    )
}

/// UI pass: pixel-space vertices (origin top-left, +Y down) mapped through
/// the target size uniform; straight-alpha color multiplied with the texture
/// and blended source-over by the pipeline (no depth test).
pub const UI_WGSL: &str = r#"
struct UiViewport {
    size: vec2<f32>,
    _pad: vec2<f32>,
};
@group(0) @binding(0) var<uniform> ui: UiViewport;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var tex_sampler: sampler;

struct VsIn {
    @location(0) pos: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    let safe_w = max(ui.size.x, 1.0);
    let safe_h = max(ui.size.y, 1.0);
    let ndc_x = (in.pos.x / safe_w) * 2.0 - 1.0;
    let ndc_y = 1.0 - (in.pos.y / safe_h) * 2.0;
    out.clip = vec4<f32>(ndc_x, ndc_y, 0.0, 1.0);
    out.uv = in.uv;
    out.color = in.color;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let texel = textureSample(tex, tex_sampler, in.uv);
    return vec4<f32>(texel.rgb * in.color.rgb, texel.a * in.color.a);
}
"#;
