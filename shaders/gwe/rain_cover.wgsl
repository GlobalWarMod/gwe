// A single height lookup per wet fragment; the bias avoids self-shadowing on
// sloped roofs. Lower floors and upwards-facing bridge surfaces are distinct.
@group(1) @binding(9) var rain_cover_texture: texture_2d<f32>;
@group(1) @binding(10) var<uniform> rain_cover_grid: vec4<f32>;

fn rain_roof_height(world_pos: vec3<f32>) -> f32 {
    if (rain_cover_grid.z == 0.0) {
        return -1e20;
    }
    let cell = floor((world_pos.xz - rain_cover_grid.xy) * rain_cover_grid.z);
    if (any(cell < vec2<f32>(0.0)) || any(cell >= vec2<f32>(textureDimensions(rain_cover_texture)))) {
        return -1e20;
    }
    return textureLoad(rain_cover_texture, vec2<i32>(cell), 0).x;
}

fn rain_exposure(world_pos: vec3<f32>, surface_up: f32) -> f32 {
    if (rain_cover_grid.z == 0.0) {
        return 1.0;
    }
    if (surface_up < -0.5) {
        return 0.0;
    }
    let height = rain_roof_height(world_pos);
    let bias = rain_cover_grid.w;
    return 1.0 - smoothstep(bias, 2.0 * bias, height - world_pos.y);
}
