struct LightUniform {
    inv_view_proj: mat4x4<f32>,
    view: mat4x4<f32>,
    cam_pos: vec4<f32>, // xyz: camera
    clear: vec4<f32>,
    params: vec4<f32>,
    blockers: array<vec4<f32>, 768>,
};
@group(0) @binding(0) var<uniform> light: LightUniform;
@group(0) @binding(1) var<uniform> env: EnvironmentUniform;
@group(0) @binding(2) var g0_tex: texture_2d<f32>;
@group(0) @binding(3) var g1_tex: texture_2d<f32>;
@group(0) @binding(4) var g2_tex: texture_2d<f32>;
@group(0) @binding(5) var depth_tex: texture_depth_2d;
#include "env.wgsl"
#include "tonemap_finish.wgsl"
#include "shadow_block.wgsl"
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

// A signed, one-pixel depth derivative from the more continuous side.
// Sky or missing neighbours must not tilt the surface at a silhouette.
fn contact_slope(q: vec2<i32>, axis: vec2<i32>, size: vec2<i32>, depth: f32) -> f32 {
    let a = q - axis;
    let b = q + axis;
    let da = select(1.0, textureLoad(depth_tex, max(a, vec2<i32>(0)), 0), all(a >= vec2<i32>(0)));
    let db = select(1.0, textureLoad(depth_tex, min(b, size - vec2<i32>(1)), 0), all(b < size));
    let lo = select(2.0, depth - da, da < 1.0);
    let hi = select(2.0, db - depth, db < 1.0);
    return select(lo, hi, abs(hi) < abs(lo));
}

// Differentiate inverse projection before the homogeneous divide. Its
// positive scale cancels in the cross product. Reject disconnected surfaces
// (> eight pixels of depth change per pixel) instead of borrowing a normal.
fn contact_normal(q: vec2<i32>, size: vec2<f32>, depth: f32, pos: vec3<f32>, n: vec3<f32>) -> vec3<f32> {
    let dx = contact_slope(q, vec2<i32>(1, 0), vec2<i32>(size), depth);
    let dy = contact_slope(q, vec2<i32>(0, 1), vec2<i32>(size), depth);
    let inv = light.inv_view_proj;
    let ray = inv[2].xyz - pos * inv[2].w;
    let x = (inv[0].xyz - pos * inv[0].w) * (2.0 / size.x);
    let y = (inv[1].xyz - pos * inv[1].w) * (-2.0 / size.y);
    if (max(abs(dx), abs(dy)) >= 2.0 ||
        max(dx * dx, dy * dy) * dot(ray, ray) > 64.0 * max(dot(x, x), dot(y, y))) {
        return vec3<f32>(0.0);
    }
    let raw = cross(x + ray * dx, y + ray * dy);
    let geo = raw * inverseSqrt(max(dot(raw, raw), 1e-30));
    return select(-geo, geo, dot(geo, n) >= 0.0);
}

fn opaque_contact(q: vec2<i32>) -> bool {
    let normal = textureLoad(g1_tex, q, 0).xyz;
    return dot(normal, normal) < 2.0;
}

