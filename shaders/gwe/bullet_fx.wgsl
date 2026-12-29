// Bullet visual FX (render core, `bullet_fx.rs`): additive camera-facing
// tracer ribbons, muzzle flares and bullet impact dust / spark
// billboards built on the CPU per view (`build_bullet_fx_vertices`), plus the
// laser dot glow (`laser_dot.rs`, kind `3`: one camera-facing additive
// billboard at the laser world hit). Lights use additive blending, sorted
// dust and muzzle smoke use straight alpha. Both batches test depth without writing it.
//
// Group 0: per-view `BulletFxUniform` (`view_proj` + near/far planes and smoke light, 80 B).
// Vertex layout (44 B): `pos.xyz` (world), `uv.xy` (tracer ribbon: `x` across
// `-1..1`, `y` `0` tail .. `1` head; billboards: both `-1..1`), `color.rgba`
// (`rgb` tint, smoke: `r` radius in metres, `g` red light, `b` packed green/blue, `a` = extinction; laser dot: `a` = emissive intensity),
// `misc.xy` (`x` = kind `0` tracer / `1` muzzle flash / `2` impact / `3`
// laser dot / `4` muzzle smoke, `y` = tracer variant `0` ribbon / `1` head,
// signed flash shape, impact variant `0` dust puff / `1` sparks or smoke phase).
struct BulletFxUniform {
    view_proj: mat4x4<f32>,
    params: vec4<f32>,
};
@group(0) @binding(0) var<uniform> fx: BulletFxUniform;

struct BulletFxIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<f32>,
    @location(3) misc: vec2<f32>,
};
struct BulletFxOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) misc: vec2<f32>,
    @location(3) world: vec3<f32>,
    @location(4) @interpolate(flat) smoke_blue: f32,
};

@vertex
fn vs_main(in: BulletFxIn) -> BulletFxOut {
    var out: BulletFxOut;
    out.clip = fx.view_proj * vec4<f32>(in.pos, 1.0);
    out.uv = in.uv;
    out.color = in.color;
    out.smoke_blue = 0.0;
    if (in.misc.x == 4.0) {
        let gb = u32(in.color.b);
        out.color.b = f32(gb & 4095u) / 2047.5;
        out.smoke_blue = f32(gb >> 12u) / 2047.5;
    }
    out.misc = in.misc;
    out.world = in.pos;
    return out;
}

fn tracer_head(uv: vec2<f32>, rgb: vec3<f32>, opacity: f32) -> vec4<f32> {
    let core = (1.0 - smoothstep(0.0, 1.0, length(uv))) * opacity;
    return vec4<f32>(rgb * core, core);
}

fn soft_lobe(p: vec2<f32>, falloff: f32) -> f32 {
    let v = max(1.0 - dot(p, p) * falloff, 0.0);
    return v * v;
}

// A tapered tongue of flame. The curved tip stays fixed to the shot
// through pauses, different view rates and repeated renders.
fn flame(uv: vec2<f32>, axis: vec2<f32>, reach: f32, bend: f32) -> f32 {
    let along = dot(uv, axis);
    let across = dot(uv, vec2<f32>(-axis.y, axis.x)) - bend * along * along;
    return soft_lobe(vec2<f32>(1.5 * along / reach - 0.5, across * (4.5 + 3.0 * along)), 1.0);
}

fn muzzle_flash(uv: vec2<f32>, tint: vec3<f32>, fade: f32, shape: f32) -> vec4<f32> {
    let jets = flame(uv, vec2<f32>(1.0, 0.0), 0.80 + 0.13 * shape, 0.32 * shape)
             + flame(uv, vec2<f32>(-0.60, 0.80), 0.63 - 0.19 * shape, -0.22)
             + flame(uv, vec2<f32>(-0.28, -0.96), 0.57 + 0.15 * shape, 0.38);
    // The CPU supplies (1 - age/life)^3. The white core ends at 40% of
    // the lifetime (0.6^3). The warm halo fades over the whole pulse.
    let core = min(1.0, soft_lobe(uv, 8.0) + 0.78 * jets) * smoothstep(0.216, 1.0, fade);
    let halo = (0.32 * soft_lobe(uv, 1.05) + 0.16 * jets) * sqrt(fade);
    let hot = mix(tint, vec3<f32>(1.0, 0.97, 0.90), 0.72);
    let warm = tint * vec3<f32>(1.0, 0.60, 0.28);
    let energy = 0.90 + 0.10 * shape;
    return vec4<f32>((hot * core + warm * halo) * energy, min(1.0, (core + halo) * energy));
}

