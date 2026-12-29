struct EnvironmentUniform {
    sun_dir: vec4<f32>,
    sun_color: vec4<f32>,
    ambient: vec4<f32>,
    fog_color: vec4<f32>,
    // Weather visual v2 (plan 38 §2, `weather_visual.rs`): appended after the
    // historical 64-byte layout; all zero while the features are off.
    // `visual`: x = wetness 0..1, y = animation time (s), z = height fog on.
    visual: vec4<f32>,
    // `fog_height`: x = density at base (1/m), y = falloff (1/m),
    // z = base height (m), w = top height clamp (m).
    fog_height: vec4<f32>,
    // `fog_color_h`: height-fog ambient colour (rgb).
    fog_color_h: vec4<f32>,
    // `fog_sun`: height-fog sun in-scattering colour (rgb) + intensity (w).
    fog_sun: vec4<f32>,
    // `fog_phase`: x = Henyey-Greenstein anisotropy g, y = far plane (m,
    // 0 = no clamp).
    fog_phase: vec4<f32>,
    torch_pos: vec4<f32>,
    torch_dir: vec4<f32>,
    lamp_count: vec4<f32>,
    lamps: array<vec4<f32>, 64>,
};

// See decode_one_vertex_buffer. Alpha distinguishes a black bake from no bake.
fn vertex_light(uv: vec2<f32>) -> vec4<f32> {
    if (uv.y == -65536.0 && uv.x >= 0.0 && uv.x <= 16777215.0) {
        return vec4<f32>(2.0 * unpack4x8unorm(u32(uv.x)).rgb, 1.0);
    }
    return vec4<f32>(0.0);
}

struct LampSample {
    index: u32,
    total: vec3<f32>,
    direct: vec3<f32>,
    delta: vec3<f32>,
};

fn local_lamp_light(pos: vec3<f32>, normal: vec3<f32>, e: EnvironmentUniform) -> LampSample {
    var result: LampSample;
    if (e.lamp_count.x == 0.0) { return result; }
    var lamps = e.lamps;
    var peak = 0.0;
    for (var i = 0u; i < u32(e.lamp_count.x); i++) {
        let lamp = lamps[2u * i];
        let delta = lamp.xyz - pos;
        let d2 = dot(delta, delta);
        let radius2 = lamp.w * lamp.w;
        if (d2 < radius2) {
            // Approximate broad fixtures and nearby scatter on moving surfaces.
            // Keep the fill local to each lamp, with a fully dark back side.
            let cosine = dot(normal, delta) * inverseSqrt(max(d2, 1e-6));
            let diffuse = 1.8 * max(0.0, 0.4 + 0.6 * cosine);
            let fade = 1.0 - d2 / radius2;
            let rgb = lamps[2u * i + 1u].rgb * diffuse * fade * fade;
            result.total += rgb;
            let power = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
            if (power > peak) {
                peak = power;
                result.index = i;
                result.direct = rgb;
                result.delta = delta;
            }
        }
    }
    return result;
}

const HEIGHT_FOG_EPS: f32 = 1e-3;
const HEIGHT_FOG_MAX_TAU: f32 = 80.0;
const WET_ALBEDO_DARKEN: f32 = 0.15;
const WET_GLOSS_GAIN: f32 = 1.5;
const WET_SPEC_ADD: f32 = 0.55;
const WET_RIPPLE: f32 = 0.06;

fn safe_normalize(v: vec3<f32>) -> vec3<f32> {
    let len = length(v);
    return select(vec3<f32>(0.0, 1.0, 0.0), v / max(len, 1e-6), len > 1e-6);
}

// Use the primary eye for every view so zoom never changes the beam.
fn torch_light(pos: vec3<f32>, n: vec3<f32>, e: EnvironmentUniform) -> vec3<f32> {
    if (e.torch_pos.w == 0.0) { return vec3<f32>(0.0); }
    let ray = pos - e.torch_pos.xyz;
    let d2 = max(dot(ray, ray), 0.0001);
    let direction = ray * inverseSqrt(d2);
    let angle = dot(direction, e.torch_dir.xyz);
    let beam = smoothstep(0.88, 0.99, angle) + 1.4 * smoothstep(0.974, 0.999, angle);
    let power = beam * max(dot(n, -direction), 0.0) / (1.0 + 0.055 * d2);
    return vec3<f32>(1.0, 0.96, 0.86) * power * (1.0 - smoothstep(400.0, 900.0, d2));
}

// --- height fog (weather visual v2, `weather_visual.rs`) --------------------
// Analytic exponential height profile clamped to `base..=top`:
//   sigma(y) = density * exp(-falloff * (clamp(y, base, top) - base))
// Integrated along the view ray from the camera height. Mirrors
// `height_fog_*` in `crates/gwe-render/src/weather_visual.rs`.
fn height_fog_antiderivative(fh: vec4<f32>, y: f32) -> f32 {
    let density = max(fh.x, 0.0);
    let falloff = max(fh.y, 0.0);
    let base = fh.z;
    let top = max(fh.w, base);
    if (falloff <= 1e-6) {
        return density * y;
    }
    if (y <= base) {
        return density * (y - base);
    }
    if (y <= top) {
        return density * (1.0 - exp(-falloff * (y - base))) / falloff;
    }
    let span = density * (1.0 - exp(-falloff * (top - base))) / falloff;
    return span + density * exp(-falloff * (top - base)) * (y - top);
}

