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
/// (`0` = none, `1` = Reinhard, `2` = ACES, `3` = X-Ray white-point 1.7).
pub(crate) const ENV_STRUCT: &str = r#"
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
    if (mode > 2.5) {
        // X-Ray `tonemap()` (`common_functions.h`): white intensity 1.7
        // (1.7 * 1.7 = 2.89), `rgb * (1 + rgb / 2.89) / (rgb + 1)`.
        return clamp(x * (vec3<f32>(1.0, 1.0, 1.0) + x / vec3<f32>(2.89, 2.89, 2.89)) / (x + vec3<f32>(1.0, 1.0, 1.0)), vec3<f32>(0.0, 0.0, 0.0), vec3<f32>(1.0, 1.0, 1.0));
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
    return finish_color(mix(lit, env.fog_color.rgb, fog), env);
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
    // Slope-scaled depth bias: surfaces facing away from the sun need more
    // depth slack (classic CSM slope bias), capped at 4x the constant bias.
    let ldir = safe_normalize(env.sun_dir.xyz);
    let ndl = clamp(dot(n, ldir), 0.0, 1.0);
    let slope = min(sqrt(max(1.0 - ndl * ndl, 0.0)) / max(ndl, 0.12), 2.0);
    let cmp_depth = ndc.z - depth_bias * (1.0 + 1.5 * slope);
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
    // The shared shadow block also exposes the cloud shadow (`clouds.rs`):
    // the `CloudUniform`, the cloud noise texture and its repeat sampler are
    // bindings 5/6/7 of the same per-view shadow group.
    let mut out = SHADOW_TEMPLATE.replace("__GROUP__", &group.to_string());
    out.push_str(&crate::clouds::cloud_shadow_wgsl(group, 5));
    out
}

/// Substitutes the shared WGSL chunks into a shader template.
///
/// `hdr == true` builds the HDR scene variant: surfaces output linear colour
/// (no exposure / tone mapping in the shader; the renderer tone maps the
/// whole view in the Composite pass). `hdr == false` keeps the legacy path
/// where every scene shader applies exposure + the tone map curve itself.
fn assemble(template: &str, shadow_group: u32, hdr: bool) -> String {
    let finish_body = if hdr {
        "return c;"
    } else {
        "return tonemap_color(c, env);"
    };
    let finish = format!(
        "fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {{\n    {finish_body}\n}}\n"
    );
    template
        .replace("__ENV__", ENV_STRUCT)
        .replace("__FINISH__", &finish)
        .replace("__SHADOW__", &shadow_block(shadow_group))
}

/// Textured scene test object shader: group 0 holds the per-object uniform
/// (view_proj + model), the albedo texture, its sampler and the environment;
/// group 1 holds the per-view shadow sampling resources.
pub fn scene_wgsl() -> String {
    scene_wgsl_for(false)
}

/// `hdr == true` builds the HDR variant (linear output, tone mapped in the
/// renderer Composite pass).
pub fn scene_wgsl_for(hdr: bool) -> String {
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
__FINISH__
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
        hdr,
    )
}

/// World geometry shader: per-view transform in group 0 (binding 0 uniform,
/// binding 1 environment) and the per-material textures in group 1, so one
/// shared vertex/index buffer is drawn as many material batches (one bind
/// group per material, no per-batch uniform copy). Group 2 = shadows.
///
/// Material bindings (group 1): 0 base texture, 1 repeat sampler, 2 static
/// lightmap (`lmap#<sector>_1`), 3 detail texture (THM `detail_name`),
/// 4 `MaterialUniform` (`params = { lmap_mode, detail_scale, blend_code,
/// specular }`: `lmap_mode` 0 = none / 1 = vertex `lm_uv` / 2 = base uv;
/// `blend_code` matches [`crate::WorldBlendMode::code`]; `params2 = {
/// bump_strength, bump_encoding, gloss, 0 }` with encoding `1` = x/y in
/// R/B (DXT1), `2` = A/B (DXT3/DXT5), `3` = R/G (BC5)), 5 clamp sampler for
/// the lightmap, 6 hemi / static-sun-mask page (`lmap#<sector>_2`) and
/// 7 the bump / normal map (THM `bump_name` / `ext_normal_map_name`).
///
/// PBR-lite: when `bump_strength > 0` the tangent-space normal is decoded
/// (X-Ray channel order `(x, y)`, z reconstructed) and rotated into world
/// space through a TBN frame built from screen-space derivatives of the
/// world position and the base UV (levels carry no vertex tangent); when
/// `specular > 0` a Blinn-Phong highlight from the sun is added on top of
/// the Lambert / lightmap term (shadowed and modulated by the static sun
/// mask of the lightmap page 2). Both are off by default (no THM / no bump
/// DDS / `material_weight == 0`), so scenes without them keep the exact
/// pre-PBR output.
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
/// PBR-lite (see the material bindings above): THM bump maps perturb the
/// shading normal and THM `material_weight` adds a sun specular highlight.
pub fn world_wgsl() -> String {
    world_wgsl_for(false)
}

/// `hdr == true` builds the HDR variant (linear output, tone mapped in the
/// renderer Composite pass).
pub fn world_wgsl_for(hdr: bool) -> String {
    assemble(
        r#"struct WorldUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    cam_pos: vec4<f32>,
};
struct MaterialUniform {
    params: vec4<f32>,
    params2: vec4<f32>,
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
@group(1) @binding(7) var bump_tex: texture_2d<f32>;
__ENV__
__FINISH__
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
    let spec_weight = material.params.w;
    let bump_strength = material.params2.x;
    let bump_encoding = material.params2.y;
    let gloss = material.params2.z;
    var n = safe_normalize(in.normal);
    if (bump_strength > 0.0 && blend_code < 2.5) {
        // Tangent-space normal of the X-Ray bump map: (x, y) from the
        // encoding channels, z reconstructed (stored z is unused).
        let bt = textureSample(bump_tex, tex_sampler, in.uv);
        var nxy: vec2<f32>;
        if (bump_encoding < 1.5) {
            nxy = vec2<f32>(bt.r, bt.b) * 2.0 - vec2<f32>(1.0, 1.0);
        } else if (bump_encoding < 2.5) {
            nxy = vec2<f32>(bt.a, bt.b) * 2.0 - vec2<f32>(1.0, 1.0);
        } else {
            nxy = vec2<f32>(bt.r, bt.g) * 2.0 - vec2<f32>(1.0, 1.0);
        }
        nxy = nxy * bump_strength;
        let lxy = length(nxy);
        nxy = nxy * select(1.0, 0.98 / max(lxy, 1e-6), lxy > 0.98);
        // World-space TBN from the screen-space derivatives of the world
        // position and the base UV (no vertex tangent in the level format).
        let dpw_x = dpdx(in.world_pos);
        let dpw_y = dpdy(in.world_pos);
        let duv_x = dpdx(in.uv);
        let duv_y = dpdy(in.uv);
        let det = duv_x.x * duv_y.y - duv_y.x * duv_x.y;
        if (abs(det) > 1e-10) {
            let inv = 1.0 / det;
            let t_raw = (dpw_x * duv_y.y - dpw_y * duv_x.y) * inv;
            let b_raw = (dpw_y * duv_x.x - dpw_x * duv_y.x) * inv;
            let t_orth = t_raw - n * dot(n, t_raw);
            let b_orth = b_raw - n * dot(n, b_raw);
            let tl = length(t_orth);
            let bl = length(b_orth);
            if (tl > 1e-6 && bl > 1e-6) {
                let tn = t_orth / tl;
                let bn = b_orth / bl;
                let nz = sqrt(max(1.0 - dot(nxy, nxy), 0.0));
                n = safe_normalize(tn * nxy.x + bn * nxy.y + n * nz);
            }
        }
    }
    let l = safe_normalize(env.sun_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    let vis = shadow_visibility(in.world_pos, in.normal, in.depth);
    // Cloud shadow: attenuates only the sun term (`world_pos` projected along
    // the sun ray onto the cloud deck, `clouds.rs`).
    let sun = env.sun_color.rgb * (env.sun_dir.w * ndl * vis * cloud_shadow_factor(in.world_pos, l));
    var color: vec3<f32>;
    var alpha = 1.0;
    var sun_mask = 1.0;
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
        sun_mask = hm.g;
        // X-Ray bakes the static light and scales the final light by 2
        // (`lmape.ps`: `final = light * base * 2`).
        // Occluded spots keep a floor of the ambient term (X-Ray adds its
        // own `L_ambient`/hemi term on top of the baked light).
        let light = 2.0 * (lm.rgb + env.ambient.rgb * (0.6 + 0.4 * hm.a) + sun * hm.g);
        color = albedo * light;
    } else {
        color = albedo * (env.ambient.rgb + sun);
    }
    if (spec_weight > 0.0 && blend_code < 2.5) {
        // Blinn-Phong sun highlight (`material_weight` = strength, material
        // class = exponent): only where the static sun mask allows sun.
        let view_dir = safe_normalize(obj.cam_pos.xyz - in.world_pos);
        let hv = safe_normalize(l + view_dir);
        let ndh = max(dot(n, hv), 0.0);
        let spec = pow(ndh, max(gloss, 1.0)) * spec_weight * vis * sun_mask;
        color = color + env.sun_color.rgb * (env.sun_dir.w * spec * 0.85);
    }
    if (blend_code > 1.5 && blend_code < 2.5) {
        alpha = base.a;
    }
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(in.depth, 0.0)), 0.0, 1.0);
    let fogged = mix(color, env.fog_color.rgb, fog);
    return vec4<f32>(finish_color(fogged, env), alpha);
}"#,
        2,
        hdr,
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
    skinned_wgsl_for(false)
}