// A few overlapping soft lobes break the outline. Their separation
// increases as the cloud disperses. CPU roll varies with the impact seed.
fn dust_cloud(uv: vec2<f32>, tint: vec3<f32>, opacity: f32) -> vec4<f32> {
    let spread = 1.0 - 0.42 * opacity;
    let body = soft_lobe(uv, 1.18);
    let wisps = soft_lobe(uv - spread * vec2<f32>(0.39, 0.18), 3.5)
              + soft_lobe(uv - spread * vec2<f32>(-0.18, 0.47), 4.3)
              + soft_lobe(uv - spread * vec2<f32>(-0.36, -0.25), 3.3);
    let density = min(0.65, 0.38 * body + 0.23 * wisps);
    // Straight alpha: the blend unit applies opacity exactly once. Dust
    // scatters a fraction of the material tint and attenuates the scene.
    return vec4<f32>(tint * (0.32 + 0.12 * wisps), density * opacity);
}

// Integrate a parabolic density along a view ray through a sphere.
// The opaque surface truncates the chord, even if it hides the centre.
fn smoke_chord(radial2: f32, radius: f32, limit: f32) -> f32 {
    let h2 = max(radius * radius - radial2, 0.0);
    let h = sqrt(h2);
    let span = clamp(limit + h, 0.0, 2.0 * h);
    return span * span * (h - span / 3.0) / (radius * radius);
}

// Integrate from the sky to a representative point inside the visible puff.
// Project onto the plane perpendicular to world up. The depth component
// cancels for a sample at the billboard plane.
fn sky_chord(offset: vec2<f32>, up: vec2<f32>, radius: f32) -> f32 {
    let height = dot(offset, up);
    let radial2 = max(dot(offset, offset) - height * height, 0.0);
    return smoke_chord(radial2, radius, -height);
}

fn muzzle_smoke(uv: vec2<f32>, phase: f32, limit: f32, extinction: f32, up: vec2<f32>) -> vec3<f32> {
    let spread = 0.45 + 0.55 * phase;
    let curl = phase * (1.0 - phase);
    let p = uv + curl * vec2<f32>(uv.y * uv.y - 0.2, -uv.x * uv.y);
    let veil = smoke_chord(dot(uv, uv), 0.94, limit);
    let front_offset = p - spread * vec2<f32>(0.38, 0.22);
    let front = smoke_chord(dot(front_offset, front_offset), 0.53, limit + 0.22);
    let back_offset = p - spread * vec2<f32>(-0.42, 0.30);
    let back = smoke_chord(dot(back_offset, back_offset), 0.48, limit - 0.24);
    let base_offset = p - spread * vec2<f32>(-0.18, -0.44);
    let base = smoke_chord(dot(base_offset, base_offset), 0.46, limit);
    let thickness = 0.22 * veil + 0.88 * (front + back + base);
    // Straight-alpha blending multiplies transmittances across overlapping puffs.
    let density = 1.0 - exp(-extinction * thickness);
    // Four closed-form chords, independent of puff size and lamp count.
    let overhead = 0.22 * sky_chord(uv, up, 0.94) + 0.88 * (
        sky_chord(front_offset, up, 0.53) + sky_chord(back_offset, up, 0.48)
        + sky_chord(base_offset, up, 0.46));
    let sky = exp(-extinction * overhead);
    // Approximate nearby lights by a camera-facing source at half optical depth.
    let local = sqrt(max(1.0 - density, 0.0));
    return vec3<f32>(density, sky, local);
}

