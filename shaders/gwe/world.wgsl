struct WorldUniform {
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
#include "env.wgsl"
#include "tonemap_finish.wgsl"
#include "shadow_block.wgsl"
#include "cutaway.wgsl"
#include "rain_cover.wgsl"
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
    @location(5) baked: vec4<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    let world = obj.model * vec4<f32>(in.pos, 1.0);
    out.clip = obj.view_proj * world;
    out.uv = in.uv;
    out.baked = vertex_light(in.lm_uv);
    out.lm_uv = select(in.lm_uv, vec2<f32>(0.0), out.baked.a > 0.5);
    out.normal = (obj.model * vec4<f32>(in.normal, 0.0)).xyz;
    out.depth = max(out.clip.w, 0.0);
    out.world_pos = world.xyz;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    if (obj.cam_pos.w > 0.5 && cutaway_discard(in.world_pos, in.clip.xy, in.normal, material.params.z)) {
        discard;
    }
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
    var spec_weight = material.params.w;
    let bump_strength = material.params2.x;
    let bump_encoding = material.params2.y;
    var gloss = material.params2.z;
    let surface_normal = safe_normalize(in.normal);
    var n = surface_normal;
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
    // Wet surfaces (plan 38 §2): wetness darkens the albedo, boosts gloss /
    // specular and perturbs the normal with an animated world-space ripple.
    var wetness = clamp(env.visual.x, 0.0, 1.0);
    if (wetness > 0.0 && blend_code < 2.5) {
        wetness *= rain_exposure(in.world_pos, surface_normal.y);
    }
    if (wetness > 0.0 && blend_code < 2.5) {
        albedo = wet_albedo(albedo, wetness);
        gloss = wet_gloss(gloss, wetness);
        spec_weight = wet_spec_weight(spec_weight, wetness);
        n = wet_normal(n, surface_normal.y, in.world_pos, env.visual.y, wetness);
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
    } else if (env.torch_dir.w > 0.0 && in.baked.a > 0.5) {
        color = albedo * in.baked.rgb;
    } else {
        color = albedo * (env.ambient.rgb + sun);
    }
    if (blend_code < 2.5) {
        color += albedo * torch_light(in.world_pos, safe_normalize(n), env);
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
    var fogged = mix(color, env.fog_color.rgb, fog);
    if (env.visual.z > 0.5) {
        // Height fog (plan 38 §2): analytic height profile + sun scatter.
        let to_p = in.world_pos - obj.cam_pos.xyz;
        fogged = height_fog_mix(color, env, obj.cam_pos.xyz, safe_normalize(to_p), length(to_p));
    }
    return vec4<f32>(finish_color(fogged, env), alpha);
}