/// `hdr == true` builds the HDR variant (linear output, tone mapped in the
/// renderer Composite pass).
pub fn skinned_wgsl_for(hdr: bool) -> String {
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
__FINISH__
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
        hdr,
    )
}

/// Batched skinned pipeline: every instance of the mesh is drawn with ONE
/// draw call. Group 0 is the per-view scene binding (`view_proj` + palette
/// stride in `bones.x`, albedo texture, sampler, environment); group 1 holds
/// two read-only storage buffers: `instances` (per-instance `model` + `tint`,
/// addressed by builtin `instance_index`) and `skin` (all palettes laid out
/// contiguously, `bones` matrices per instance). Group 2 = shadows.
pub fn skinned_batch_wgsl() -> String {
    skinned_batch_wgsl_for(false)
}

/// `hdr == true` builds the HDR variant (linear output, tone mapped in the
/// renderer Composite pass).
pub fn skinned_batch_wgsl_for(hdr: bool) -> String {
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
__FINISH__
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
        hdr,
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
///
/// Vertex layout (`UI_VERTEX_STRIDE` = 40 bytes): `pos(2f) uv(2f) color(4f)
/// radius(1f) mode(u32)`. `mode == 3` (`MODE_SDF` in `gwe-ui`) draws an
/// analytic signed-distance rounded box instead of the plain textured quad:
/// the quad's `uv` spans `0..1`, the pixel size is recovered from the screen
/// derivatives of `uv`, `radius` is the corner radius in pixels and the box
/// coverage is antialiased over one pixel (`clamp(0.5 - d, 0, 1)`). All other
/// modes keep the plain `texture * color` path.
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
    @location(3) radius: f32,
    @location(4) mode: u32,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) radius: f32,
    @location(3) @interpolate(flat) mode: u32,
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
    out.radius = in.radius;
    out.mode = in.mode;
    return out;
}