// One moving, tapered ember. The axes below are unit vectors in the
// randomly rolled billboard, so the streaks stay attached across frames.
fn ember(uv: vec2<f32>, axis: vec2<f32>, travel: f32) -> f32 {
    let across = dot(uv, vec2<f32>(-axis.y, axis.x));
    let along = dot(uv, axis) - travel;
    let streak = vec2<f32>(across * 14.0, along * 4.8);
    return max(0.0, 1.0 - dot(streak, streak));
}

@fragment
fn fs_main(in: BulletFxOut) -> @location(0) vec4<f32> {
    var a: f32;
    var rgb: vec3<f32> = in.color.rgb;
    if (in.misc.x < 0.5) {
        if (in.misc.y > 0.5) {
            // End-on tracer: soft circular head instead of a collapsed ribbon.
            return tracer_head(in.uv, rgb, in.color.a);
        }
        // Tracer ribbon: hot core across the width, slightly brighter head.
        let across = clamp(1.0 - abs(in.uv.x), 0.0, 1.0);
        let core = pow(across, 2.0);
        let glow = across * 0.35;
        let along = mix(0.45, 1.0, clamp(in.uv.y, 0.0, 1.0));
        a = (core + glow) * along * in.color.a;
        rgb = mix(in.color.rgb, vec3<f32>(1.0, 1.0, 1.0), core * 0.55);
    } else if (in.misc.x < 1.5) {
        return muzzle_flash(in.uv, rgb, in.color.a, in.misc.y);
    } else if (in.misc.x < 2.5) {
        // Impact alpha = (1 - age/life)^2. The hot contact dies before
        // the ejected fragments, which retain the metal or glass tint.
        let phase = 1.0 - sqrt(in.color.a);
        let travel = 0.15 + 0.62 * phase * (2.0 - phase);
        let streaks = ember(in.uv, vec2<f32>(1.0, 0.0), travel)
                    + ember(in.uv, vec2<f32>(0.6, 0.8), travel * 0.63)
                    + ember(in.uv, vec2<f32>(-0.8, 0.6), travel * 0.85)
                    + ember(in.uv, vec2<f32>(-0.28, -0.96), travel * 0.72);
        let core = soft_lobe(in.uv, 5.0) * in.color.a;
        a = min(1.0, core + streaks) * in.color.a;
        rgb = mix(rgb, vec3<f32>(1.0, 0.95, 0.8), core * 0.5);
    } else {
        // Laser dot glow: compact hot core plus a soft halo, radial profile
        // over `uv` (`r = 1` is the quad edge). The HDR tone map turns the
        // hot core white.
        let r = length(in.uv);
        let core = pow(clamp(1.0 - r * 2.6, 0.0, 1.0), 3.0);
        let halo = pow(clamp(1.0 - r, 0.0, 1.0), 2.4) * 0.35;
        a = clamp(core + halo, 0.0, 1.0) * in.color.a;
        rgb = mix(in.color.rgb, vec3<f32>(1.0, 1.0, 1.0), core * 0.65);
    }
    return vec4<f32>(rgb * a, a);
}

@group(1) @binding(0) var scene_depth: texture_depth_2d;

