// Instanced detail objects (X-Ray `level.details`: grass / clutter).
//
// One draw call per detail model: static local geometry in vertex buffer 0,
// per-instance data in vertex buffer 1 (step mode `Instance`):
// * VB0 (20 B/vertex): `pos: vec3<f32>` local metres, `uv: vec2<f32>` atlas UV
//   (`fvfVertexIn` of the file, there are no normals in the format);
// * VB1 (40 B/instance): `pos: vec3<f32>` world base (the slot `y_base`),
//   `scale`, `yaw` (radians), `hemi` / `sun` (slot light 0..1), `wave` flags
//   (`0` = still / `DO_NO_WAVING`, `1` = wind wave 1, `2` = wind wave 2),
//   `bend: vec2<f32>` (CPU trample field: XZ bend direction × press amount,
//   `(0, 0)` = upright).
//
// Lighting / deformation follow the X-Ray R2 detail shaders
// (`deffer_detail_w_flat.vs`, `deffer_detail_s_flat.vs`, `deffer_grass.vs`,
// `deffer_grass.ps`):
// * the vertex normal is synthesised from the instance centre:
//   `N = normalize(world_pos - inst_pos + (0, 0.75, 0))`;
// * wind sway (`wave > 0`, `calc_cyclic` + the `[details]` swing_normal
//   constants of `system.ltx`: amp1 0.1, amp2 0.05, rot1 30 s, rot2 1 s,
//   speed 2): `pos.xz += dir * (H * calc_cyclic(dot(pos, wave))) * frac`,
//   `H` = vertex height above the instance base, `frac = clamp(H * 0.75, 0, 1)`
//   (approximates X-Ray's per-vertex `t = y / model height`);
// * trample bend (`|inst.bend| > 1e-4`, CPU field from `trample.rs`): the
//   stalk above the base (`h = max(local.y, 0)`) bends away from the footprint
//   by `ang = clamp(|inst.bend|, 0, 1) * TRAMPLE_BEND_MAX` rad:
//   `local = (x + dir.x·h·sin(ang), h·cos(ang), z + dir.y·h·sin(ang))` — the
//   base stays at `inst.pos`, the height drops by `cos` and the wind sway
//   below uses the bent stalk height;
// * albedo is the `build_details` atlas, alpha-tested at `def_aref = 96/255`
//   (the file stores no mips: the renderer generates a BC mip chain);
// * `light = hemi_color * clamp(hemi, 0.05, 1) + sun_color * sun * max(N·L, 0)`
//   with the GWE environment + CSM shadow / cloud shadow; the albedo is
//   multiplied by `2` like X-Ray `lmape.ps` (`light * base * 2`).
//
// Bind groups: 0 = view (`WorldUniform`: `view_proj` + `model` (identity) +
// `cam_pos.xyz` camera position, `cam_pos.w` = animation time in seconds; the
// shared environment uniform), 1 = detail atlas (texture + repeat sampler),
// 2 = the shared shadow sampling block (`shadow_block.wgsl`).

struct WorldUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    cam_pos: vec4<f32>,
};
@group(0) @binding(0) var<uniform> obj: WorldUniform;
@group(0) @binding(1) var<uniform> env: EnvironmentUniform;
@group(1) @binding(0) var atlas_tex: texture_2d<f32>;
@group(1) @binding(1) var atlas_sampler: sampler;
#include "env.wgsl"
#include "tonemap_finish.wgsl"
#include "shadow_block.wgsl"

// X-Ray `def_aref` = 96/255: alpha-test cutoff of the detail atlas.
const DETAIL_ALPHA_CUTOFF: f32 = 0.3764706;
// X-Ray `lmape.ps`: `final = light * base * 2`.
const DETAIL_LIGHT_FACTOR: f32 = 2.0;
// Trample bend: maximum bend angle (rad, ~66°) at a full press (|bend| = 1).
const TRAMPLE_BEND_MAX: f32 = 1.15;

struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
};
struct InstIn {
    @location(2) pos: vec3<f32>,
    @location(3) scale: f32,
    @location(4) yaw: f32,
    @location(5) hemi: f32,
    @location(6) sun: f32,
    @location(7) wave: f32,
    @location(8) bend: vec2<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) depth: f32,
    @location(3) world_pos: vec3<f32>,
    // `x` = hemisphere light, `y` = sun light of the slot (`c_hemi` / `c_dir`).
    @location(4) light: vec2<f32>,
};