#if gtao
// Search one side of a slice through the camera ray. Theta is measured
// from the view direction towards the slice tangent. Missing samples keep
// the open horizon at the receiver's tangent plane.
fn gtao_arc(coord: vec2<i32>, size: vec2<f32>, pos: vec3<f32>, n: vec3<f32>,
            view: vec3<f32>, tangent: vec3<f32>, reach: vec2<f32>) -> f32 {
    let nv = dot(n, view);
    let nt = dot(n, tangent);
    let open_cos = clamp(-nt * inverseSqrt(nv * nv + nt * nt), -1.0, 1.0);
    var horizon = open_cos;
    for (var i = 1; i <= 4; i++) {
        // Concentrate samples near the receiver (1, 3, 6, 10 / 12).
        let q = coord + vec2<i32>(round(reach * (f32(i * (i + 1)) / 24.0)));
        if (any(q < vec2<i32>(0)) || any(q >= vec2<i32>(size))) {
            break;
        }
        let d = textureLoad(depth_tex, q, 0);
        if (d >= 1.0) {
            continue;
        }
        let ndc = ((vec2<f32>(q) + 0.5) / size - 0.5) * vec2<f32>(2.0, -2.0);
        let wp = light.inv_view_proj * vec4<f32>(ndc, d, 1.0);
        if (wp.w <= 1e-6) {
            continue;
        }
        let delta = wp.xyz / wp.w - pos;
        let dist = length(delta);
        if (dist >= 0.42 || dot(n, delta) <= 0.008 || !opaque_contact(q)) {
            continue;
        }
        // Offset the receiver to suppress self-occlusion. Fade each candidate
        // towards the open horizon before taking the maximum, so a distant
        // silhouette cannot erase a closer contact.
        let ray = delta - n * 0.008;
        let c = clamp(dot(view, ray) * inverseSqrt(max(dot(ray, ray), 1e-10)), -1.0, 1.0);
        horizon = max(horizon, mix(c, open_cos, smoothstep(0.10, 0.42, dist)));
    }
    if (horizon <= open_cos) {
        return 0.0;
    }
    // Integral of (nv*cos(theta) + nt*sin(theta))*sin(theta) over
    // the blocked arc [acos(horizon), acos(open_cos)].
    let arc = acos(open_cos) - acos(horizon);
    let area = nv * horizon * horizon + nt * (arc + horizon * sqrt(max(1.0 - horizon * horizon, 0.0)));
    return max(0.5 * area, 0.0);
}

fn gtao(coord: vec2<i32>, size: vec2<f32>, pos: vec3<f32>, n: vec3<f32>, depth: f32) -> f32 {
    let view = safe_normalize(light.cam_pos.xyz - pos);
    if (dot(n, view) <= 0.01) {
        return 0.0;
    }
    // Space three slices evenly about the actual view ray, including at the
    // screen edges. Project the 42 cm search radius into the current view.
    let y = safe_normalize(cross(view, light.inv_view_proj[0].xyz));
    let x = cross(y, view);
    let v = (light.view * vec4<f32>(view, 0.0)).xyz;
    let pixel = 2.0 * depth * length(light.inv_view_proj[0].xyz) / size.x;
    var axis = vec2<f32>(1.0, 0.0);
    var sum = 0.0;
    for (var i = 0; i < 3; i++) {
        let tangent = x * axis.x + y * axis.y;
        let t = (light.view * vec4<f32>(tangent, 0.0)).xyz;
        let offset = (t.xy - v.xy * (t.z / max(v.z, 1e-4))) * vec2<f32>(1.0, -1.0);
        let reach = offset * min(64.0 / max(length(offset), 1e-4), 0.42 / max(pixel, 1e-4));
        sum += gtao_arc(coord, size, pos, n, view, tangent, reach);
        sum += gtao_arc(coord, size, pos, n, view, -tangent, -reach);
        axis = axis * 0.5 + vec2<f32>(-axis.y, axis.x) * 0.8660254;
    }
    return min(sum * (0.75 / 3.0), 0.25) * (1.0 - smoothstep(10.0, 18.0, depth));
}
#else
// Full-resolution, fixed spiral. Missing taps count as open space so
// occlusion fades at silhouettes and borders without a history buffer.
fn contact_ao(coord: vec2<i32>, size: vec2<f32>, pos: vec3<f32>, n: vec3<f32>, depth: f32) -> f32 {
    let pixel = 2.0 * depth * length(light.inv_view_proj[0].xyz) / size.x;
    let radius = min(40.0, 0.42 / max(pixel, 0.0001));
    var offset = vec2<f32>(1.0, 0.0);
    var sum = 0.0;
    for (var i = 0; i < 8; i++) {
        let q = coord + vec2<i32>(round(offset * (radius * (f32(i) + 1.0) / 8.0)));
        offset = mat2x2<f32>(vec2<f32>(-0.73737, 0.67549), vec2<f32>(-0.67549, -0.73737)) * offset;
        if (any(q < vec2<i32>(0)) || any(q >= vec2<i32>(size))) {
            continue;
        }
        let d = textureLoad(depth_tex, q, 0);
        if (d >= 1.0) {
            continue;
        }
        let uv = (vec2<f32>(q) + 0.5) / size;
        let ndc = uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0);
        let wp = light.inv_view_proj * vec4<f32>(ndc, d, 1.0);
        if (wp.w <= 1e-6) {
            continue;
        }
        let delta = wp.xyz / wp.w - pos;
        let dist = max(length(delta), 0.001);
        let horizon = max((dot(n, delta) - 0.012) / dist - 0.10, 0.0);
        if (horizon > 0.0 && dist < 0.42 && opaque_contact(q)) {
            sum += horizon * (1.0 - smoothstep(0.10, 0.42, dist));
        }
    }
    return min(sum * (0.75 / 8.0), 0.25) * (1.0 - smoothstep(10.0, 18.0, depth));
}

