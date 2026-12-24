#include "clouds_common.wgsl"
@group({{group}}) @binding({{cloud_binding}}) var<uniform> clouds: CloudUniform;
@group({{group}}) @binding({{cloud_tex_binding}}) var cloud_noise_tex: texture_2d<f32>;
@group({{group}}) @binding({{cloud_samp_binding}}) var cloud_noise_sampler: sampler;

// The cloud shadow strength: profile strength scaled by the sun intensity
// (`0` at night → no shadow, no noise fetch).
fn cloud_shadow(strength: f32, sun_intensity: f32) -> f32 {
    return max(strength, 0.0) * clamp(sun_intensity, 0.0, 1.0);
}

// Sun visibility of the cloud deck at `world_pos` (`1.0` = full sun):
// projects the point along the sun ray onto the lowest cloud layer and
// returns `1 - strength * smoothstep(lo, hi, density)`.
fn cloud_shadow_factor(world_pos: vec3<f32>, sun_dir: vec3<f32>) -> f32 {
    let strength = cloud_shadow(clouds.shadow.x, env.sun_dir.w);
    let count = u32(clamp(clouds.params.z, 0.0, 3.0));
    if (strength <= 1e-4 || count == 0u) {
        return 1.0;
    }
    let layer = clouds.layers[count - 1u];
    let alt = max(layer.geom.x, 40.0);
    let t = (alt + 30.0 - world_pos.y) / max(sun_dir.y, 0.12);
    let pos = world_pos.xz + sun_dir.xz * max(t, 0.0);
    let uv = cloud_layer_uv(clouds, layer, pos);
    var d = cloud_density_one(cloud_noise_tex, cloud_noise_sampler, clouds, layer, uv);
    if (clouds.shadow.w > 0.5) {
        // Soft edge (rain / storm): average a second, shifted tap.
        let d2 = cloud_density_one(cloud_noise_tex, cloud_noise_sampler, clouds, layer, uv + vec2<f32>(0.31, 0.17));
        d = 0.5 * (d + d2);
    }
    let occ = smoothstep(clouds.shadow.y, clouds.shadow.z, d);
    return clamp(1.0 - strength * occ, 0.0, 1.0);
}