fn height_fog_optical_depth(fh: vec4<f32>, cam_y: f32, dir_y: f32, distance: f32) -> f32 {
    let density = max(fh.x, 0.0);
    let falloff = max(fh.y, 0.0);
    let dist = max(distance, 0.0);
    if (density <= 0.0 || dist <= 0.0) {
        return 0.0;
    }
    if (falloff <= 1e-6) {
        return density * dist;
    }
    if (abs(dir_y) < HEIGHT_FOG_EPS) {
        let base = fh.z;
        let top = max(fh.w, base);
        let yc = clamp(cam_y, base, top);
        return density * exp(-falloff * (yc - base)) * dist;
    }
    let y0 = cam_y;
    let y1 = cam_y + dir_y * dist;
    let g0 = height_fog_antiderivative(fh, y0);
    let g1 = height_fog_antiderivative(fh, y1);
    return max((g1 - g0) / dir_y, 0.0);
}

// Normalized Henyey-Greenstein phase (`1.0` isotropic, forward-peaked toward
// the sun for positive g).
fn height_fog_phase(cos_theta: f32, anisotropy: f32) -> f32 {
    let g = clamp(anisotropy, -0.95, 0.95);
    let c = clamp(cos_theta, -1.0, 1.0);
    let denom = max(1.0 + g * g - 2.0 * g * c, 1e-4);
    return (1.0 - g * g) / pow(denom, 1.5);
}

// Height-fog mix: ambient fog colour + sun in-scattering over `distance`
// metres along `dir` from `cam_pos` (clamped to `fog_phase.y` far plane when
// positive).
fn height_fog_mix(
    color: vec3<f32>,
    env: EnvironmentUniform,
    cam_pos: vec3<f32>,
    dir: vec3<f32>,
    distance: f32,
) -> vec3<f32> {
    var dist = max(distance, 0.0);
    let far = env.fog_phase.y;
    if (far > 0.0) {
        dist = min(dist, far);
    }
    let tau = clamp(
        height_fog_optical_depth(env.fog_height, cam_pos.y, dir.y, dist),
        0.0,
        HEIGHT_FOG_MAX_TAU,
    );
    let trans = exp(-tau);
    let amount = 1.0 - trans;
    let sun = safe_normalize(env.sun_dir.xyz);
    let phase = height_fog_phase(dot(dir, sun), env.fog_phase.x);
    let sun_vis = smoothstep(-0.08, 0.12, sun.y);
    let scatter = env.fog_sun.w * phase * sun_vis;
    let fog_col = env.fog_color_h.rgb + env.fog_sun.rgb * scatter;
    return color * trans + fog_col * amount;
}

// --- wet surfaces (weather visual v2) ---------------------------------------
fn wet_albedo(albedo: vec3<f32>, wetness: f32) -> vec3<f32> {
    return albedo * (1.0 - wetness * WET_ALBEDO_DARKEN);
}

fn wet_gloss(gloss: f32, wetness: f32) -> f32 {
    return clamp(gloss * (1.0 + wetness * WET_GLOSS_GAIN), 1.0, 256.0);
}

fn wet_spec_weight(spec: f32, wetness: f32) -> f32 {
    return spec + wetness * WET_SPEC_ADD;
}

// World-space XZ ripple gradient (deterministic, animated by time).
fn wet_ripple(world_pos: vec3<f32>, time: f32) -> vec2<f32> {
    let p = world_pos.xz;
    let a = sin(p.x * 7.5 + time * 6.0) * cos(p.y * 5.5 - time * 4.0);
    let b = sin((p.x + p.y) * 4.0 - time * 5.0);
    return vec2<f32>(a * 0.6 + b * 0.4, a * 0.35 - b * 0.5);
}

// Pooling depends on the underlying surface, independently of bump mapping.
fn wet_normal(n: vec3<f32>, surface_up: f32, world_pos: vec3<f32>, time: f32, wetness: f32) -> vec3<f32> {
    if (surface_up <= 0.5) {
        return n;
    }
    let film = wetness * smoothstep(0.5, 0.85, surface_up);
    let r = wet_ripple(world_pos, time);
    return safe_normalize(n + vec3<f32>(r.x, 0.0, r.y) * (film * WET_RIPPLE));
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

fn shade_surface(
    albedo: vec3<f32>,
    normal: vec3<f32>,
    depth: f32,
    world_pos: vec3<f32>,
    cam_pos: vec3<f32>,
    env: EnvironmentUniform,
    shadow_vis: f32,
) -> vec3<f32> {
    let n = safe_normalize(normal);
    let l = safe_normalize(env.sun_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    let light = env.ambient.rgb + env.sun_color.rgb * (env.sun_dir.w * ndl * shadow_vis);
    let lit = albedo * (light + torch_light(world_pos, n, env) + local_lamp_light(world_pos, n, env).total);
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(depth, 0.0)), 0.0, 1.0);
    var fogged = mix(lit, env.fog_color.rgb, fog);
    if (env.visual.z > 0.5) {
        let to_p = world_pos - cam_pos;
        fogged = height_fog_mix(lit, env, cam_pos, safe_normalize(to_p), length(to_p));
    }
    return finish_color(fogged, env);
}