#endif
#if local_bounce
// Projected depth is linear along a screen-space segment. Use finer
// steps on long rays to catch thin posts. Approximate a one-pixel
// tolerance in depth-buffer units using d(1/z)/dz = -1/z^2.
fn bounce_visible(coord: vec2<i32>, offset: vec2<i32>, d: f32, end_d: f32, bias: f32) -> bool {
    let span = max(abs(offset.x), abs(offset.y));
    // Keep the original quarter points at every sampling rate.
    let segments = 4 * clamp((span + 7) / 8, 1, 3);
    for (var i = 1; i < segments; i++) {
        let t = f32(i) / f32(segments);
        let p = coord + vec2<i32>(round(vec2<f32>(offset) * t));
        if (textureLoad(depth_tex, p, 0) + bias < mix(d, end_d, t)) {
            return false;
        }
    }
    return true;
}

// Two interleaved rings, with misses counted as zero. Only opaque world
// surfaces emit. G0.a always stores at least 1/256 gloss there, while
// skinned and test-scene geometry write zero and can only receive.
fn local_bounce(coord: vec2<i32>, size: vec2<f32>, pos: vec3<f32>, n: vec3<f32>,
                d: f32, depth: f32) -> vec3<f32> {
    let pixel = 2.0 * depth * length(light.inv_view_proj[0].xyz) / size.x;
    // Underground ambient is zero. Limit reflected energy independently,
    // without injecting any light into unlit surfaces.
    let indoor = env.torch_dir.w > 0.0;
    let limit = select(env.ambient.rgb, vec3<f32>(0.12), indoor);
    let radius = min(96.0, 0.5 / max(pixel, 0.0001));
    let bias = (0.008 + pixel) / max(abs(light.inv_view_proj[2].w) * depth * depth, 1e-6);
    var axis = vec2<f32>(1.0, 0.0);
    var sum = vec3<f32>(0.0);
    for (var i = 0; i < 8; i++) {
        let offset = vec2<i32>(round(axis * radius * select(0.5, 1.0, i % 2 == 1)));
        axis = vec2<f32>(axis.x - axis.y, axis.x + axis.y) * 0.70710678;
        let q = coord + offset;
        if (any(q < vec2<i32>(0)) || any(q >= vec2<i32>(size))) {
            continue;
        }
        let end_d = textureLoad(depth_tex, q, 0);
        let source = textureLoad(g0_tex, q, 0);
        if (end_d >= 1.0 || source.a == 0.0) {
            continue;
        }
        let ndc = ((vec2<f32>(q) + 0.5) / size - 0.5) * vec2<f32>(2.0, -2.0);
        let wp = light.inv_view_proj * vec4<f32>(ndc, end_d, 1.0);
        if (wp.w <= 1e-6) {
            continue;
        }
        let other = wp.xyz / wp.w;
        let delta = other - pos;
        let dist = length(delta);
        let facing = dot(n, delta) - 0.01;
        let emitter = textureLoad(g1_tex, q, 0);
        let source_n = emitter.xyz;
        if (facing <= 0.0 || dist >= 0.8 || dot(source_n, source_n) >= 2.0) {
            continue;
        }
        let normal = contact_normal(q, size, end_d, other, source_n);
        let emitting = -dot(normal, delta) - 0.01;
        if (emitting <= 0.0 || !bounce_visible(coord, offset, d, end_d, bias)) {
            continue;
        }
        let weight = facing * emitting / (dist * dist) * (1.0 - smoothstep(0.3, 0.8, dist));
        // G2 already includes the baked and ambient terms. Never sample
        // the lit frame or add another ambient term to the emitter.
        var diffuse = source.rgb * textureLoad(g2_tex, q, 0).rgb;
        // Only trace a sun shadow at accepted emitters with headroom.
        // G1.w is the level's baked sun mask, including sheltered interiors.
        if (env.sun_dir.w > 0.0 && emitter.w > 0.0 && any(diffuse < 2.0 * env.ambient.rgb)) {
            let l = safe_normalize(env.sun_dir.xyz);
            let incidence = min(dot(normal, l), dot(source_n, l));
            if (incidence > 0.0) {
                let visibility = shadow_visibility(other, normal, 1.0 / wp.w)
                    * cloud_shadow_factor(other, l);
                diffuse += source.rgb * env.sun_color.rgb
                    * (incidence * visibility * emitter.w * env.sun_dir.w);
            }
        }
        if (indoor && env.torch_pos.w > 0.0) {
            diffuse += source.rgb * torch_light(other, normal, env);
        }
        sum += min(diffuse, 2.0 * limit) * weight;
    }
    return min(sum * (1.5 / 8.0), limit * 0.33) * (1.0 - smoothstep(10.0, 16.0, depth));
}

