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
#include "env.wgsl"
#include "tonemap_finish.wgsl"
#include "sky_sampling.wgsl"
#include "cloud_sky.wgsl"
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
    // Height fog over the sky background (plan 38 §2): integrate along the
    // view ray up to the weather far plane (or a default distance when the
    // weather supplies none).
    if (env.visual.z > 0.5) {
        let far = select(1000.0, env.fog_phase.y, env.fog_phase.y > 0.0);
        color = height_fog_mix(color, env, sky.cam_pos.xyz, dir, far);
    }
    return vec4<f32>(finish_color(color, env), 1.0);
}
