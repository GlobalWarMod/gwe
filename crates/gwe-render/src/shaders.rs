//! WGSL sources: scene / world / skinned pipelines with shared environment
//! lighting (Lambert sun + ambient + exponential depth fog + CSM shadows +
//! exposure/tonemap), the depth-only shadow pass shaders, the UI pass and the
//! textured quads used for multi-view compositing / swapchain blit.

/// Environment uniform shared by all scene shaders (64 bytes):
/// `sun_dir.xyz = direction to sun, sun_dir.w = sun intensity`,
/// `sun_color.rgb`, `ambient.rgb`, `fog_color.rgb + density in .w`.
///
/// The two `vec4` padding slots hold the tone mapping controls:
/// `sun_color.w` = exposure, `ambient.w` = tone map mode code
/// (`0` = none, `1` = Reinhard, `2` = ACES).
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

fn tonemap_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {
    let exposure = select(1.0, env.sun_color.w, env.sun_color.w > 0.0);
    let mode = env.ambient.w;
    if (mode < 0.5) {
        // Identity path when exposure == 1.0 (multiplying by 1.0 is exact).
        return c * exposure;
    }
    let x = max(c, vec3<f32>(0.0, 0.0, 0.0)) * exposure;
    if (mode < 1.5) {
        return clamp(x / (vec3<f32>(1.0, 1.0, 1.0) + x), vec3<f32>(0.0, 0.0, 0.0), vec3<f32>(1.0, 1.0, 1.0));
    }
    let a = 2.51;
    let b = 0.03;
    let cc = 2.43;
    let d = 0.59;
    let e = 0.14;
    let mapped = (x * (a * x + vec3<f32>(b, b, b)))
        / (x * (cc * x + vec3<f32>(d, d, d)) + vec3<f32>(e, e, e));
    return clamp(mapped, vec3<f32>(0.0, 0.0, 0.0), vec3<f32>(1.0, 1.0, 1.0));
}

fn shade_surface(albedo: vec3<f32>, normal: vec3<f32>, depth: f32, env: EnvironmentUniform, shadow_vis: f32) -> vec3<f32> {
    let n = safe_normalize(normal);
    let l = safe_normalize(env.sun_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    let light = env.ambient.rgb + env.sun_color.rgb * (env.sun_dir.w * ndl * shadow_vis);
    let lit = albedo * light;
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(depth, 0.0)), 0.0, 1.0);
    return tonemap_color(mix(lit, env.fog_color.rgb, fog), env);
}
"#;

/// Shared CSM shadow sampling block (`__GROUP__` = WGSL bind group index of
/// the per-view shadow bind group: 1 for the scene pipeline, 2 for the others).
const SHADOW_TEMPLATE: &str = r#"
struct ShadowUniform {
    mats: array<mat4x4<f32>, 4>,
    splits: vec4<f32>,
    params: vec4<f32>,
    params2: vec4<f32>,
    _pad: vec4<f32>,
};
@group(__GROUP__) @binding(0) var<uniform> shadow: ShadowUniform;
@group(__GROUP__) @binding(1) var shadow_map0: texture_depth_2d;
@group(__GROUP__) @binding(2) var shadow_map1: texture_depth_2d;
@group(__GROUP__) @binding(3) var shadow_map2: texture_depth_2d;
@group(__GROUP__) @binding(4) var shadow_map3: texture_depth_2d;

fn shadow_load(cascade: u32, coord: vec2<i32>) -> f32 {
    if (cascade == 0u) {
        return textureLoad(shadow_map0, coord, 0);
    }
    if (cascade == 1u) {
        return textureLoad(shadow_map1, coord, 0);
    }
    if (cascade == 2u) {
        return textureLoad(shadow_map2, coord, 0);
    }
    return textureLoad(shadow_map3, coord, 0);
}

