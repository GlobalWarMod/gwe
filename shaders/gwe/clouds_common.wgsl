struct CloudLayer {
    geom: vec4<f32>,
    dens: vec4<f32>,
    col: vec4<f32>,
};
struct CloudUniform {
    params: vec4<f32>,
    shape: vec4<f32>,
    wind: vec4<f32>,
    tint: vec4<f32>,
    shadow: vec4<f32>,
    layers: array<CloudLayer, 3>,
};

fn cloud_wind_dir(cl: CloudUniform) -> vec2<f32> {
    let len = length(cl.wind.xy);
    return select(vec2<f32>(1.0, 0.0), cl.wind.xy / max(len, 1e-5), len > 1e-5);
}

// World-projected, wind-drifted, wind-stretched layer UV (tile units). The
// drift is subtracted in world metres, so a lower layer (bigger `geom.w`)
// scrolls visibly faster than a high one.
fn cloud_layer_uv(cl: CloudUniform, layer: CloudLayer, pos: vec2<f32>) -> vec2<f32> {
    let wd = cloud_wind_dir(cl);
    let perp = vec2<f32>(-wd.y, wd.x);
    let sc = max(layer.geom.y * max(cl.shape.x, 0.05), 1.0);
    let drift = wd * (cl.wind.z * cl.wind.w * layer.geom.w);
    let q = (pos - drift) / sc;
    let local = vec2<f32>(dot(q, wd), dot(q, perp));
    return vec2<f32>(local.x / max(layer.geom.z, 1.0), local.y);
}

// Cyclone swirl: rotates the sample position around a slowly drifting centre.
fn cloud_swirl_pos(cl: CloudUniform, layer: CloudLayer, pos: vec2<f32>) -> vec2<f32> {
    let s = layer.dens.w;
    if (s <= 0.001) {
        return pos;
    }
    let sc = max(layer.geom.y * max(cl.shape.x, 0.05), 1.0);
    let centre = cloud_wind_dir(cl) * (cl.wind.z * cl.wind.w * 0.35);
    let d = (pos - centre) / sc;
    let ang = s * 1.7 / (length(d) + 0.35);
    let c = cos(ang);
    let sn = sin(ang);
    let rot = vec2<f32>(d.x * c - d.y * sn, d.x * sn + d.y * c);
    return centre + rot * sc;
}

// Noise channel of a tap: `col.w` = 0 smooth FBM (G), 1 puffy domes (R),
// 2 ridged cirrus (A).
fn cloud_channel(v: vec4<f32>, ch: f32) -> f32 {
    var d = v.g;
    if (ch > 0.5) {
        d = select(d, v.r, ch < 1.5);
        d = select(d, v.a, ch > 1.5);
    }
    return d;
}

// Second octave UV: own tile + a slow perpendicular drift (shape evolution).
fn cloud_octave_uv(cl: CloudUniform, uv: vec2<f32>) -> vec2<f32> {
    let wd = cloud_wind_dir(cl);
    let perp = vec2<f32>(-wd.y, wd.x);
    return uv * 2.17 + perp * (cl.wind.w * 0.021) + vec2<f32>(0.37, 0.61);
}

fn cloud_threshold(cl: CloudUniform, layer: CloudLayer, d: f32) -> f32 {
    let cov = clamp(layer.dens.x * max(cl.shape.y, 0.0), 0.0, 1.0);
    let thr = 1.0 - cov;
    let sharp = max(layer.dens.z, 0.02);
    return smoothstep(thr - sharp, thr + sharp, d);
}

// One-tap density (cloud shadow: 1 fetch per pixel).
fn cloud_density_one(tex: texture_2d<f32>, samp: sampler, cl: CloudUniform, layer: CloudLayer, uv: vec2<f32>) -> f32 {
    let v0 = textureSampleLevel(tex, samp, uv, 0.0);
    return cloud_threshold(cl, layer, cloud_channel(v0, layer.col.w));
}

// Sky density: 1 octave at `low` quality, 2 octaves at `high`.
fn cloud_density(tex: texture_2d<f32>, samp: sampler, cl: CloudUniform, layer: CloudLayer, uv: vec2<f32>) -> f32 {
    let v0 = textureSampleLevel(tex, samp, uv, 0.0);
    var d = cloud_channel(v0, layer.col.w);
    if (cl.params.y > 0.5) {
        let v1 = textureSampleLevel(tex, samp, cloud_octave_uv(cl, uv), 0.0);
        d = mix(d, cloud_channel(v1, layer.col.w), 0.42);
    }
    return cloud_threshold(cl, layer, d);
}