// X-Ray `calc_cyclic` (`common.h`): triangle wave on `[-1, 1]`.
fn calc_cyclic(x: f32) -> f32 {
    let f = 2.8284271 * fract(x) - 1.4142136;
    return f * f - 1.0;
}

@vertex
fn vs_main(v: VsIn, inst: InstIn) -> VsOut {
    var out: VsOut;
    let c = cos(inst.yaw);
    let s = sin(inst.yaw);
    // Rotate the local vertex around +Y and scale it to world metres.
    var local = vec3<f32>(
        c * v.pos.x + s * v.pos.z,
        v.pos.y,
        -s * v.pos.x + c * v.pos.z,
    ) * inst.scale;
    // Trample (CPU field): bend the stalk away from the footprint. `bend` is
    // the XZ direction × press amount (length clamped to 1 = full press); the
    // base stays at `inst.pos`, the tip rotates by up to ~66° and the height
    // drops by `cos`.
    let bend_len = length(inst.bend);
    if (bend_len > 1e-4 && local.y > 0.0) {
        let bend_dir = inst.bend / bend_len;
        let amt = clamp(bend_len, 0.0, 1.0);
        let ang = amt * TRAMPLE_BEND_MAX;
        let sa = sin(ang);
        let ca = cos(ang);
        let h = max(local.y, 0.0);
        local = vec3<f32>(
            local.x + bend_dir.x * h * sa,
            h * ca,
            local.z + bend_dir.y * h * sa,
        );
    }
    var wp = inst.pos + local;
    if (inst.wave > 0.5) {
        // `[details]` swing_normal: rot1 = 30 s, rot2 = 1 s, speed = 2.
        let t = obj.cam_pos.w;
        var wave: vec4<f32>;
        var dir: vec2<f32>;
        if (inst.wave < 1.5) {
            wave = vec4<f32>(1.0 / 5.0, 1.0 / 7.0, 1.0 / 3.0, t * 2.0) / 6.2831853;
            dir = vec2<f32>(sin(t * 0.20943951), cos(t * 0.20943951)) * 0.1;
        } else {
            wave = vec4<f32>(1.0 / 3.0, 1.0 / 7.0, 1.0 / 5.0, t * 2.0) / 6.2831853;
            dir = vec2<f32>(sin(t * 6.2831853), cos(t * 6.2831853)) * 0.05;
        }
        let h = max(local.y, 0.0);
        let frac = clamp(h * 0.75, 0.0, 1.0);
        // `dot(pos, wave)` is a vec4 dot: `pos.w = 1` adds the time phase.
        let dp = calc_cyclic(dot(vec4<f32>(wp, 1.0), wave));
        let sway = dir * (h * dp * frac);
        wp = vec3<f32>(wp.x + sway.x, wp.y, wp.z + sway.y);
    }
    // Synthesised normal (`norm = pos - m.translation + (0, 0.75, 0)`).
    out.clip = obj.view_proj * vec4<f32>(wp, 1.0);
    out.uv = v.uv;
    out.normal = safe_normalize(local + vec3<f32>(0.0, 0.75, 0.0));
    out.depth = max(out.clip.w, 0.0);
    out.world_pos = wp;
    out.light = vec2<f32>(inst.hemi, inst.sun);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let base = textureSample(atlas_tex, atlas_sampler, in.uv);
    if (base.a < DETAIL_ALPHA_CUTOFF) {
        discard;
    }
    let hemi = clamp(in.light.x, 0.05, 1.0);
    let sun = in.light.y;
    let l = safe_normalize(env.sun_dir.xyz);
    let n = safe_normalize(in.normal);
    let ndl = max(dot(n, l), 0.0);
    let vis = shadow_visibility(in.world_pos, in.normal, in.depth)
        * cloud_shadow_factor(in.world_pos, l);
    let light = env.ambient.rgb * hemi + env.sun_color.rgb * (env.sun_dir.w * ndl * vis * sun);
    let color = base.rgb * light * DETAIL_LIGHT_FACTOR;
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(in.depth, 0.0)), 0.0, 1.0);
    var fogged = mix(color, env.fog_color.rgb, fog);
    if (env.visual.z > 0.5) {
        let to_p = in.world_pos - obj.cam_pos.xyz;
        fogged = height_fog_mix(color, env, obj.cam_pos.xyz, safe_normalize(to_p), length(to_p));
    }
    return vec4<f32>(finish_color(fogged, env), 1.0);
}