// Signed distance (pixels) to a rounded box of half extents `half` and corner
// radius `r`, evaluated at pixel offset `p` from the box centre.
fn rounded_box_sdf(p: vec2<f32>, half: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - (half - vec2<f32>(r, r));
    return length(max(q, vec2<f32>(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let texel = textureSample(tex, tex_sampler, in.uv);
    var out = texel * in.color;
    if (in.mode >= 3u) {
        // Quad size in pixels from the uv screen derivatives (uv spans 0..1).
        let dx = abs(dpdx(in.uv.x));
        let dy = abs(dpdy(in.uv.y));
        let size = vec2<f32>(1.0 / max(dx, 1e-6), 1.0 / max(dy, 1e-6));
        let half = size * 0.5;
        let p = in.uv * size - half;
        let r = clamp(in.radius, 0.0, min(half.x, half.y));
        let d = rounded_box_sdf(p, half, r);
        // One pixel of analytic antialiasing at the shape edge.
        let coverage = clamp(0.5 - d, 0.0, 1.0);
        out = vec4<f32>(out.rgb, out.a * coverage);
    }
    return out;
}
"#;

/// Tone mapping quad: one textured quad (`rect` in clip space) whose sampled
/// colour is exposure-scaled and tone mapped before being written to the LDR
/// target. Used by the HDR Composite pass: once for the full-screen Primary
/// scene target and once per secondary view inset, so every view goes through
/// the same curve (and the UI pass stays untouched LDR on top).
pub const TONEMAP_QUAD_WGSL: &str = r#"
struct TonemapQuadUniform {
    rect: vec4<f32>,
    tonemap: vec4<f32>,
};
@group(0) @binding(0) var<uniform> quad: TonemapQuadUniform;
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

// Same curves as `tonemap_color` in `ENV_STRUCT`: `mode` = 0 none, 1 Reinhard,
// 2 ACES, 3 X-Ray white-point 1.7. `none` keeps `c * exposure` (clamped by the LDR target).
fn tonemap_hdr(c: vec3<f32>, exposure: f32, mode: f32) -> vec3<f32> {
    // Same rule as the legacy in-shader tonemap: a non-positive exposure
    // falls back to 1.0 (the `--exposure 0` case).
    let exp = select(1.0, exposure, exposure > 0.0);
    if (mode < 0.5) {
        return c * exp;
    }
    let x = max(c, vec3<f32>(0.0, 0.0, 0.0)) * exp;
    if (mode < 1.5) {
        return clamp(x / (vec3<f32>(1.0, 1.0, 1.0) + x), vec3<f32>(0.0, 0.0, 0.0), vec3<f32>(1.0, 1.0, 1.0));
    }
    if (mode > 2.5) {
        // X-Ray `tonemap()` (`common_functions.h`): white intensity 1.7.
        return clamp(x * (vec3<f32>(1.0, 1.0, 1.0) + x / vec3<f32>(2.89, 2.89, 2.89)) / (x + vec3<f32>(1.0, 1.0, 1.0)), vec3<f32>(0.0, 0.0, 0.0), vec3<f32>(1.0, 1.0, 1.0));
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

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let c = textureSample(tex, tex_sampler, in.uv);
    return vec4<f32>(tonemap_hdr(c.rgb, quad.tonemap.x, quad.tonemap.y), c.a);
}
"#;

/// Shared sky / cube-atlas / cloud-layer WGSL block used by the sky and the
/// water shader (sample of the 3x2 cube atlas by direction, cloud dome
/// projection, Y rotation).
pub(crate) const SKY_SAMPLING: &str = r#"
fn sky_rot_y(v: vec3<f32>, ang: f32) -> vec3<f32> {
    let c = cos(ang);
    let s = sin(ang);
    return vec3<f32>(v.x * c + v.z * s, v.y, -v.x * s + v.z * c);
}

// Cube map face selection for the 3x2 atlas (`+X -X +Y -Y +Z -Z` in DDS face
// order, face f at cell (f % 3, f / 3)) with the D3D cube map texel mapping.
fn sky_cube_uv(dir: vec3<f32>) -> vec2<f32> {
    let a = abs(dir);
    var face = 0;
    var uv = vec2<f32>(0.0, 0.0);
    if (a.x >= a.y && a.x >= a.z) {
        if (dir.x >= 0.0) {
            face = 0;
            uv = vec2<f32>(-dir.z, -dir.y) / a.x;
        } else {
            face = 1;
            uv = vec2<f32>(dir.z, -dir.y) / a.x;
        }
    } else if (a.y >= a.z) {
        if (dir.y >= 0.0) {
            face = 2;
            uv = vec2<f32>(dir.x, dir.z) / a.y;
        } else {
            face = 3;
            uv = vec2<f32>(dir.x, -dir.z) / a.y;
        }
    } else {
        if (dir.z >= 0.0) {
            face = 4;
            uv = vec2<f32>(dir.x, -dir.y) / a.z;
        } else {
            face = 5;
            uv = vec2<f32>(-dir.x, -dir.y) / a.z;
        }
    }
    let fuv_raw = uv * 0.5 + vec2<f32>(0.5, 0.5);
    // The faces are packed back to back in a 3x2 atlas without a gutter, so
    // the UV is inset by half a texel of the face cell: bilinear taps at the
    // face border then stay inside the face instead of bleeding the
    // neighbouring face (shimmering seams in the sky and in the water
    // reflections). `sky_tex` is the 3x2 atlas: width / 3 = face texels.
    let face_px = max(f32(textureDimensions(sky_tex).x) / 3.0, 1.0);
    let half_texel = 0.5 / face_px;
    let fuv = clamp(
        fuv_raw,
        vec2<f32>(half_texel, half_texel),
        vec2<f32>(1.0 - half_texel, 1.0 - half_texel),
    );
    let col = f32(face % 3);
    let row = f32(face / 3);
    return vec2<f32>((col + fuv.x) / 3.0, (row + fuv.y) / 2.0);
}

// Cloud layer texel pair: the clouds dome is a unit hemisphere scaled by
// (10, 0.4, 10) around the camera (`xrHemisphereVertices(2)` in X-Ray), so a
// view direction `dir` hits it at `q`; the dome-space horizontal position
// `p = q.xz / 10` drives the two X-Ray scroll layers (`cloudconfig.h`:
// CLOUD_TILE0 0.7 / SPEED0 0.1, CLOUD_TILE1 2.8 / SPEED1 0.05, fixed wind
// directions 45 deg and 67.5 deg).
fn cloud_uv(dir: vec3<f32>, rot: f32, time: f32) -> array<vec2<f32>, 2> {
    let dr = sky_rot_y(dir, -rot);
    let denom = (dr.x * dr.x + dr.z * dr.z) / 100.0 + (dr.y * dr.y) / 0.16;
    let d = dr / sqrt(max(denom, 1e-6));
    let p = vec2<f32>(d.x, d.z) * 0.1;
    let d0 = vec2<f32>(0.70710678, 0.70710678);
    let d1 = vec2<f32>(0.38268343, 0.92387953);
    var out: array<vec2<f32>, 2>;
    out[0] = p * 0.7 + d0 * time * 0.1;
    out[1] = p * 2.8 + d1 * time * 0.05;
    return out;
}

// Dome height of the cloud shell at view direction `dir` (`p.y` of the X-Ray
// hemisphere vertex, `0` at the horizon and `1` at the zenith).
fn cloud_height(dir: vec3<f32>, rot: f32) -> f32 {
    let dr = sky_rot_y(dir, -rot);
    let denom = (dr.x * dr.x + dr.z * dr.z) / 100.0 + (dr.y * dr.y) / 0.16;
    let d = dr / sqrt(max(denom, 1e-6));
    return clamp(d.y / 0.4, 0.0, 1.0);
}
"#;

/// Sky template (see `sky_wgsl`): full-screen triangle at the far plane
/// (`z = 1.0`). The analytic gradient + horizon haze + sun disc / glow is
/// used when no weather cube map is bound; with a bound `sky_texture` the
/// cube atlas is sampled along the view ray (`sky_rotation`, `sky_color`) and
/// blended into the horizon haze / ground, and the optional cloud layer
/// (`clouds_texture`, `clouds_color`, `clouds_rotation`) is composited on top.
const SKY_TEMPLATE: &str = r#"
struct SkyUniform {
    inv_view_proj: mat4x4<f32>,
    cam_pos: vec4<f32>,
    sun_dir: vec4<f32>,
    sun_color: vec4<f32>,
    zenith_color: vec4<f32>,
    horizon_color: vec4<f32>,
    ground_color: vec4<f32>,
    sky_params: vec4<f32>,
    clouds_color: vec4<f32>,
    sky_color: vec4<f32>,
};
@group(0) @binding(0) var<uniform> sky: SkyUniform;
@group(0) @binding(1) var<uniform> env: EnvironmentUniform;
@group(0) @binding(2) var sky_tex: texture_2d<f32>;
@group(0) @binding(3) var sky_sampler: sampler;
@group(0) @binding(4) var clouds_tex: texture_2d<f32>;
@group(0) @binding(5) var clouds_sampler: sampler;
__ENV__
__FINISH__
__SKY_SAMPLING__
__CLOUDS__
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) ndc: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    var pts = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let p = pts[vi];
    var out: VsOut;
    // z = 1.0 with a LessEqual depth test: the sky only reaches pixels that
    // no geometry has written depth to (drawn last in the scene pass).
    out.clip = vec4<f32>(p, 1.0, 1.0);
    out.ndc = p;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let far = sky.inv_view_proj * vec4<f32>(in.ndc, 1.0, 1.0);
    let denom = select(1.0, far.w, abs(far.w) > 1e-6);
    let point = far.xyz / denom;
    let dir = safe_normalize(point - sky.cam_pos.xyz);
    let y = dir.y;
    let zenith = sky.zenith_color.rgb;
    let horizon = sky.horizon_color.rgb;
    let ground = sky.ground_color.rgb;
    let haze = clamp(exp(-max(y, 0.0) * 8.0) * sky.horizon_color.w, 0.0, 1.0) * 0.35;
    var color: vec3<f32>;
    if (sky.sky_params.y > 0.5) {
        // Weather cube map (`sky_texture`): sample the 3x2 face atlas along
        // the view ray rotated by `-sky_rotation`, tint by `sky_color` and
        // merge into the horizon haze / ground like the procedural sky.
        let d = sky_rot_y(dir, -sky.sky_params.x);
        let raw = textureSample(sky_tex, sky_sampler, sky_cube_uv(d)).rgb;
        let cube = pow(max(raw, vec3<f32>(0.0, 0.0, 0.0)), vec3<f32>(2.2, 2.2, 2.2));
        color = cube * sky.sky_color.rgb;
        // The cube sky mixes into the horizon fog band (stronger near y = 0)
        // and below the horizon fades into the ground tint.
        color = mix(color, horizon, clamp(haze * 1.6, 0.0, 1.0));
        if (y < 0.0) {
            let below = clamp(-y * 6.0, 0.0, 1.0);
            color = mix(horizon, ground, below);
        }
    } else {
        let exponent = max(sky.zenith_color.w, 0.05);
        let t = pow(clamp(y, 0.0, 1.0), exponent);
        color = mix(horizon, zenith, t);
        color = mix(color, horizon, haze);
        if (y < 0.0) {
            let below = clamp(-y * 6.0, 0.0, 1.0);
            color = mix(horizon, ground, below);
        }
    }
    let sun = safe_normalize(sky.sun_dir.xyz);
    let s = max(dot(dir, sun), 0.0);
    let disc = smoothstep(0.99953, 0.99983, s);
    let glow = pow(s, 24.0) * 0.22 + pow(s, 3.0) * 0.06;
    let visible = smoothstep(-0.10, 0.02, y);
    color = color + sky.sun_color.rgb * (sky.sun_dir.w * (disc * 2.5 + glow) * visible);
    // Cloud layer (`sky_oblaka`): two scrolling samples of the clouds texture
    // on the scaled dome, alpha = clouds_color.w * pow(dome.y, 25) * mask.
    if (sky.sky_params.z > 0.0 && y > 0.0) {
        let rot = sky.clouds_color.w;
        let tc = cloud_uv(dir, rot, sky.sky_params.w);
        let s0 = textureSample(clouds_tex, clouds_sampler, tc[0]);
        let s1 = textureSample(clouds_tex, clouds_sampler, tc[1]);
        let sum = s0 + s1;
        let fade = pow(cloud_height(dir, rot), 25.0);
        let a = clamp(sky.sky_params.z * fade * sum.a, 0.0, 1.0);
        color = mix(color, sky.clouds_color.rgb * sum.rgb, a);
    }
    // GWE cloud layer decks (`clouds.rs`): `clouds.params.x` 1 = the
    // procedural stack, 0 = off (skipped, zero cost), 2 = legacy above.
    if (clouds.params.x > 0.5 && clouds.params.x < 1.5 && dir.y > 0.0) {
        let ccloud = cloud_sky(
            dir,
            sun,
            clouds,
            clouds_tex,
            clouds_sampler,
            sky.sun_color.rgb,
            sky.sun_dir.w,
            env.ambient.rgb,
            sky.cam_pos.xyz,
        );
        color = mix(color, ccloud.rgb, ccloud.a);
    }
    return vec4<f32>(finish_color(color, env), 1.0);
}
"#;

/// Sky shader: `hdr == true` outputs linear HDR colour for the renderer tone
/// mapping pass, `false` tone maps inside the shader (legacy LDR path).
pub fn sky_wgsl(hdr: bool) -> String {
    let finish_body = if hdr {
        "return c;"
    } else {
        "return tonemap_color(c, env);"
    };
    let finish = format!(
        "fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {{\n    {finish_body}\n}}\n"
    );
    SKY_TEMPLATE
        .replace("__ENV__", ENV_STRUCT)
        .replace("__FINISH__", &finish)
        .replace("__SKY_SAMPLING__", SKY_SAMPLING)
        .replace("__CLOUDS__", &crate::clouds::cloud_sky_wgsl(6))
}


// ---------------------------------------------------------------------------
// Water (wave 20B): X-Ray `water_soft` surface (`effects\water` materials)
// ---------------------------------------------------------------------------

/// Size of the per-frame water uniform (`WaterUniform`): shared by the
/// `xray` template (6 `vec4` used: `params`, `misc`, `zenith`, `horizon`,
/// `ground`, `sky_color`) and the `high` template (8 `vec4`: `wave` +
/// `extra` appended), 128 bytes ≤ 256 budget (defined in `crate::water`).
pub use crate::water::WATER_UNIFORM_BYTES;

/// Water template (see [`water_wgsl`]): follows the X-Ray `water_soft`
/// fragment shader (`r3/water.ps`): base texture (alpha = body opacity),
/// two scrolling taps of the `water_normal` normal map (`watermove.h` /
/// `waterconfig.h`), sky reflection out of the cube map atlas (or the
/// analytic gradient when no sky texture is bound) with the X-Ray reflection
/// remap, `fresnel = pow(dot(vreflect, v2point), 9)`,
/// `amount = 0.15 + 0.25 * power`, rain ripples scaled by `rain_density`, fog
/// and output alpha `(1 - fog)^2`.
///
/// Bind groups: 0 = view (`view_proj`/`model`/`cam_pos` + environment),
/// 1 = material (base texture + sampler; the level material bind group is
/// reused), 2 = per-view shadow group (unused by this shader, bound by the
/// pass), 3 = water group (`WaterUniform`, sky atlas + sampler, normal map +
/// sampler).
pub fn water_wgsl(hdr: bool) -> String {
    let finish_body = if hdr {
        "return c;"
    } else {
        "return tonemap_color(c, env);"
    };
    let finish = format!(
        "fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {{\n    {finish_body}\n}}\n"
    );
    WATER_TEMPLATE
        .replace("__ENV__", ENV_STRUCT)
        .replace("__FINISH__", &finish)
        .replace("__SKY_SAMPLING__", SKY_SAMPLING)
}

const WATER_TEMPLATE: &str = r#"
struct WorldUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    cam_pos: vec4<f32>,
};
struct WaterUniform {
    params: vec4<f32>,
    misc: vec4<f32>,
    zenith: vec4<f32>,
    horizon: vec4<f32>,
    ground: vec4<f32>,
    sky_color: vec4<f32>,
};
@group(0) @binding(0) var<uniform> obj: WorldUniform;
@group(0) @binding(1) var<uniform> env: EnvironmentUniform;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var tex_sampler: sampler;
@group(3) @binding(0) var<uniform> water: WaterUniform;
@group(3) @binding(1) var sky_tex: texture_2d<f32>;
@group(3) @binding(2) var sky_sampler: sampler;
@group(3) @binding(3) var nmap_tex: texture_2d<f32>;
@group(3) @binding(4) var nmap_sampler: sampler;
__ENV__
__FINISH__
__SKY_SAMPLING__
struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) lm_uv: vec2<f32>,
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

