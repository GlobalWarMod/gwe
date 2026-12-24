#include "clouds_common.wgsl"
@group({{group}}) @binding({{cloud_binding}}) var<uniform> clouds: CloudUniform;

fn cloud_sky(
    dir: vec3<f32>,
    sun: vec3<f32>,
    cl: CloudUniform,
    tex: texture_2d<f32>,
    samp: sampler,
    sun_color: vec3<f32>,
    sun_intensity: f32,
    ambient: vec3<f32>,
    cam: vec3<f32>,
) -> vec4<f32> {
    var col = vec3<f32>(0.0, 0.0, 0.0);
    var alpha = 0.0;
    let count = u32(clamp(cl.params.z, 0.0, 3.0));
    let ey = max(dir.y, 0.04);
    let wd = cloud_wind_dir(cl);
    let perp = vec2<f32>(-wd.y, wd.x);
    let sun_q = vec2<f32>(dot(sun.xz, wd), dot(sun.xz, perp));
    for (var i = 0u; i < count; i = i + 1u) {
        let layer = cl.layers[i];
        // Ray / plane intersection on the virtual layer altitude.
        let alt = max(layer.geom.x, 40.0);
        let t = max(alt - cam.y, alt * 0.25) / ey;
        let pos = cloud_swirl_pos(cl, layer, cam.xz + dir.xz * t);
        let uv = cloud_layer_uv(cl, layer, pos);
        let d = cloud_density(tex, samp, cl, layer, uv);
        if (d > 0.001) {
            // Sun-side tap: `d > d_sun` = the texel sits on the rim facing
            // the sun (lit edge), `<` = the shaded body of the cloud.
            let sun_uv = uv + vec2<f32>(sun_q.x / max(layer.geom.z, 1.0), sun_q.y)
                * (0.13 / max(cl.shape.x, 0.05));
            let v_sun = textureSampleLevel(tex, samp, sun_uv, 0.0);
            let d_sun = cloud_channel(v_sun, layer.col.w);
            let shade = clamp((d - d_sun) * 3.2 + 0.55, 0.0, 1.0);
            let tint = layer.col.rgb * cl.tint.rgb;
            let sun_lit = sun_color * (sun_intensity * (0.30 + 0.70 * shade));
            let amb = ambient * (0.75 + 0.25 * shade);
            var c = tint * (amb + sun_lit);
            // Storm / nimbus darkening: bases darker, rims stay visible.
            c = c * (1.0 - 0.5 * cl.tint.w * (1.0 - 0.45 * shade));
            // Silver lining when looking towards the sun.
            let cs = max(dot(dir, sun), 0.0);
            c = c + sun_color * (pow(cs, 6.0) * 0.45 * sun_intensity * shade);
            // Dissolve into the horizon haze.
            let hfade = mix(1.0, smoothstep(0.0, 0.20, dir.y), clamp(cl.params.w, 0.0, 1.0));
            let a = clamp(d * layer.dens.y * cl.shape.z * hfade, 0.0, 1.0);
            col = col + c * (a * (1.0 - alpha));
            alpha = alpha + a * (1.0 - alpha);
        }
    }
    return vec4<f32>(col / max(alpha, 1e-4), alpha);
}