@fragment
fn fs_dust(in: BulletFxOut) -> @location(0) vec4<f32> {
    let z = textureLoad(scene_depth, vec2<i32>(in.clip.xy), 0);
    // Take derivatives before divergent discards. Subtract the projected
    // plane first so a grazing wall has zero residual slope. A corner or
    // silhouette can pass the absolute depth test but fail this local test.
    let residual = z - in.clip.z;
    let slope = abs(vec2<f32>(dpdxFine(residual), dpdyFine(residual)));
    let footprint = vec2<f32>(length(dpdxFine(in.world)), length(dpdyFine(in.world)));
    // Transparent glass (kind 6) has no receiver depth. The collision
    // plane supplies the fragment depth. Only nearer opaque geometry hides it.
    if (in.misc.x > 5.5) {
        if (in.clip.z > z) {
            discard;
        }
        let p = in.uv;
        let r = length(p);
        let a = atan2(p.y, p.x + 0.00001);
        let shape = in.misc.y;
        let phase = shape * 6.2831853;
        let edge = r + 0.025 * sin(9.0 * a + phase) + 0.017 * cos(13.0 * a);
        let core = 1.0 - smoothstep(0.13, 0.21, edge);
        let frost = 1.0 - smoothstep(0.23, 0.41, edge);
        let spokes = 3.0 + round(2.0 * shape);
        let bend = 0.25 * sin(16.0 * r + phase) + 0.57 * sin(3.0 * a + phase);
        let ray = abs(sin(spokes * a + bend)) * r;
        let tip = 0.82 + 0.16 * sin(5.0 * a + phase);
        let cracks = (1.0 - smoothstep(0.015, 0.085, ray)) * (1.0 - smoothstep(0.39, tip, r));
        let color = mix(in.color.rgb, vec3<f32>(0.018), core);
        return vec4<f32>(color, max(frost, cracks) * 0.73 * in.color.a);
    }
    // Static mark (kind 5). Match the receiver on either side of the
    // contact plane, allowing for depth quantisation and collision mesh error.
    if (in.misc.x > 4.5) {
        let n = fx.params.x;
        let f = fx.params.y;
        let depth = n * f / (n + (1.0 - z) * (f - n));
        let error = abs(depth - 1.0 / in.clip.w);
        // Convert metres to device depth using dz/d(view distance).
        // Allow four D24 steps for rasterisation and depth rounding.
        let rate = n * f / (f - n) * in.clip.w * in.clip.w;
        let tolerance = 0.35 * footprint * rate + vec2<f32>(2.4e-7);
        if (z >= 1.0 || error > 0.012 || any(slope > tolerance)) {
            discard;
        }
        let p = in.uv;
        let chip = 0.09 * sin(13.0 * p.x + 4.0 * p.y) * cos(17.0 * p.y);
        let radius = length(p) + chip;
        let hole = 1.0 - smoothstep(0.25, 0.42, radius);
        let rim = 1.0 - smoothstep(0.42, 0.88, radius);
        let color = mix(in.color.rgb, vec3<f32>(0.006), hole);
        let alpha = max(hole, rim * in.misc.y) * in.color.a;
        return vec4<f32>(color, alpha * (1.0 - smoothstep(0.006, 0.012, error)));
    }
    if (in.misc.x < 3.5 && in.clip.z >= z) {
        discard;
    }
    // Perspective depth in metres. Clear depth represents open sky.
    let near = fx.params.x;
    let far = fx.params.y;
    let scene = near * far / (near + (1.0 - z) * (far - near));
    let gap = scene - 1.0 / in.clip.w;
    let fade = select(smoothstep(0.0, 0.04, gap), 1.0, z >= 1.0);
    if (in.misc.x > 3.5) {
        let limit = select(gap / max(in.color.r, 0.0001), 1.0, z >= 1.0);
        // Recover the world-height gradient in billboard coordinates so
        // rotating the puff never rotates the incident sky light.
        let dx = dpdxFine(in.uv);
        let dy = dpdyFine(in.uv);
        let det = dx.x * dy.y - dx.y * dy.x;
        let grad = dpdxFine(in.world.y) * vec2<f32>(dy.y, -dy.x)
            + dpdyFine(in.world.y) * vec2<f32>(-dx.y, dx.x);
        let up = grad * sign(det) / max(abs(det) * in.color.r, 1e-12);
        let plume = muzzle_smoke(in.uv, in.misc.y, limit, in.color.a, up);
        let illumination = vec3<f32>(in.color.gb, in.smoke_blue) * plume.z
            + vec3<f32>(fx.params.z * plume.y);
        return vec4<f32>(vec3<f32>(0.16, 0.17, 0.18) * illumination, plume.x);
    }
    let cloud = dust_cloud(in.uv, in.color.rgb, in.color.a);
    return vec4<f32>(cloud.rgb, cloud.a * fade);
}