// `watermove.h` `watermove_tc`: scrolling offset of one normal-map tap.
fn water_uv(base: vec2<f32>, p: vec2<f32>, amp: f32, time: f32) -> vec2<f32> {
    let wave = vec2<f32>(0.2111, 0.2333) * amp;
    let angle = time * 0.1 + dot(p, wave);
    return base + amp * vec2<f32>(sin(angle), cos(angle));
}

// Reflected sky: the weather cube map atlas when bound, else the analytic
// gradient of the current sky settings.
fn water_sky(dir: vec3<f32>) -> vec3<f32> {
    let y = dir.y;
    let zenith = water.zenith.rgb;
    let horizon = water.horizon.rgb;
    let ground = water.ground.rgb;
    let haze = clamp(exp(-max(y, 0.0) * 8.0) * water.horizon.w, 0.0, 1.0) * 0.35;
    var c: vec3<f32>;
    if (water.params.z > 0.5) {
        let d = sky_rot_y(dir, -water.misc.x);
        let raw = textureSample(sky_tex, sky_sampler, sky_cube_uv(d)).rgb;
        let cube = pow(max(raw, vec3<f32>(0.0, 0.0, 0.0)), vec3<f32>(2.2, 2.2, 2.2));
        c = cube * water.sky_color.rgb;
    } else {
        let t = pow(clamp(y, 0.0, 1.0), max(water.zenith.w, 0.05));
        c = mix(horizon, zenith, t);
    }
    c = mix(c, horizon, haze);
    if (y < 0.0) {
        let below = clamp(-y * 6.0, 0.0, 1.0);
        c = mix(horizon, ground, below);
    }
    return c;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let time = water.params.x;
    let base = textureSample(tex, tex_sampler, in.uv);
    // `s_nmap` = water\water_normal: two scrolling taps (`waterconfig.h`:
    // tile 1.0 / 1.1, amplitude 0.15 / 0.55).
    let p = in.world_pos.xz;
    let tn0 = water_uv(in.uv * 1.0, p, 0.15, time);
    let tn1 = water_uv(in.uv * 1.1, p, 0.55, time);
    let n0 = textureSample(nmap_tex, nmap_sampler, tn0).xyz;
    let n1 = textureSample(nmap_tex, nmap_sampler, tn1).xyz;
    let navg = n0 + n1 - vec3<f32>(1.0, 1.0, 1.0);
    var xy = navg.xy;
    // Rain ripples: `rain_density` scales a cheap animated perturbation.
    let rain = water.params.y;
    if (rain > 0.0) {
        let ripple = vec2<f32>(
            sin(p.x * 3.1 + time * 9.0 + p.y * 1.7),
            cos(p.y * 3.3 - time * 8.0 + p.x * 1.3),
        );
        xy = xy + ripple * (0.25 * rain);
    }
    var n = safe_normalize(in.normal);
    // Tangent basis from the screen-space derivatives (the level format has
    // no vertex tangents): same construction as the world bump shader.
    let dpw_x = dpdx(in.world_pos);
    let dpw_y = dpdy(in.world_pos);
    let duv_x = dpdx(in.uv);
    let duv_y = dpdy(in.uv);
    let det = duv_x.x * duv_y.y - duv_y.x * duv_x.y;
    if (abs(det) > 1e-10) {
        let inv = 1.0 / det;
        let t_raw = (dpw_x * duv_y.y - dpw_y * duv_x.y) * inv;
        let b_raw = (dpw_y * duv_x.x - dpw_x * duv_y.x) * inv;
        let t_orth = t_raw - n * dot(n, t_raw);
        let b_orth = b_raw - n * dot(n, b_raw);
        let tl = length(t_orth);
        let bl = length(b_orth);
        if (tl > 1e-6 && bl > 1e-6) {
            let tn = t_orth / tl;
            let bn = b_orth / bl;
            n = safe_normalize(tn * xy.x + bn * xy.y + n * max(navg.z, 1e-3));
        }
    }
    let v2point = safe_normalize(in.world_pos - obj.cam_pos.xyz);
    var vreflect = reflect(v2point, n);
    let vmax = max(max(abs(vreflect.x), abs(vreflect.y)), abs(vreflect.z));
    if (vmax > 1e-6) {
        vreflect = vreflect / vmax;
    }
    if (vreflect.y < 0.999) {
        vreflect.y = vreflect.y * 2.0 - 1.0;
    }
    let refl_env = water_sky(safe_normalize(vreflect)) * 2.0;
    let fresnel = clamp(dot(vreflect, v2point), 0.0, 1.0);
    let power = pow(fresnel, 9.0);
    let amount = 0.15 + 0.25 * power;
    let c_reflection = refl_env * amount;
    let l = safe_normalize(env.sun_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    let surf_light = env.ambient.rgb + env.sun_color.rgb * (env.sun_dir.w * ndl);
    let body = base.rgb * surf_light;
    var color = mix(c_reflection, body, base.a);
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(in.depth, 0.0)), 0.0, 1.0);
    color = mix(color, env.fog_color.rgb, fog);
    let clear = clamp(1.0 - fog, 0.0, 1.0);
    return vec4<f32>(finish_color(color, env), clear * clear);
}
"#;

