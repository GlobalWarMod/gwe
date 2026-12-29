struct WorldUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    cam_pos: vec4<f32>,
};
// Layout shared with the `xray` water shader (`shaders::WATER_TEMPLATE`),
// 8 `vec4` = 128 bytes:
//   params   = (time, rain_density, sky_cube_bound, water_intensity)
//   misc     = (sky_rotation, wind_speed, wind_dir_x, wind_dir_z)
//   zenith   = (rgb, horizon_exponent)
//   horizon  = (rgb, haze)
//   ground   = (rgb, unused)
//   sky_color= (rgb, unused)
//   wave     = (amplitude, roughness, foam, absorb_scale)
//   extra    = reserved
struct WaterUniform {
    params: vec4<f32>,
    misc: vec4<f32>,
    zenith: vec4<f32>,
    horizon: vec4<f32>,
    ground: vec4<f32>,
    sky_color: vec4<f32>,
    wave: vec4<f32>,
    extra: vec4<f32>,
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
// Linear scene depth copy (`R32Float`, `textureLoad` only): the view depth
// of whatever opaque geometry is behind this water pixel.
@group(3) @binding(5) var depth_tex: texture_2d<f32>;
#if water_ssr
@group(3) @binding(6) var opaque_hdr: texture_2d<f32>;
@group(3) @binding(7) var scene_normal: texture_2d<f32>;
#endif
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
struct FsIn {
    @builtin(position) pos: vec4<f32>,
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
// gradient of the current sky settings (same model as the `xray` shader).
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

// Analytic capillary waves: gradient (d/dx, d/dz) of three sinusoidal
// surface height waves travelling with the wind. Deep-water dispersion
// w = sqrt(g * k) fixes the angular speeds (deterministic in `time`).
// Each coefficient is the wave steepness (height * wavenumber): real
// capillary ripples stay around 0.03..0.15. The earlier values (0.62/0.30/0.12
// multiplied by k) were slopes of 3..4, i.e. 70-degree normal tilt, which
// turned the coherent sky reflection into a periodic bright/dark mosaic.
// `footprint` (world metres per pixel from `fwidth(p)`) band-limits every
// wave: a wave fades out before its wavelength drops under ~2 pixels.
fn capillary_gradient(p: vec2<f32>, t: f32, wd: vec2<f32>, amp: f32, footprint: f32) -> vec2<f32> {
    var g = vec2<f32>(0.0, 0.0);
    // Dominant wind ripple: wavelength 1.30 m, rotated +15 deg from the wind.
    let d0 = vec2<f32>(wd.x * 0.966 - wd.y * 0.259, wd.x * 0.259 + wd.y * 0.966);
    let aa0 = 1.0 - smoothstep(0.32, 0.65, footprint);
    g = g + d0 * (0.15 * aa0 * cos(dot(d0, p) * 4.833 + t * 6.88));
    // Cross chop: wavelength 0.57 m, rotated -55 deg.
    let d1 = vec2<f32>(wd.x * 0.574 + wd.y * 0.819, -wd.x * 0.819 + wd.y * 0.574);
    let aa1 = 1.0 - smoothstep(0.14, 0.29, footprint);
    g = g + d1 * (0.10 * aa1 * cos(dot(d1, p) * 11.02 + t * 10.40 + 1.7));
    // Fine capillary detail: wavelength 0.21 m, rotated +100 deg.
    let d2 = vec2<f32>(-wd.x * 0.174 - wd.y * 0.985, wd.x * 0.985 - wd.y * 0.174);
    let aa2 = 1.0 - smoothstep(0.05, 0.11, footprint);
    g = g + d2 * (0.055 * aa2 * cos(dot(d2, p) * 29.90 + t * 17.13 + 4.1));
    return g * amp;
}

#if water_ssr
// Project a world-space ray once. Interpolate (uv * clip.w, clip.w) in
// metres, then divide at each sample. The linear depth copy uses the same w.
fn trace_water_ray(pos: vec2<f32>, depth: f32, dir: vec3<f32>) -> vec4<f32> {
    let miss = vec4<f32>(0.0);
    let size = vec2<f32>(textureDimensions(depth_tex));
    let delta = obj.view_proj * vec4<f32>(dir, 0.0);
    if (delta.w <= 0.05 || dir.y <= 0.0) {
        return miss;
    }
    let origin = vec3<f32>(pos / size, 1.0) * depth;
    let step = vec3<f32>(delta.xy * vec2<f32>(0.5, -0.5) + vec2<f32>(0.5 * delta.w), delta.w);
    var lo = 0.0;
    // First crossing only. Going through a discontinuity to find a second
    // hit would project occluded scenery onto the front of the bank.
    for (var i = 1; i <= 24; i++) {
        var hi = 0.07 * f32(i * i);
        let p = origin + step * hi;
        let uv = p.xy / p.z;
        if (any(uv <= vec2<f32>(0.0)) || any(uv >= vec2<f32>(1.0))) {
            return miss;
        }
        if (p.z < textureLoad(depth_tex, vec2<i32>(uv * size), 0).r) {
            lo = hi;
            continue;
        }
        for (var j = 0; j < 6; j++) {
            let mid = (lo + hi) * 0.5;
            let q = origin + step * mid;
            if (q.z < textureLoad(depth_tex, vec2<i32>(q.xy / q.z * size), 0).r) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let hit = origin + step * hi;
        let coord = hit.xy / hit.z * size;
        let border = min(coord, size - coord);
        let edge = min(border.x, border.y);
        if (edge < 1.0 || hi < 0.10 || distance(coord, pos) < 1.0) {
            return miss;
        }
        let pixel = vec2<i32>(coord);
        let z = textureLoad(depth_tex, pixel, 0).r;
        let normal = textureLoad(scene_normal, pixel, 0).xyz;
        // G1 length two identifies alpha-tested foliage. Avoid subpixel
        // holes, back faces, sky and depth jumps across silhouettes.
        let facing = -dot(normal, dir);
        let thickness = 0.045 + 0.004 * hit.z;
        if (dot(normal, normal) > 2.0 || facing <= 0.0 || abs(hit.z - z) >= thickness) {
            return miss;
        }
        // The entire bilinear footprint must belong to a continuous surface.
        let base = vec2<i32>(coord - vec2<f32>(0.5));
        let taps = vec4<f32>(
            textureLoad(depth_tex, base, 0).r,
            textureLoad(depth_tex, base + vec2<i32>(1, 0), 0).r,
            textureLoad(depth_tex, base + vec2<i32>(0, 1), 0).r,
            textureLoad(depth_tex, base + vec2<i32>(1, 1), 0).r,
        );
        let diff = abs(taps - vec4<f32>(z));
        let spread = max(max(diff.x, diff.y), max(diff.z, diff.w));
        let tolerance = 0.04 + 4.0 * z / size.y;
        if (spread >= tolerance) {
            return miss;
        }
        // Thin foliage and back faces can share the bank's depth. Check
        // the other three HDR filter taps before blending their colours.
        for (var k = 0; k < 4; k++) {
            let tap = base + vec2<i32>(k % 2, k / 2);
            if (all(tap == pixel)) {
                continue;
            }
            let neighbour = textureLoad(scene_normal, tap, 0).xyz;
            if (dot(neighbour, neighbour) > 2.0 || dot(neighbour, dir) >= 0.0) {
                return miss;
            }
        }
        let confidence = smoothstep(1.0, 0.06 * size.y + 1.0, edge)
            * smoothstep(0.10, 0.40, hi) * (1.0 - smoothstep(25.0, 40.0, hi))
            * smoothstep(0.0, 0.3, facing)
            * (1.0 - smoothstep(0.5 * thickness, thickness, abs(hit.z - z)))
            * (1.0 - smoothstep(0.5 * tolerance, tolerance, spread));
        let hdr = textureSampleLevel(opaque_hdr, sky_sampler, coord / size, 0.0).rgb;
        return vec4<f32>(hdr, confidence);
    }
    return miss;
}
#endif

@fragment
fn fs_main(in: FsIn) -> @location(0) vec4<f32> {
    let time = water.params.x;
    let rain = clamp(water.params.y, 0.0, 1.0);
    let wind_speed = water.misc.y;
    let amp = water.wave.x;
    let roughness = clamp(water.wave.y, 0.0, 1.0);
    let foam_amt = clamp(water.wave.z, 0.0, 1.0);
    let absorb_scale = max(water.wave.w, 0.05);
    let base = textureSample(tex, tex_sampler, in.uv);

    // Normal map: two X-Ray scroll taps (`water_normal`, tile 1.0 / 1.1,
    // amplitude 0.15 / 0.55) plus a fine third tap of the same map at a
    // different tile / scroll speed that acts as the secondary ripple layer.
    let p = in.world_pos.xz;
    let tn0 = water_uv(in.uv * 1.0, p, 0.15, time);
    let tn1 = water_uv(in.uv * 1.1, p, 0.55, time);
    let tn2 = in.uv * 2.7 + vec2<f32>(0.31, 0.17) * time
        + vec2<f32>(sin(time * 0.23 + p.y * 0.31), cos(time * 0.19 + p.x * 0.27)) * 0.11;
    let n0 = textureSample(nmap_tex, nmap_sampler, tn0).xyz;
    let n1 = textureSample(nmap_tex, nmap_sampler, tn1).xyz;
    let n2 = textureSample(nmap_tex, nmap_sampler, tn2).xyz;
    let navg = n0 + n1 - vec3<f32>(1.0, 1.0, 1.0);
    var xy = navg.xy + (n2.xy - vec2<f32>(0.5, 0.5)) * 0.65;
    if (rain > 0.0) {
        // Rain drops: cheap animated perturbation of the ripple field.
        let ripple = vec2<f32>(
            sin(p.x * 3.1 + time * 9.0 + p.y * 1.7),
            cos(p.y * 3.3 - time * 8.0 + p.x * 1.3),
        );
        xy = xy + ripple * (0.25 * rain);
    }
    var n = safe_normalize(in.normal);
    // Tangent basis from the screen-space derivatives (the level format has
    // no vertex tangents).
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
    // Analytic capillary waves + rain stipple on top of the normal maps.
    // The world-space pixel footprint band-limits the high-frequency waves
    // (no distant shimmer / aliasing of the periodic ripple).
    let footprint = max(length(fwidth(p)), 1e-5);
    var wd = vec2<f32>(water.misc.z, water.misc.w);
    let wl = length(wd);
    wd = select(vec2<f32>(1.0, 0.0), wd / max(wl, 1e-5), wl > 1e-5);
    var grad = capillary_gradient(p, time, wd, amp, footprint);
    if (rain > 0.0) {
        grad = grad + vec2<f32>(
            sin(p.x * 23.0 + time * 13.0 + p.y * 7.0),
            cos(p.y * 19.0 - time * 11.0 + p.x * 5.0),
        ) * (0.04 * rain);
    }
    // Slopes are gentle: perturb the normal in the world XZ plane.
    let gw = vec3<f32>(-grad.x, 0.0, -grad.y);
    n = safe_normalize(n + (gw - n * dot(n, gw)));

    let v2point = safe_normalize(in.world_pos - obj.cam_pos.xyz);
    let view_dir = -v2point;
    let l = safe_normalize(env.sun_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    let cos_v = clamp(dot(n, view_dir), 0.0, 1.0);

    // --- Fresnel (Schlick, F0 = 0.02) + sky reflection ---------------------
    let fresnel = 0.02 + 0.98 * pow(1.0 - cos_v, 5.0);
    // Murky pond: the sky reflection is only a faint sheen. The previous
    // 0.40 weight turned grazing angles into a pale milky sheet ("glare");
    // 0.16 with stronger roughness damping and sky * 0.72 keeps the body
    // colour dominant while a soft reflection still shows the sky tone.
    let refl_weight = clamp(fresnel * (1.0 - 0.85 * roughness) * 0.16, 0.0, 0.20);
    let r = reflect(-view_dir, n);
    let rs = safe_normalize(vec3<f32>(r.x, max(r.y, 0.02), r.z));
    let refl = water_sky(rs) * (0.72 * (1.0 - env.torch_dir.w));

    // --- Sun glint (normalised Blinn-Phong, roughness widens the lobe) -----
    // Kept intentionally subtle: the harsh glint was the main glare source.
    let half_v = safe_normalize(l + view_dir);
    let ndh = max(dot(n, half_v), 0.0);
    let shininess = mix(1400.0, 70.0, roughness);
    let lobe = pow(ndh, shininess) * ((shininess + 8.0) / 25.13274);
    let sun_up = smoothstep(-0.02, 0.06, l.y);
    let sun_spec = env.sun_color.rgb
        * (env.sun_dir.w * sun_up * clamp(lobe, 0.0, 3.0) * (0.35 + 0.65 * ndl) * 0.10);

    // --- Water body (depth absorption / turbidity / colour) ----------------
    let surf_light = select(env.ambient.rgb, in.baked.rgb, env.torch_dir.w > 0.0 && in.baked.a > 0.5) + env.sun_color.rgb * (env.sun_dir.w * max(ndl, 0.0));
    let body = base.rgb * surf_light;
    // Linear scene depth behind this pixel (metres, view depth) minus the
    // water fragment depth = water column thickness (soft water).
    let px = vec2<i32>(in.pos.xy);
    let scene_depth = textureLoad(depth_tex, px, 0).r;
    let thickness = clamp(scene_depth - in.depth, 0.0, 60.0);
    let depth_t = clamp(1.0 - exp(-thickness * 1.15 * absorb_scale), 0.0, 1.0);
    // Murky standing water: strong red/brown absorption even in the first
    // decimetres, so the bottom and underwater grass disappear quickly.
    let absorb = vec3<f32>(1.35, 0.55, 0.40) * absorb_scale;
    let trans = exp(-thickness * absorb);
    // Shallow: olive-green and lit by the transmitted bottom; deep: dark
    // green-brown. Suspended silt / algae in-scatter gives the opaque murky
    // look instead of a clear tinted mirror.
    let shallow = body * vec3<f32>(0.62, 0.74, 0.54);
    let deep = body * (vec3<f32>(0.16, 0.24, 0.17) + vec3<f32>(0.09, 0.06, 0.025) * (1.0 - trans.r));
    let murk = surf_light * vec3<f32>(0.11, 0.135, 0.085) * (0.35 + 0.65 * depth_t);
    let body_col = mix(shallow, deep, depth_t) + murk;
    let shore = smoothstep(0.0, 0.08, thickness);

    // --- Foam: wind crests + rain dimples -----------------------------------
    // No shoreline foam ring: the thin bright ring read as a line artifact
    // along the bank while wading; wind crests carry the foam instead.
    let foam_noise = 0.5 + 0.5 * sin(p.x * 5.3 + p.y * 4.1 + time * 1.7)
        * sin(p.y * 6.7 - p.x * 3.9 - time * 1.3);
    let foam_detail = clamp(0.5 + xy.x * 0.8 + xy.y * 0.8, 0.0, 1.0);
    let crest_foam = smoothstep(0.78, 0.97, foam_noise) * (0.45 + 0.55 * foam_detail);
    let rain_foam = smoothstep(0.80, 0.98, foam_noise) * rain;
    let foam_mask = clamp(foam_amt * crest_foam * 0.45 + rain_foam * 0.20, 0.0, 1.0);
    let foam_col = vec3<f32>(0.62, 0.68, 0.70)
        * (env.ambient.rgb + env.sun_color.rgb * (env.sun_dir.w * max(ndl, 0.0) * 0.8));

    // --- Compose -----------------------------------------------------------
    // Nearly opaque murky water (floor ~0.67): hides the bottom and the
    // submerged grass that otherwise shows through as dark line artifacts.
    let body_opacity = clamp((0.80 + 0.20 * depth_t) * (0.84 + 0.16 * clamp(base.a, 0.0, 1.0)), 0.0, 1.0);
    var color = mix(body_col, refl, refl_weight) + sun_spec;
#if water_ssr
    // Trace large forms with a low-slope normal. Full-frequency ripples
    // still contribute to the glint and the existing sky response.
    if (view_dir.y > 0.0 && abs(in.normal.y) > 0.8 && thickness > 0.02 && roughness < 0.96) {
        let up = vec3<f32>(0.0, 1.0, 0.0);
        let wave_n = select(-n, n, n.y >= 0.0);
        let macro_n = safe_normalize(mix(up, wave_n, 0.18));
        let reflected = reflect(-view_dir, macro_n);
        let hit = trace_water_ray(in.pos.xy, in.depth, reflected);
        // The scene lobe already loses intensity with roughness. Reserve
        // the additional fade for breaking waves so that clear weather
        // with a strong wind still shows the bank.
        let confidence = hit.a * (1.0 - smoothstep(0.70, 0.96, roughness))
            * smoothstep(0.0, 0.06, reflected.y);
        // Replace the reflected lobe on a hit. Misses retain the original
        // faint sky sheen. Do not add a second reflection over the sky.
        let f = 0.02 + 0.98 * pow(1.0 - clamp(dot(view_dir, macro_n), 0.0, 1.0), 5.0);
        let scene_weight = f * (1.0 - 0.50 * roughness) * 0.85;
        color = mix(color, mix(body_col, hit.rgb, scene_weight) + sun_spec, confidence);
    }
#endif
    color = mix(color, foam_col, foam_mask);
    var alpha = clamp(max(max(body_opacity, refl_weight), foam_mask), 0.0, 1.0) * shore;
    color += base.rgb * torch_light(in.world_pos, n, env);
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(in.depth, 0.0)), 0.0, 1.0);
    color = mix(color, env.fog_color.rgb, fog);
    let clear = clamp(1.0 - fog, 0.0, 1.0);
    return vec4<f32>(finish_color(color, env), clamp(alpha * clear * clear, 0.0, 1.0));
}