#endif
// Two-sided segment test against static geometry, including off-screen walls.
fn lamp_blocked(pos: vec3<f32>, delta: vec3<f32>, index: u32) -> bool {
    let bias = 0.025 / max(length(delta), 0.001);
    for (var j = 0u; j < 8u; j++) {
        let k = index * 24u + 3u * j;
        let a = light.blockers[k];
        if (a.w == 0.0) { break; }
        let e1 = light.blockers[k + 1u].xyz;
        let e2 = light.blockers[k + 2u].xyz;
        let h = cross(delta, e2);
        let det = dot(e1, h);
        if (abs(det) < 1e-6) { continue; }
        let s = pos - a.xyz;
        let q = cross(s, e1);
        let u = dot(s, h) / det;
        let v = dot(delta, q) / det;
        let t = dot(e2, q) / det;
        if (u >= 0.0 && v >= 0.0 && u + v <= 1.0 && t > bias && t < 1.0 - bias) {
            return true;
        }
    }
    return false;
}

// Six 5 cm steps toward the sun. For the perspective game camera the
// inverse VP basis lengths give the horizontal and vertical FOV tangents.
fn sun_contact(pos: vec3<f32>, n: vec3<f32>, l: vec3<f32>, depth: f32, size: vec2<f32>, lamp: bool) -> f32 {
    let tangent = vec2<f32>(length(light.inv_view_proj[0].xyz), length(light.inv_view_proj[1].xyz));
    let pixel = 2.0 * depth * tangent.x / size.x;
    let thickness = clamp(0.035 + pixel, 0.035, 0.09);
    let origin = (light.view * vec4<f32>(pos + n * 0.012, 1.0)).xyz;
    // Keep the sun kernel unchanged. For the strongest local lamp trace
    // a finite segment, excluding the light itself and geometry behind it.
    let span = select(0.30, min(length(l), 2.4), lamp);
    let count = select(6, clamp(i32(ceil(span / 0.12)), 6, 20), lamp);
    let stride = select(0.05, span / f32(count + 1), lamp);
    let direction = select(l, safe_normalize(l), lamp);
    let step = (light.view * vec4<f32>(direction * stride, 0.0)).xyz;
    for (var i = 1; i <= count; i++) {
        let p = origin + step * f32(i);
        if (p.z >= -0.01) {
            break;
        }
        let uv = 0.5 + vec2<f32>(0.5, -0.5) * p.xy / (-p.z * tangent);
        if (any(uv < vec2<f32>(0.0)) || any(uv >= vec2<f32>(1.0))) {
            break;
        }
        let q = vec2<i32>(uv * size);
        let d = textureLoad(depth_tex, q, 0);
        if (d >= 1.0) {
            continue;
        }
        let ndc = ((vec2<f32>(q) + 0.5) / size - 0.5) * vec2<f32>(2.0, -2.0);
        let wp = light.inv_view_proj * vec4<f32>(ndc, d, 1.0);
        if (wp.w <= 1e-6) {
            continue;
        }
        let gap = -p.z - 1.0 / wp.w;
        if (gap > 0.002 && gap < max(thickness, select(0.0, stride, lamp)) && dot(wp.xyz / wp.w - pos, n) > 0.014 && opaque_contact(q)) {
            if (lamp) {
                return 0.85 * (1.0 - smoothstep(1.8, 2.4, stride * f32(i)))
                    * (1.0 - smoothstep(6.0, 12.0, depth));
            }
            return 0.40 * (1.0 - smoothstep(0.16, 0.35, 0.05 * f32(i)))
                * (1.0 - smoothstep(6.0, 12.0, depth));
        }
    }
    return 0.0;
}