// ---------------------------------------------------------------------------
// Rain (wave 20B): CPU-built city-space streak quads (`effects\rain`)
// ---------------------------------------------------------------------------

/// Rain streak template (see [`rain_wgsl`]): world-space quads built on the
/// CPU every frame (`dxRainRender.cpp`: `max_desired_items` 2500, radius
/// 12.5 m, source offset 40 m, drop length 5 m, drop width 0.30 m), textured
/// with `fx\fx_rain` and tinted by the weather `rain_color`.
///
/// Group 0: `RainUniform` (view_proj), streak texture + sampler, environment.
pub const RAIN_TEMPLATE: &str = r#"
struct RainUniform {
    view_proj: mat4x4<f32>,
    params: vec4<f32>,
};
@group(0) @binding(0) var<uniform> rain: RainUniform;
@group(0) @binding(1) var rain_tex: texture_2d<f32>;
@group(0) @binding(2) var rain_sampler: sampler;
@group(0) @binding(3) var<uniform> env: EnvironmentUniform;
__ENV__
// The shared environment chunk declares `shade_surface`, which calls
// `finish_color`; the rain streaks are already in display space and blend
// over the composited scene, so the streak shader leaves colours untouched.
fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {
    return c;
}
struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) depth: f32,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    out.clip = rain.view_proj * vec4<f32>(in.pos, 1.0);
    out.uv = in.uv;
    out.color = in.color;
    out.depth = max(out.clip.w, 0.0);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let t = textureSample(rain_tex, rain_sampler, in.uv);
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(in.depth, 0.0)), 0.0, 1.0);
    let rgb = mix(t.rgb * in.color.rgb, env.fog_color.rgb, fog);
    return vec4<f32>(rgb, clamp(t.a * in.color.a, 0.0, 1.0));
}
"#;

/// Rain streak shader source (`RAIN_TEMPLATE` with the shared environment
/// uniform block).
pub fn rain_wgsl() -> String {
    RAIN_TEMPLATE.replace("__ENV__", ENV_STRUCT)
}
// ---------------------------------------------------------------------------
// Deferred-lite (wave 20A2): GBuffer write shaders + full-screen lighting
// ---------------------------------------------------------------------------

/// Size in bytes of the per-view lighting uniform (`LightUniform`: two
/// `mat4x4<f32>` + three `vec4<f32>`).
pub const LIGHT_UNIFORM_BYTES: u64 = 176;

/// Assembles a GBuffer template: shared environment chunk + an identity
/// `finish_color` (GBuffer shaders never tone map — the lighting pass does).
fn assemble_gbuffer(template: &str) -> String {
    let finish =
        "fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {\n    return c;\n}\n";
    template
        .replace("__ENV__", ENV_STRUCT)
        .replace("__FINISH__", finish)
}

/// World geometry GBuffer shader (`deffer`): evaluates base texture, alpha
/// test, detail and bump / normal map exactly like `world_wgsl_for` and
/// writes the G-buffer instead of a lit colour:
///
/// * `G0` (`@location(0)`, `Rgba8UnormSrgb`): `albedo.rgb` + alpha = gloss /
///   256 (linear 8-bit alpha, gloss in 1..=256);
/// * `G1` (`@location(1)`, `Rgba16Float`): world-space shading normal
///   (after bump) + `.w` = sun factor (`1` without a lightmap, `2*hm.g` with
///   the static lightmap page 2);
/// * `G2` (`@location(2)`, `Rgba16Float`): static light term
///   (`env.ambient` without a lightmap, `2*(lm.rgb + amb*(0.6+0.4*hm.a))`
///   with one) + `.a` = specular factor (`spec_weight*sun_mask`, `0` = no
///   highlight).
///
/// No shadow PCF, no specular, no fog: those run once per pixel in the
/// full-screen lighting pass.
pub fn world_gbuffer_wgsl() -> String {
    assemble_gbuffer(
        r#"struct WorldUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    cam_pos: vec4<f32>,
};
struct MaterialUniform {
    params: vec4<f32>,
    params2: vec4<f32>,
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
@group(1) @binding(7) var bump_tex: texture_2d<f32>;
__ENV__
__FINISH__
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
struct GbOut {
    @location(0) g0: vec4<f32>,
    @location(1) g1: vec4<f32>,
    @location(2) g2: vec4<f32>,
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
fn fs_main(in: VsOut) -> GbOut {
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
        let d = textureSample(detail_tex, tex_sampler, in.uv * detail_scale).rgb;
        let dtl = min(pow(in.depth * 0.02, 2.0), 1.0);
        let dt_mul = 1.0 - dtl;
        let dt_add = 0.5 * dtl;
        albedo = albedo * (2.0 * (d * dt_mul + vec3<f32>(dt_add, dt_add, dt_add)));
    }
    let spec_weight = material.params.w;
    let bump_strength = material.params2.x;
    let bump_encoding = material.params2.y;
    let gloss = clamp(material.params2.z, 1.0, 256.0);
    var n = safe_normalize(in.normal);
    if (bump_strength > 0.0 && blend_code < 2.5) {
        let bt = textureSample(bump_tex, tex_sampler, in.uv);
        var nxy: vec2<f32>;
        if (bump_encoding < 1.5) {
            nxy = vec2<f32>(bt.r, bt.b) * 2.0 - vec2<f32>(1.0, 1.0);
        } else if (bump_encoding < 2.5) {
            nxy = vec2<f32>(bt.a, bt.b) * 2.0 - vec2<f32>(1.0, 1.0);
        } else {
            nxy = vec2<f32>(bt.r, bt.g) * 2.0 - vec2<f32>(1.0, 1.0);
        }
        nxy = nxy * bump_strength;
        let lxy = length(nxy);
        nxy = nxy * select(1.0, 0.98 / max(lxy, 1e-6), lxy > 0.98);
        let dpw_x = dpdx(in.world_pos);
        let dpw_y = dpdy(in.world_pos);
        let duv_x = dpdx(in.uv);
        let duv_y = dpdy(in.uv);
        let det = duv_x.x * duv_y.y - duv_y.x * duv_x.y;
        if (abs(det) > 1e-10) {
            let inv = 1.0 / det;
            let t_raw = (dpw_x * duv_y.y - dpw_y * duv_x.y) * inv;
            let b_raw = (dpw_y * duv_x.x - dpw_x * duv_y.x) * inv;
            let t_orth = t_raw - n * dot(n, t_raw);
            let b_orth = b_raw - n * dot(n, b_raw);
            let tl = length(t_orth);
            let bl = length(b_orth);
            if (tl > 1e-6 && bl > 1e-6) {
                let tn = t_orth / tl;
                let bn = b_orth / bl;
                let nz = sqrt(max(1.0 - dot(nxy, nxy), 0.0));
                n = safe_normalize(tn * nxy.x + bn * nxy.y + n * nz);
            }
        }
    }
    var static_light = env.ambient.rgb;
    var sun_factor = 1.0;
    var spec_factor = spec_weight;
    if (lmap_mode > 0.5) {
        let luv = select(in.lm_uv, in.uv, lmap_mode > 1.5);
        let lm = textureSample(lmap_tex, lmap_sampler, luv);
        let hm = textureSample(hemi_tex, lmap_sampler, luv);
        static_light = 2.0 * (lm.rgb + env.ambient.rgb * (0.6 + 0.4 * hm.a));
        sun_factor = 2.0 * hm.g;
        spec_factor = spec_weight * hm.g;
    }
    var o: GbOut;
    o.g0 = vec4<f32>(albedo, gloss / 256.0);
    o.g1 = vec4<f32>(safe_normalize(n), sun_factor);
    o.g2 = vec4<f32>(static_light, spec_factor);
    return o;
}"#,
    )
}