// Returns the visibility of the sun at `world_pos` (1.0 = fully lit).
// Cascade selection by view depth, normal-offset + depth bias, manual PCF
// comparison against the depth textures (no sampler / compare sampler).
fn shadow_visibility(world_pos: vec3<f32>, normal: vec3<f32>, view_depth: f32) -> f32 {
    if (shadow.params.x < 0.5) {
        return 1.0;
    }
    let cascades = u32(shadow.params2.x);
    let res = i32(shadow.params2.y);
    let radius = i32(shadow.params2.z);
    let depth_bias = shadow.params.y;
    let normal_bias = shadow.params.z;
    let strength = shadow.params.w;

    var c: u32 = 0u;
    if (view_depth >= shadow.splits.x) {
        c = 1u;
    }
    if (view_depth >= shadow.splits.y) {
        c = 2u;
    }
    if (view_depth >= shadow.splits.z) {
        c = 3u;
    }
    if (c >= cascades || view_depth >= shadow.splits.w) {
        return 1.0;
    }
    let n = safe_normalize(normal);
    let lc = shadow.mats[c] * vec4<f32>(world_pos + n * normal_bias, 1.0);
    if (lc.w <= 1e-6) {
        return 1.0;
    }
    let ndc = lc.xyz / lc.w;
    if (ndc.x < -1.0 || ndc.x > 1.0 || ndc.y < -1.0 || ndc.y > 1.0 || ndc.z < 0.0 || ndc.z > 1.0) {
        return 1.0;
    }
    let uv = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    let res_v = max(res, 1);
    let center = vec2<i32>(floor(uv * f32(res_v)));
    let max_coord = vec2<i32>(res_v - 1, res_v - 1);
    let cmp_depth = ndc.z - depth_bias;
    var sum = 0.0;
    var count = 0.0;
    for (var dy = -radius; dy <= radius; dy = dy + 1) {
        for (var dx = -radius; dx <= radius; dx = dx + 1) {
            let coord = clamp(center + vec2<i32>(dx, dy), vec2<i32>(0, 0), max_coord);
            let stored = shadow_load(c, coord);
            sum = sum + select(0.0, 1.0, cmp_depth <= stored);
            count = count + 1.0;
        }
    }
    let vis = sum / max(count, 1.0);
    return mix(1.0, vis, strength);
}
"#;

fn shadow_block(group: u32) -> String {
    SHADOW_TEMPLATE.replace("__GROUP__", &group.to_string())
}

/// Substitutes the shared WGSL chunks into a shader template.
fn assemble(template: &str, shadow_group: u32) -> String {
    template
        .replace("__ENV__", ENV_STRUCT)
        .replace("__SHADOW__", &shadow_block(shadow_group))
}

/// Textured scene test object shader: group 0 holds the per-object uniform
/// (view_proj + model), the albedo texture, its sampler and the environment;
/// group 1 holds the per-view shadow sampling resources.
pub fn scene_wgsl() -> String {
    assemble(
        r#"struct ObjectUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> obj: ObjectUniform;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var tex_sampler: sampler;
@group(0) @binding(3) var<uniform> env: EnvironmentUniform;
__ENV__
__SHADOW__
struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) depth: f32,
    @location(3) world_pos: vec3<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    let world = obj.model * vec4<f32>(in.pos, 1.0);
    out.clip = obj.view_proj * world;
    out.uv = in.uv;
    out.normal = (obj.model * vec4<f32>(in.normal, 0.0)).xyz;
    out.depth = max(out.clip.w, 0.0);
    out.world_pos = world.xyz;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let albedo = textureSample(tex, tex_sampler, in.uv);
    let vis = shadow_visibility(in.world_pos, in.normal, in.depth);
    return vec4<f32>(shade_surface(albedo.rgb, in.normal, in.depth, env, vis), 1.0);
}"#,
        1,
    )
}