@fragment
#if local_bounce
fn fs_bounce(in: VsOut) -> @location(0) vec4<f32> {
#else
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
#endif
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
    let solid = dot(g1.xyz, g1.xyz) < 2.0;
    let ao = light.params.z > 0.5 && depth < 18.0 && solid;
    let contact = light.params.w > 0.5 && depth < 12.0 && vis > 0.0 && env.sun_dir.w > 0.0
        && ndl > 0.05 && g1.w > 0.0 && solid;
    var geometric = vec3<f32>(0.0);
#if local_bounce
    let bounce = g0.a == 0.0 && depth < 16.0;
    if (ao || contact || bounce) {
#else
    if (ao || contact) {
#endif
        geometric = contact_normal(coord, size, d, world_pos, n);
    }
    // A missing normal contributes neither AO nor a direct contact shadow.
    if (contact && dot(geometric, l) > 0.05) {
        color -= (color - g0.rgb * g2.rgb) * sun_contact(world_pos, geometric, l, depth, size, false);
    }
    // Cloud shadow scales only the dynamic sun contribution.
    let cloud_vis = cloud_shadow_factor(world_pos, l);
    color = g0.rgb * g2.rgb + (color - g0.rgb * g2.rgb) * cloud_vis;
    if (ao && dot(geometric, geometric) > 0.5) {
        // Leave the baked irradiance, sun and specular contributions intact.
#if gtao
        color -= g0.rgb * min(g2.rgb, env.ambient.rgb) * gtao(coord, size, world_pos, geometric, depth);
#else
        color -= g0.rgb * min(g2.rgb, env.ambient.rgb) * contact_ao(coord, size, world_pos, geometric, depth);
#endif
    }
#if local_bounce
    if (bounce && dot(geometric, geometric) > 0.5) {
        // Fade the extra fill in direct sunlight, before either fog path.
        let direct = dot(sun * g1.w, vec3<f32>(0.2126, 0.7152, 0.0722)) * cloud_vis;
        if (direct < 0.75) {
            color += g0.rgb * local_bounce(coord, size, world_pos, geometric, d, depth)
                * (1.0 - smoothstep(0.05, 0.75, direct));
        }
    }
#endif
    color += g0.rgb * torch_light(world_pos, n, env);
    if (g0.a == 0.0 && env.torch_dir.w > 0.0) {
        // Trace only the strongest lamp and never shadow the other lights.
        let lamps = local_lamp_light(world_pos, n, env);
        color += g0.rgb * lamps.total;
        if (light.params.w > 0.5 && solid && depth < 12.0 && dot(lamps.delta, lamps.delta) > 0.0) {
            let face = contact_normal(coord, size, d, world_pos, n);
            let dir = lamps.delta / max(length(lamps.delta), 0.32);
            if (dot(face, dir) > 0.05) {
                var shade = 0.0;
                if (light.params.w > 1.5 && lamp_blocked(world_pos, lamps.delta, lamps.index)) {
                    shade = 0.95 * (1.0 - smoothstep(6.0, 12.0, depth));
                } else {
                    shade = sun_contact(world_pos, face, lamps.delta, depth, size, true);
                }
                color -= g0.rgb * lamps.direct * shade;
            }
        }
    }
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * depth), 0.0, 1.0);
    var fogged = mix(color, env.fog_color.rgb, fog);
    if (env.visual.z > 0.5) {
        // Height fog (plan 38 §2): analytic height profile + sun scatter.
        let to_p = world_pos - light.cam_pos.xyz;
        fogged = height_fog_mix(color, env, light.cam_pos.xyz, safe_normalize(to_p), length(to_p));
    }
    return vec4<f32>(finish_color(fogged, env), 1.0);
}