/// Test-scene object GBuffer shader: plain textured Lambert geometry, writes
/// `albedo` (no gloss), the vertex normal, `env.ambient` as the static light
/// term and no specular (`spec factor = 0`).
pub fn scene_gbuffer_wgsl() -> String {
    assemble_gbuffer(
        r#"struct ObjectUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> obj: ObjectUniform;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var tex_sampler: sampler;
@group(0) @binding(3) var<uniform> env: EnvironmentUniform;
__ENV__
__FINISH__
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
struct GbOut {
    @location(0) g0: vec4<f32>,
    @location(1) g1: vec4<f32>,
    @location(2) g2: vec4<f32>,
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
fn fs_main(in: VsOut) -> GbOut {
    let albedo = textureSample(tex, tex_sampler, in.uv);
    var o: GbOut;
    o.g0 = vec4<f32>(albedo.rgb, 0.0);
    o.g1 = vec4<f32>(safe_normalize(in.normal), 1.0);
    o.g2 = vec4<f32>(env.ambient.rgb, 0.0);
    return o;
}"#,
    )
}

/// Per-instance skinned GBuffer shader: `albedo * tint` (as
/// `skinned_wgsl_for`), vertex normal, `env.ambient`, no specular.
pub fn skinned_gbuffer_wgsl() -> String {
    assemble_gbuffer(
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
__FINISH__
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
struct GbOut {
    @location(0) g0: vec4<f32>,
    @location(1) g1: vec4<f32>,
    @location(2) g2: vec4<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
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
fn fs_main(in: VsOut) -> GbOut {
    let albedo = textureSample(albedo_tex, albedo_sampler, in.uv);
    var o: GbOut;
    o.g0 = vec4<f32>(albedo.rgb * inst.tint.rgb, 0.0);
    o.g1 = vec4<f32>(safe_normalize(in.normal), 1.0);
    o.g2 = vec4<f32>(env.ambient.rgb, 0.0);
    return o;
}"#,
    )
}

/// Batched skinned GBuffer shader (one draw call for all instances of the
/// mesh): same G-buffer layout as [`skinned_gbuffer_wgsl`].
pub fn skinned_batch_gbuffer_wgsl() -> String {
    assemble_gbuffer(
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
__FINISH__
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
struct GbOut {
    @location(0) g0: vec4<f32>,
    @location(1) g1: vec4<f32>,
    @location(2) g2: vec4<f32>,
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
fn fs_main(in: VsOut) -> GbOut {
    let albedo = textureSample(albedo_tex, albedo_sampler, in.uv);
    var o: GbOut;
    o.g0 = vec4<f32>(albedo.rgb * in.tint.rgb, 0.0);
    o.g1 = vec4<f32>(safe_normalize(in.normal), 1.0);
    o.g2 = vec4<f32>(env.ambient.rgb, 0.0);
    return o;
}"#,
    )
}

/// Deferred lighting pass (`accum`): one full-screen triangle that reads the
/// G-buffer + depth, reconstructs the world position from the inverse
/// view-projection, applies CSM sun + PCF, the static lightmap/ambient term,
/// the PBR-lite Blinn-Phong highlight and the exponential depth fog, and
/// writes the HDR colour (or the tone mapped legacy colour when
/// `hdr == false`). Pixels without geometry (`depth >= 1`) receive the clear
/// colour so a disabled sky leaves the background identical to the forward
/// renderer.
///
/// Group 0: `LightUniform` (binding 0), environment (1), G0 (2), G1 (3),
/// G2 (4), depth (5). Group 1: the shared shadow sampling block (CSM
/// matrices + 4 cascade depth maps).
///
/// `hdr == true` outputs linear colour (tone mapped in the Composite pass);
/// `false` applies exposure + the tone map curve like the legacy forward
/// shaders.
pub fn lighting_wgsl(hdr: bool) -> String {
    let template = r#"struct LightUniform {
    inv_view_proj: mat4x4<f32>,
    view: mat4x4<f32>,
    cam_pos: vec4<f32>,
    clear: vec4<f32>,
    params: vec4<f32>,
};
@group(0) @binding(0) var<uniform> light: LightUniform;
@group(0) @binding(1) var<uniform> env: EnvironmentUniform;
@group(0) @binding(2) var g0_tex: texture_2d<f32>;
@group(0) @binding(3) var g1_tex: texture_2d<f32>;
@group(0) @binding(4) var g2_tex: texture_2d<f32>;
@group(0) @binding(5) var depth_tex: texture_depth_2d;
__ENV__
__FINISH__
__SHADOW__
struct VsOut {
    @builtin(position) clip: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    var pts = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let p = pts[vi];
    var out: VsOut;
    out.clip = vec4<f32>(p, 0.0, 1.0);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let coord = vec2<i32>(in.clip.xy);
    let d = textureLoad(depth_tex, coord, 0);
    if (d >= 1.0) {
        // No geometry: keep the cleared background colour (the sky pass, if
        // enabled, overwrites these pixels afterwards).
        return vec4<f32>(light.clear.rgb, 1.0);
    }
    let size = max(light.params.xy, vec2<f32>(1.0, 1.0));
    let ndc = vec2<f32>((in.clip.x / size.x) * 2.0 - 1.0, 1.0 - (in.clip.y / size.y) * 2.0);
    let wp = light.inv_view_proj * vec4<f32>(ndc, d, 1.0);
    let denom = select(1.0, wp.w, abs(wp.w) > 1e-9);
    let world_pos = wp.xyz / denom;
    let g0 = textureLoad(g0_tex, coord, 0);
    let g1 = textureLoad(g1_tex, coord, 0);
    let g2 = textureLoad(g2_tex, coord, 0);
    let n = safe_normalize(g1.xyz);
    let gloss = max(g0.a * 256.0, 1.0);
    // View-space depth (projection `clip.w` of the forward shaders).
    let depth = max(-(light.view * vec4<f32>(world_pos, 1.0)).z, 0.0);
    let l = safe_normalize(env.sun_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    let vis = shadow_visibility(world_pos, n, depth);
    let sun = env.sun_color.rgb * (env.sun_dir.w * ndl * vis);
    var color = g0.rgb * (g2.rgb + sun * g1.w);
    if (g2.a > 0.0) {
        let view_dir = safe_normalize(light.cam_pos.xyz - world_pos);
        let hv = safe_normalize(l + view_dir);
        let ndh = max(dot(n, hv), 0.0);
        let spec = pow(ndh, gloss) * g2.a * vis;
        color = color + env.sun_color.rgb * (env.sun_dir.w * spec * 0.85);
    }
    // Cloud shadow (`clouds.rs`): scales only the dynamic sun contribution
    // (`color - g0 * g2`), the static / ambient term `g0 * g2` stays.
    let cloud_vis = cloud_shadow_factor(world_pos, l);
    color = g0.rgb * g2.rgb + (color - g0.rgb * g2.rgb) * cloud_vis;
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * depth), 0.0, 1.0);
    let fogged = mix(color, env.fog_color.rgb, fog);
    return vec4<f32>(finish_color(fogged, env), 1.0);
}"#;
    let finish_body = if hdr {
        "return c;"
    } else {
        "return tonemap_color(c, env);"
    };
    let finish = format!(
        "fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {{\n    {finish_body}\n}}\n"
    );
    template
        .replace("__ENV__", ENV_STRUCT)
        .replace("__FINISH__", &finish)
        .replace("__SHADOW__", &shadow_block(1))
}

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
            // Legacy (LDR) variant tone maps inside the shader.
            assert!(src.contains("return tonemap_color(c, env);"), "{name} missing tonemap");
            assert!(
                !src.contains("__SHADOW__") && !src.contains("__ENV__") && !src.contains("__FINISH__"),
                "{name} placeholder left"
            );
        }
        assert!(scene_wgsl().contains("@location(3) world_pos"));
        assert!(skinned_batch_wgsl().contains("@location(4) world_pos"));
        assert!(SHADOW_WGSL.contains("light_pass.view_proj * light_pass.model"));
        assert!(shadow_skinned_wgsl().contains("@location(3) bones"));
        assert!(shadow_skinned_batch_wgsl().contains("@builtin(instance_index)"));
    }

    #[test]
    fn hdr_scene_variants_output_linear_color_and_tone_map_lives_in_composite() {
        for (name, src, group) in [
            ("scene", scene_wgsl_for(true), "@group(1) @binding(0) var<uniform> shadow"),
            ("world", world_wgsl_for(true), "@group(2) @binding(0) var<uniform> shadow"),
            ("skinned", skinned_wgsl_for(true), "@group(2) @binding(0) var<uniform> shadow"),
            ("skinned_batch", skinned_batch_wgsl_for(true), "@group(2) @binding(0) var<uniform> shadow"),
        ] {
            assert!(src.contains(group), "{name} HDR shader missing shadow group binding");
            assert!(src.contains("finish_color("), "{name} HDR shader must route through finish_color");
            assert!(
                src.contains("fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {\n    return c;\n}"),
                "{name} HDR variant must output linear colour (no tonemap in shader)"
            );
            assert!(
                !src.contains("__SHADOW__") && !src.contains("__ENV__") && !src.contains("__FINISH__"),
                "{name} HDR placeholder left"
            );
            // The tone map helper itself stays defined (finish_color is a no-op).
            assert!(src.contains("fn finish_color("));
        }
        // Composite (tone mapping) quad shader carries all three curves.
        for needle in [
            "TonemapQuadUniform",
            "tonemap_hdr",
            "mode < 0.5",
            "mode < 1.5",
            "2.51",
            "textureSample(tex, tex_sampler, in.uv)",
            "quad.tonemap.x",
            "quad.tonemap.y",
        ] {
            assert!(TONEMAP_QUAD_WGSL.contains(needle), "tonemap quad shader missing {needle}");
        }
        assert!(!TONEMAP_QUAD_WGSL.contains("needs_tonemap"));
    }

    #[test]
    fn sky_shader_has_gradient_sun_and_far_plane_depth() {
        let hdr = sky_wgsl(true);
        let ldr = sky_wgsl(false);
        for (name, src) in [("hdr", &hdr), ("ldr", &ldr)] {
            for needle in [
                "struct SkyUniform",
                "@group(0) @binding(0) var<uniform> sky: SkyUniform;",
                "@group(0) @binding(1) var<uniform> env: EnvironmentUniform;",
                "inv_view_proj",
                "sky.sun_dir",
                "sky.zenith_color",
                "sky.horizon_color",
                "sky.ground_color",
                "smoothstep(0.99953, 0.99983, s)",
                "out.clip = vec4<f32>(p, 1.0, 1.0)",
                "finish_color(",
            ] {
                assert!(src.contains(needle), "{name} sky shader missing {needle}");
            }
            assert!(
                !src.contains("__ENV__") && !src.contains("__FINISH__"),
                "{name} sky placeholder left"
            );
        }
        assert!(hdr.contains("return c;"), "HDR sky outputs linear colour");
        assert!(
            ldr.contains("return tonemap_color(c, env);"),
            "LDR sky tone maps in the shader"
        );
        // 3-vertex full-screen triangle (no vertex buffer).
        assert!(hdr.matches("vec2<f32>(-1.0, -1.0)").count() == 1);
    }

    #[test]
    fn ui_shader_supports_plain_and_sdf_rounded_modes() {
        for needle in [
            "@location(3) radius: f32",
            "@location(4) mode: u32",
            "@interpolate(flat) mode: u32",
            "rounded_box_sdf",
            "in.mode >= 3u",
            "dpdx(in.uv.x)",
            "dpdy(in.uv.y)",
            "clamp(0.5 - d, 0.0, 1.0)",
            "texel * in.color",
        ] {
            assert!(UI_WGSL.contains(needle), "UI shader missing {needle}");
        }
        assert!(UI_WGSL.contains("abs(p) - (half - vec2<f32>(r, r))"));
        assert!(UI_WGSL.contains("abs(p) - (half - vec2<f32>(r, r))"));
    }

    #[test]
    fn world_shader_has_pbr_lite_bump_specular_and_slope_bias() {
        for src in [world_wgsl(), world_wgsl_for(true)] {
            for needle in [
                "@group(1) @binding(7) var bump_tex: texture_2d<f32>;",
                "cam_pos: vec4<f32>",
                "params2: vec4<f32>",
                "let spec_weight = material.params.w;",
                "let bump_strength = material.params2.x;",
                "let bump_encoding = material.params2.y;",
                "let gloss = material.params2.z;",
                "vec2<f32>(bt.r, bt.b) * 2.0",
                "vec2<f32>(bt.a, bt.b) * 2.0",
                "vec2<f32>(bt.r, bt.g) * 2.0",
                "dpdx(in.world_pos)",
                "dpdy(in.uv)",
                "obj.cam_pos.xyz - in.world_pos",
                "pow(ndh, max(gloss, 1.0))",
                "sun_mask = hm.g;",
            ] {
                assert!(src.contains(needle), "world shader missing {needle}");
            }
        }
        // Slope-scaled shadow bias present in the shared block.
        assert!(SHADOW_TEMPLATE.contains("depth_bias * (1.0 + 1.5 * slope)"));
        assert!(SHADOW_TEMPLATE.contains("let slope = min("));
        assert!(!SHADOW_TEMPLATE.contains("let cmp_depth = ndc.z - depth_bias;"));
    }

    /// Parses + validates one WGSL source with naga (the same front-end the
    /// wgpu backend uses), panicking with the annotated source on error.
    fn naga_validate(name: &str, src: &str) {
        let module = naga::front::wgsl::parse_str(src)
            .unwrap_or_else(|e| panic!("{name}: WGSL parse error:\n{}", e.emit_to_string(src)));
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        );
        validator.validate(&module).unwrap_or_else(|e| {
            panic!("{name}: WGSL validation error:\n{}", e.emit_to_string(src))
        });
    }

    #[test]
    fn deferred_shaders_are_valid_wgsl() {
        let cases: [(&str, String); 8] = [
            ("world_gbuffer", world_gbuffer_wgsl()),
            ("scene_gbuffer", scene_gbuffer_wgsl()),
            ("skinned_gbuffer", skinned_gbuffer_wgsl()),
            ("skinned_batch_gbuffer", skinned_batch_gbuffer_wgsl()),
            ("lighting_hdr", lighting_wgsl(true)),
            ("lighting_legacy", lighting_wgsl(false)),
            ("world_forward_hdr", world_wgsl_for(true)),
            ("sky_forward_hdr", sky_wgsl(true)),
        ];
        for (name, src) in &cases {
            assert!(
                !src.contains("__ENV__") && !src.contains("__FINISH__") && !src.contains("__SHADOW__"),
                "{name}: placeholder left in shader source"
            );
            naga_validate(name, src);
        }
    }

    #[test]
    fn gbuffer_shaders_write_the_documented_channels() {
        let world = world_gbuffer_wgsl();
        for needle in [
            "@group(0) @binding(1) var<uniform> env: EnvironmentUniform;",
            "@group(1) @binding(7) var bump_tex: texture_2d<f32>;",
            "struct GbOut {",
            "@location(0) g0: vec4<f32>,",
            "@location(1) g1: vec4<f32>,",
            "@location(2) g2: vec4<f32>,",
            "if (blend_code > 0.5 && blend_code < 1.5) {",
            "discard;",
            "o.g0 = vec4<f32>(albedo, gloss / 256.0);",
            "o.g1 = vec4<f32>(safe_normalize(n), sun_factor);",
            "o.g2 = vec4<f32>(static_light, spec_factor);",
            "static_light = 2.0 * (lm.rgb + env.ambient.rgb * (0.6 + 0.4 * hm.a));",
            "sun_factor = 2.0 * hm.g;",
            "spec_factor = spec_weight * hm.g;",
            "dpdx(in.world_pos)",
            "dpdy(in.uv)",
        ] {
            assert!(world.contains(needle), "world GBuffer shader missing {needle}");
        }
        // The G-buffer pass never samples shadow maps (PCF moved to lighting).
        assert!(!world.contains("shadow_visibility"));
        assert!(!world.contains("ShadowUniform"));

        for (name, src) in [
            ("scene", scene_gbuffer_wgsl()),
            ("skinned", skinned_gbuffer_wgsl()),
            ("skinned_batch", skinned_batch_gbuffer_wgsl()),
        ] {
            assert!(src.contains("struct GbOut"), "{name} GBuffer missing GbOut");
            assert!(src.contains("o.g2 = vec4<f32>(env.ambient.rgb, 0.0);"), "{name} must write ambient as static light with no specular");
            assert!(src.contains("o.g1 = vec4<f32>(safe_normalize(in.normal), 1.0);"), "{name} must write the normal + sun factor 1");
            assert!(!src.contains("shadow_visibility"), "{name} GBuffer must not sample shadows");
        }
        assert!(skinned_gbuffer_wgsl().contains("o.g0 = vec4<f32>(albedo.rgb * inst.tint.rgb, 0.0);"));
        assert!(skinned_batch_gbuffer_wgsl().contains("o.g0 = vec4<f32>(albedo.rgb * in.tint.rgb, 0.0);"));
    }

    #[test]
    fn lighting_shader_reconstructs_and_accumulates_all_terms() {
        let hdr = lighting_wgsl(true);
        let ldr = lighting_wgsl(false);
        for src in [&hdr, &ldr] {
            for needle in [
                "struct LightUniform {",
                "inv_view_proj: mat4x4<f32>,",
                "view: mat4x4<f32>,",
                "@group(0) @binding(2) var g0_tex: texture_2d<f32>;",
                "@group(0) @binding(3) var g1_tex: texture_2d<f32>;",
                "@group(0) @binding(4) var g2_tex: texture_2d<f32>;",
                "@group(0) @binding(5) var depth_tex: texture_depth_2d;",
                "@group(1) @binding(0) var<uniform> shadow: ShadowUniform;",
                "let d = textureLoad(depth_tex, coord, 0);",
                "if (d >= 1.0) {",
                "return vec4<f32>(light.clear.rgb, 1.0);",
                "let wp = light.inv_view_proj * vec4<f32>(ndc, d, 1.0);",
                "let depth = max(-(light.view * vec4<f32>(world_pos, 1.0)).z, 0.0);",
                "let vis = shadow_visibility(world_pos, n, depth);",
                "let sun = env.sun_color.rgb * (env.sun_dir.w * ndl * vis);",
                "var color = g0.rgb * (g2.rgb + sun * g1.w);",
                "let spec = pow(ndh, gloss) * g2.a * vis;",
                "color = color + env.sun_color.rgb * (env.sun_dir.w * spec * 0.85);",
                "let fog = clamp(1.0 - exp(-density * depth), 0.0, 1.0);",
                "let fogged = mix(color, env.fog_color.rgb, fog);",
                "return vec4<f32>(finish_color(fogged, env), 1.0);",
            ] {
                assert!(src.contains(needle), "lighting shader missing {needle}");
            }
        }
        // HDR: linear output (tone map in Composite); legacy: in-shader curve.
        assert!(hdr.contains("fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {\n    return c;\n}"));
        assert!(ldr.contains("return tonemap_color(c, env);"));
        // LightUniform layout: 2 mat4x4 + 3 vec4 = 176 bytes.
        assert_eq!(LIGHT_UNIFORM_BYTES, 2 * 64 + 3 * 16);
    }

    #[test]
    fn wave20b_sky_water_rain_shaders_are_valid_wgsl() {
        let cases: [(&str, String); 5] = [
            ("sky_hdr", sky_wgsl(true)),
            ("sky_legacy", sky_wgsl(false)),
            ("water_hdr", water_wgsl(true)),
            ("water_legacy", water_wgsl(false)),
            ("rain", rain_wgsl()),
        ];
        for (name, src) in &cases {
            assert!(
                !src.contains("__ENV__") && !src.contains("__FINISH__") && !src.contains("__SKY_SAMPLING__"),
                "{name}: placeholder left in shader source"
            );
            naga_validate(name, src);
        }
    }

    #[test]
    fn wave20b_sky_shader_samples_cube_atlas_and_clouds() {
        for src in [sky_wgsl(true), sky_wgsl(false)] {
            for needle in [
                "@group(0) @binding(2) var sky_tex: texture_2d<f32>;",
                "@group(0) @binding(4) var clouds_tex: texture_2d<f32>;",
                "sky_params: vec4<f32>",
                "clouds_color: vec4<f32>",
                "sky_color: vec4<f32>",
                "fn sky_cube_uv(",
                "fn cloud_uv(",
                "fn cloud_height(",
                "if (sky.sky_params.y > 0.5) {",
                "if (sky.sky_params.z > 0.0 && y > 0.0) {",
                "textureSample(sky_tex, sky_sampler, sky_cube_uv(d))",
                "color = cube * sky.sky_color.rgb;",
                "pow(cloud_height(dir, rot), 25.0)",
                "out[0] = p * 0.7 + d0 * time * 0.1;",
                "out[1] = p * 2.8 + d1 * time * 0.05;",
                // The procedural gradient stays as the fallback branch.
                "color = mix(horizon, zenith, t);",
                "let exponent = max(sky.zenith_color.w, 0.05);",
            ] {
                assert!(src.contains(needle), "sky shader missing {needle}");
            }
        }
    }

    #[test]
    fn wave20b_water_shader_follows_xray_water_ps() {
        for src in [water_wgsl(true), water_wgsl(false)] {
            for needle in [
                "@group(1) @binding(0) var tex: texture_2d<f32>;",
                "@group(3) @binding(0) var<uniform> water: WaterUniform;",
                "@group(3) @binding(3) var nmap_tex: texture_2d<f32>;",
                "let tn0 = water_uv(in.uv * 1.0, p, 0.15, time);",
                "let tn1 = water_uv(in.uv * 1.1, p, 0.55, time);",
                "let navg = n0 + n1 - vec3<f32>(1.0, 1.0, 1.0);",
                "let power = pow(fresnel, 9.0);",
                "let amount = 0.15 + 0.25 * power;",
                "var color = mix(c_reflection, body, base.a);",
                "let clear = clamp(1.0 - fog, 0.0, 1.0);",
                "return vec4<f32>(finish_color(color, env), clear * clear);",
                "vreflect.y = vreflect.y * 2.0 - 1.0;",
                "sin(p.x * 3.1 + time * 9.0 + p.y * 1.7)",
            ] {
                assert!(src.contains(needle), "water shader missing {needle}");
            }
        }
    }

    #[test]
    fn wave20b_rain_shader_is_alpha_blended_streaks() {
        let src = rain_wgsl();
        for needle in [
            "struct RainUniform {",
            "@group(0) @binding(0) var<uniform> rain: RainUniform;",
            "@group(0) @binding(1) var rain_tex: texture_2d<f32>;",
            "out.clip = rain.view_proj * vec4<f32>(in.pos, 1.0);",
            "let t = textureSample(rain_tex, rain_sampler, in.uv);",
            "let rgb = mix(t.rgb * in.color.rgb, env.fog_color.rgb, fog);",
            "return vec4<f32>(rgb, clamp(t.a * in.color.a, 0.0, 1.0));",
        ] {
            assert!(src.contains(needle), "rain shader missing {needle}");
        }
        assert!(!src.contains("fog_color_rgb"));
    }

    #[test]
    fn wave20b_sky_cube_uv_insets_face_borders() {
        // The 3x2 face atlas is packed without a gutter: the face-local UV
        // must be inset by half a texel, otherwise the bilinear taps at the
        // face border blend the neighbouring face (visible seams).
        for src in [sky_wgsl(true), sky_wgsl(false), water_wgsl(true), water_wgsl(false)] {
            assert!(
                !src.contains("let fuv = uv * 0.5 + vec2<f32>(0.5, 0.5);"),
                "un-inset face UV left in the shader"
            );
            assert!(src.contains("let fuv_raw = uv * 0.5 + vec2<f32>(0.5, 0.5);"));
            assert!(src.contains("let face_px = max(f32(textureDimensions(sky_tex).x) / 3.0, 1.0);"));
            assert!(src.contains("let half_texel = 0.5 / face_px;"));
            assert!(src.contains("vec2<f32>(half_texel, half_texel),"));
            assert!(src.contains("vec2<f32>(1.0 - half_texel, 1.0 - half_texel),"));
        }
        // Boundary check of the formula for every face: face-local UV 0 and 1
        // still map inside the face texel range (`0.5 .. face_px - 0.5`).
        let face_px = 512.0f32;
        let half_texel = 0.5 / face_px;
        for face in 0..6u32 {
            let (col, row) = ((face % 3) as f32, (face / 3) as f32);
            for fuv in [0.0f32, 0.5, 1.0] {
                let inset = fuv.clamp(half_texel, 1.0 - half_texel);
                // Clamped border UVs stay at least half a texel inside the cell.
                assert!(inset >= half_texel - 1e-6 && inset <= 1.0 - half_texel + 1e-6);
                let atlas_u = (col + inset) / 3.0;
                let atlas_v = (row + inset) / 2.0;
                let px = atlas_u * face_px * 3.0;
                let py = atlas_v * face_px * 2.0;
                assert!(
                    px >= col * face_px + 0.5 - 1e-3 && px <= (col + 1.0) * face_px - 0.5 + 1e-3,
                    "face {face} fuv {fuv}: u {px} outside the cell"
                );
                assert!(
                    py >= row * face_px + 0.5 - 1e-3 && py <= (row + 1.0) * face_px - 0.5 + 1e-3,
                    "face {face} fuv {fuv}: v {py} outside the cell"
                );
            }
        }
    }
}