/// World geometry shader: per-view transform in group 0 (binding 0 uniform,
/// binding 1 environment) and the per-material textures in group 1, so one
/// shared vertex/index buffer is drawn as many material batches (one bind
/// group per material, no per-batch uniform copy). Group 2 = shadows.
///
/// Material bindings (group 1): 0 base texture, 1 repeat sampler, 2 static
/// lightmap (`lmap#<sector>_1`), 3 detail texture (THM `detail_name`),
/// 4 `MaterialUniform` (`params = { lmap_mode, detail_scale, blend_code, 0 }`:
/// `lmap_mode` 0 = none / 1 = vertex `lm_uv` / 2 = base uv; `blend_code`
/// matches [`crate::WorldBlendMode::code`]), 5 clamp sampler for the lightmap.
///
/// Vertex attributes: 0 position, 1 base uv, 2 normal, 3 lightmap uv
/// (`TEXCOORD1`, unpacked from the X-Ray `SHORT2`/32768).
///
/// Lighting: without a lightmap the existing Lambert sun + ambient term is
/// used; with a lightmap the baked light replaces it (`2 * lmap.rgb`, as in
/// X-Ray `lmape.ps`) plus a reduced dynamic sun term. Detail textures
/// modulate the base color as `base * 2 * detail` and fade to neutral
/// (`detail * 0.5`) with distance (`dt_params` range 50 m, `calc_detail`).
/// `AlphaTest` discards base alpha below 0.5; `AlphaBlend` outputs base alpha;
/// `Additive` (glow / light planes) is emitted unlit.
pub fn world_wgsl() -> String {
    assemble(
        r#"struct WorldUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
};
struct MaterialUniform {
    params: vec4<f32>,
};
@group(0) @binding(0) var<uniform> obj: WorldUniform;
@group(0) @binding(1) var<uniform> env: EnvironmentUniform;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var tex_sampler: sampler;
@group(1) @binding(2) var lmap_tex: texture_2d<f32>;
@group(1) @binding(3) var detail_tex: texture_2d<f32>;
@group(1) @binding(4) var<uniform> material: MaterialUniform;
@group(1) @binding(5) var lmap_sampler: sampler;
@group(1) @binding(6) var hemi_tex: texture_2d<f32>;
__ENV__
__SHADOW__
struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) lm_uv: vec2<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) lm_uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) depth: f32,
    @location(4) world_pos: vec3<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    let world = obj.model * vec4<f32>(in.pos, 1.0);
    out.clip = obj.view_proj * world;
    out.uv = in.uv;
    out.lm_uv = in.lm_uv;
    out.normal = (obj.model * vec4<f32>(in.normal, 0.0)).xyz;
    out.depth = max(out.clip.w, 0.0);
    out.world_pos = world.xyz;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let lmap_mode = material.params.x;
    let detail_scale = material.params.y;
    let blend_code = material.params.z;
    let base = textureSample(tex, tex_sampler, in.uv);
    // Alpha test (cutout): discard transparent texels of opaque candidates.
    if (blend_code > 0.5 && blend_code < 1.5) {
        if (base.a < 0.5) {
            discard;
        }
    }
    var albedo = base.rgb;
    if (detail_scale > 0.0) {
        // X-Ray detail: base * 2 * detail, fading to neutral (0.5) with
        // distance (dt_params.w = 1/50 m, `calc_detail`).
        let d = textureSample(detail_tex, tex_sampler, in.uv * detail_scale).rgb;
        let dtl = min(pow(in.depth * 0.02, 2.0), 1.0);
        let dt_mul = 1.0 - dtl;
        let dt_add = 0.5 * dtl;
        albedo = albedo * (2.0 * (d * dt_mul + vec3<f32>(dt_add, dt_add, dt_add)));
    }
    let n = safe_normalize(in.normal);
    let l = safe_normalize(env.sun_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    let vis = shadow_visibility(in.world_pos, in.normal, in.depth);
    let sun = env.sun_color.rgb * (env.sun_dir.w * ndl * vis);
    var color: vec3<f32>;
    var alpha = 1.0;
    if (blend_code > 2.5) {
        // Additive (glow / light planes): self-lit emission, no lighting.
        color = albedo;
    } else if (lmap_mode > 0.5) {
        let luv = select(in.lm_uv, in.uv, lmap_mode > 1.5);
        let lm = textureSample(lmap_tex, lmap_sampler, luv);
        // Page 2 of the lightmap (`lmap#<sector>_2`, X-Ray `s_hemi`):
        // alpha = hemisphere occlusion, green = static sun mask. Missing
        // pages bind a white 1x1 (occlusion and sun mask = 1).
        let hm = textureSample(hemi_tex, lmap_sampler, luv);
        // X-Ray bakes the static light and scales the final light by 2
        // (`lmape.ps`: `final = light * base * 2`).
        // Occluded spots keep a floor of the ambient term (X-Ray adds its
        // own `L_ambient`/hemi term on top of the baked light).
        let light = 2.0 * (lm.rgb + env.ambient.rgb * (0.6 + 0.4 * hm.a) + sun * hm.g);
        color = albedo * light;
    } else {
        color = albedo * (env.ambient.rgb + sun);
    }
    if (blend_code > 1.5 && blend_code < 2.5) {
        alpha = base.a;
    }
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(in.depth, 0.0)), 0.0, 1.0);
    let fogged = mix(color, env.fog_color.rgb, fog);
    return vec4<f32>(tonemap_color(fogged, env), alpha);
}"#,
        2,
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
/// inverse(bind)` matrices). Group 2 = shadows.
pub fn skinned_wgsl() -> String {
    assemble(
        r#"struct SceneUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> scene: SceneUniform;
@group(0) @binding(1) var albedo_tex: texture_2d<f32>;
@group(0) @binding(2) var albedo_sampler: sampler;
@group(0) @binding(3) var<uniform> env: EnvironmentUniform;

struct InstanceUniform {
    model: mat4x4<f32>,
    tint: vec4<f32>,
};
@group(1) @binding(0) var<uniform> inst: InstanceUniform;
@group(1) @binding(1) var<storage, read> skin: array<mat4x4<f32>>;
__ENV__
__SHADOW__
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
    @location(2) depth: f32,
    @location(3) world_pos: vec3<f32>,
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
    out.depth = max(out.clip.w, 0.0);
    out.world_pos = world.xyz;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let albedo = textureSample(albedo_tex, albedo_sampler, in.uv);
    let vis = shadow_visibility(in.world_pos, in.normal, in.depth);
    return vec4<f32>(shade_surface(albedo.rgb * inst.tint.rgb, in.normal, in.depth, env, vis), 1.0);
}"#,
        2,
    )
}

