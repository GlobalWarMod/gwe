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
