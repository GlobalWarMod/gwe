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
#include "env.wgsl"
#include "tonemap_finish.wgsl"
#include "sky_sampling.wgsl"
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
    @location(4) baked: vec4<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    let world = obj.model * vec4<f32>(in.pos, 1.0);
    out.clip = obj.view_proj * world;
    out.uv = in.uv;
    out.baked = vertex_light(in.lm_uv);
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
    let c_reflection = refl_env * amount * (1.0 - env.torch_dir.w);
    let l = safe_normalize(env.sun_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    let surf_light = select(env.ambient.rgb, in.baked.rgb, env.torch_dir.w > 0.0 && in.baked.a > 0.5) + env.sun_color.rgb * (env.sun_dir.w * ndl);
    let body = base.rgb * surf_light;
    var color = mix(c_reflection, body, base.a);
    color += base.rgb * torch_light(in.world_pos, n, env);
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(in.depth, 0.0)), 0.0, 1.0);
    color = mix(color, env.fog_color.rgb, fog);
    let clear = clamp(1.0 - fog, 0.0, 1.0);
    return vec4<f32>(finish_color(color, env), clear * clear);
}