/// Batched skinned pipeline: every instance of the mesh is drawn with ONE
/// draw call. Group 0 is the per-view scene binding (`view_proj` + palette
/// stride in `bones.x`, albedo texture, sampler, environment); group 1 holds
/// two read-only storage buffers: `instances` (per-instance `model` + `tint`,
/// addressed by builtin `instance_index`) and `skin` (all palettes laid out
/// contiguously, `bones` matrices per instance). Group 2 = shadows.
pub fn skinned_batch_wgsl() -> String {
    assemble(
        r#"struct BatchSceneUniform {
    view_proj: mat4x4<f32>,
    bones: vec4<u32>,
};
@group(0) @binding(0) var<uniform> scene: BatchSceneUniform;
@group(0) @binding(1) var albedo_tex: texture_2d<f32>;
@group(0) @binding(2) var albedo_sampler: sampler;
@group(0) @binding(3) var<uniform> env: EnvironmentUniform;

struct BatchInstance {
    model: mat4x4<f32>,
    tint: vec4<f32>,
};
@group(1) @binding(0) var<storage, read> instances: array<BatchInstance>;
@group(1) @binding(1) var<storage, read> skin: array<mat4x4<f32>>;
__ENV__
__SHADOW__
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
    @location(2) depth: f32,
    @location(3) tint: vec4<f32>,
    @location(4) world_pos: vec3<f32>,
};

@vertex
fn vs_main(in: VsIn, @builtin(instance_index) instance_index: u32) -> VsOut {
    var out: VsOut;
    var w = in.weights;
    let wsum = w.x + w.y + w.z + w.w;
    if (wsum > 1e-6) {
        w = w / wsum;
    } else {
        w = vec4<f32>(1.0, 0.0, 0.0, 0.0);
    }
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
    out.world_pos = world.xyz;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let albedo = textureSample(albedo_tex, albedo_sampler, in.uv);
    let vis = shadow_visibility(in.world_pos, in.normal, in.depth);
    return vec4<f32>(shade_surface(albedo.rgb * in.tint.rgb, in.normal, in.depth, env, vis), 1.0);
}"#,
        2,
    )
}

/// Depth-only shadow pass shader for static geometry (world mesh batches and
/// scene test objects): group 0 binding 0 = `{ view_proj: light matrix,
/// model: object matrix }`. No fragment stage.
pub const SHADOW_WGSL: &str = r#"
struct ShadowPassUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> light_pass: ShadowPassUniform;
struct VsIn {
    @location(0) pos: vec3<f32>,
};
@vertex
fn vs_main(in: VsIn) -> @builtin(position) vec4<f32> {
    return light_pass.view_proj * light_pass.model * vec4<f32>(in.pos, 1.0);
}
"#;

/// Depth-only shadow pass shader for the per-instance skinned pipeline:
/// group 0 = `{ light view_proj, identity model }`, group 1 = the existing
/// per-instance skinning bind group (instance uniform + palette storage).
pub fn shadow_skinned_wgsl() -> String {
    r#"struct ShadowPassUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> light_pass: ShadowPassUniform;

struct InstanceUniform {
    model: mat4x4<f32>,
    tint: vec4<f32>,
};
@group(1) @binding(0) var<uniform> inst: InstanceUniform;
@group(1) @binding(1) var<storage, read> skin: array<mat4x4<f32>>;

struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(3) bones: vec4<u32>,
    @location(4) weights: vec4<f32>,
};

