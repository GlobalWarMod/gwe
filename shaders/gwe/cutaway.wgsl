// Cutaway occlusion (plan 39): world-space "cut" spheres hide what the rays
// from the selected entity hit (roofs / ceilings above the marker).
//
// Included by `world.wgsl` (forward Scene pass) and `world_gbuffer.wgsl`
// (deferred-lite G-buffer pass). The uniform lives in the per-material group 1
// (`world_texture_layout`, binding 8) shared by every world material, so no
// per-draw bind group switch is needed and the depth-only shadow pass stays
// untouched (it never includes this file).
//
// `CutawayUniform` layout (544 bytes, vec4 aligned, packed by
// `gwe_render::cutaway::CutawayUniform`):
//   params.x = active cut point count (0 = disabled: no discard at all)
//   params.y = default radius for manual spheres, zero for classified contacts
//   params.z = mode: 0 = dither (screen-door), 1 = hide (discard in radius)
//   params.w = dither alpha (0..1, share of discarded pixels inside a cut)
//   height.x = maximum ray height in metres (app scheduler; reserved here)
//   height.yz = wall flags for points 0..15 and 16..31 (integer values)
//   height.w = squared maximum hit-to-plane separation in metres
//   points[i].xyz = world-space cut sphere centre
//   points[i].w   = cut sphere radius in metres
const CUTAWAY_MAX_POINTS: i32 = 32;
const CUTAWAY_FALLOFF_INNER: f32 = 0.65;

struct CutawayUniform {
    params: vec4<f32>,
    height: vec4<f32>,
    points: array<vec4<f32>, 32>,
};
@group(1) @binding(8) var<uniform> cutaway: CutawayUniform;

// Ordered 4x4 Bayer matrix threshold in (0, 1), mid-cell sampled.
fn cutaway_bayer4x4(x: u32, y: u32) -> f32 {
    var m = array<f32, 16>(
        0.0, 8.0, 2.0, 10.0,
        12.0, 4.0, 14.0, 6.0,
        3.0, 11.0, 1.0, 9.0,
        15.0, 7.0, 13.0, 5.0,
    );
    return (m[(y & 3u) * 4u + (x & 3u)] + 0.5) / 16.0;
}

fn cutaway_in_sphere(pos: vec3<f32>, point: vec4<f32>) -> bool {
    let delta = pos - point.xyz;
    return dot(delta, delta) < point.w * point.w;
}

// Cut strength at `world_pos`: maximum over the active cut spheres of
// `1 - smoothstep(0.65 r, r, d)` (0 outside every sphere, 1 inside 0.65 r).
fn cutaway_fade(world_pos: vec3<f32>, normal: vec3<f32>) -> f32 {
    let count = i32(cutaway.params.x);
    if (count <= 0) {
        return 0.0;
    }
    let n = min(count, CUTAWAY_MAX_POINTS);
    let walls = u32(cutaway.height.y) | (u32(cutaway.height.z) << 16u);
    let normal_sq = dot(normal, normal);
    let floor_or_ceiling = normal.y * normal.y >= 0.36 * normal_sq;
    // A wall cut must not remove a floor. A slab cut at a corner must
    // not open a neighbouring wall either. Keep unclassified tool spheres.
    let contacts = cutaway.params.y == 0.0;
    let steep_mask = select(0xffffffffu, walls, contacts);
    let eligible = select(steep_mask, ~walls, floor_or_ceiling);
    let plane_limit_sq = cutaway.height.w * normal_sq;
    var fade: f32 = 0.0;
    // Every wall ellipsoid fits in its sphere. Test four bounds at once
    // before applying shape and falloff. The 32 slots have zero-radius padding.
    for (var base: i32 = 0; base < n; base += 4) {
        if (((eligible >> u32(base)) & 15u) == 0u) { continue; }
        let hits = vec4<bool>(
            cutaway_in_sphere(world_pos, cutaway.points[base]),
            cutaway_in_sphere(world_pos, cutaway.points[base + 1]),
            cutaway_in_sphere(world_pos, cutaway.points[base + 2]),
            cutaway_in_sphere(world_pos, cutaway.points[base + 3]));
        if (!any(hits)) { continue; }
        for (var i = base; i < min(base + 4, n); i += 1) {
            if (!hits[i - base] || (eligible & (1u << u32(i))) == 0u) { continue; }
            let p = cutaway.points[i];
            let r = max(p.w, 1e-4);
            var delta = world_pos - p.xyz;
            // Keep the cut local to the hit layer, even at grazing angles.
            // Use the interpolated mesh normal before bump mapping. Squaring
            // avoids normalizing and works for either side of a slab.
            let offset = dot(delta, normal);
            if (offset * offset > plane_limit_sq) { continue; }
            if ((walls & (1u << u32(i))) != 0u) {
                delta = delta * vec3<f32>(2.0, 1.0, 2.0);
            }
            let d = length(delta);
            if (d < r) {
                fade = max(fade, 1.0 - smoothstep(r * CUTAWAY_FALLOFF_INNER, r, d));
            }
        }
    }
    return clamp(fade, 0.0, 1.0);
}

// `true` when the fragment is discarded: direct discard in `hide` mode,
// Bayer screen-door (`threshold < fade * alpha`) in `dither` mode. With zero
// cut points (`params.x < 0.5`) the uniform branch returns immediately, so a
// frame without cuts is bit-identical to the pre-cutaway shader.
fn cutaway_discard(world_pos: vec3<f32>, frag_xy: vec2<f32>, normal: vec3<f32>, blend_code: f32) -> bool {
    if (cutaway.params.x < 0.5) {
        return false;
    }
    // Alpha-tested foliage, glass and additive batches are not structural.
    if (blend_code > 0.5) {
        return false;
    }
    let fade = cutaway_fade(world_pos, normal);
    if (fade <= 0.0) {
        return false;
    }
    if (cutaway.params.z > 0.5) {
        return true;
    }
    let px = vec2<u32>(max(frag_xy, vec2<f32>(0.0)));
    let threshold = cutaway_bayer4x4(px.x, px.y);
    return threshold < fade * clamp(cutaway.params.w, 0.0, 1.0);
}