@vertex
fn vs_main(in: VsIn) -> @builtin(position) vec4<f32> {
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
    let skinned_p = skin[b0] * p * w.x + skin[b1] * p * w.y + skin[b2] * p * w.z + skin[b3] * p * w.w;
    let world = inst.model * vec4<f32>(skinned_p.xyz, 1.0);
    return light_pass.view_proj * light_pass.model * world;
}
"#
    .to_string()
}

/// Depth-only shadow pass shader for the batched skinned pipeline:
/// group 0 = `{ light view_proj, bones vec4<u32> }` (80 bytes), group 1 = the
/// existing batch storage bind group (instances + palettes).
pub fn shadow_skinned_batch_wgsl() -> String {
    r#"struct ShadowBatchUniform {
    view_proj: mat4x4<f32>,
    bones: vec4<u32>,
};
@group(0) @binding(0) var<uniform> light_pass: ShadowBatchUniform;

struct BatchInstance {
    model: mat4x4<f32>,
    tint: vec4<f32>,
};
@group(1) @binding(0) var<storage, read> instances: array<BatchInstance>;
@group(1) @binding(1) var<storage, read> skin: array<mat4x4<f32>>;

struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(3) bones: vec4<u32>,
    @location(4) weights: vec4<f32>,
};

@vertex
fn vs_main(in: VsIn, @builtin(instance_index) instance_index: u32) -> @builtin(position) vec4<f32> {
    var w = in.weights;
    let wsum = w.x + w.y + w.z + w.w;
    if (wsum > 1e-6) {
        w = w / wsum;
    } else {
        w = vec4<f32>(1.0, 0.0, 0.0, 0.0);
    }
    let inst = instances[instance_index];
    let bones = light_pass.bones.x;
    let last = select(0u, bones - 1u, bones > 0u);
    let base = instance_index * max(bones, 1u);
    let b0 = min(in.bones.x, last);
    let b1 = min(in.bones.y, last);
    let b2 = min(in.bones.z, last);
    let b3 = min(in.bones.w, last);
    let p = vec4<f32>(in.pos, 1.0);
    let skinned_p = skin[base + b0] * p * w.x + skin[base + b1] * p * w.y + skin[base + b2] * p * w.z + skin[base + b3] * p * w.w;
    let world = inst.model * vec4<f32>(skinned_p.xyz, 1.0);
    return light_pass.view_proj * world;
}
"#
    .to_string()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_block_group_substitution() {
        let b1 = shadow_block(1);
        assert!(b1.contains("@group(1) @binding(0) var<uniform> shadow: ShadowUniform;"));
        assert!(b1.contains("@group(1) @binding(4) var shadow_map3: texture_depth_2d;"));
        let b2 = shadow_block(2);
        assert!(b2.contains("@group(2) @binding(1) var shadow_map0: texture_depth_2d;"));
        assert!(!b2.contains("__GROUP__"));
    }

    #[test]
    fn shaders_contain_shadow_and_tonemap_chunks() {
        for (name, src, group) in [
            ("scene", scene_wgsl(), "@group(1) @binding(0) var<uniform> shadow"),
            ("world", world_wgsl(), "@group(2) @binding(0) var<uniform> shadow"),
            ("skinned", skinned_wgsl(), "@group(2) @binding(0) var<uniform> shadow"),
            ("skinned_batch", skinned_batch_wgsl(), "@group(2) @binding(0) var<uniform> shadow"),
        ] {
            assert!(src.contains(group), "{name} shader missing shadow group binding");
            assert!(src.contains("shadow_visibility("), "{name} does not sample shadows");
            assert!(src.contains("tonemap_color("), "{name} missing tonemap");
            assert!(!src.contains("__SHADOW__") && !src.contains("__ENV__"), "{name} placeholder left");
        }
        assert!(scene_wgsl().contains("@location(3) world_pos"));
        assert!(skinned_batch_wgsl().contains("@location(4) world_pos"));
        assert!(SHADOW_WGSL.contains("light_pass.view_proj * light_pass.model"));
        assert!(shadow_skinned_wgsl().contains("@location(3) bones"));
        assert!(shadow_skinned_batch_wgsl().contains("@builtin(instance_index)"));
    }
}
