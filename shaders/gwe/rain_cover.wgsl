// Height bias avoids self-shadowing on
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

// Blend exposure rather than roof heights. Empty cells contain a sentinel,
// and interpolating it would let rain through the covered side of an edge.
fn rain_neighbor(cell: vec2<i32>, y: f32, bias: f32) -> f32 {
    if (any(cell < vec2<i32>(0)) || any(cell >= vec2<i32>(textureDimensions(rain_cover_texture)))) {
        return 1.0;
    }
    let h = textureLoad(rain_cover_texture, cell, 0).x;
    return 1.0 - smoothstep(bias, 2.0 * bias, h - y);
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
    let exposure = 1.0 - smoothstep(bias, 2.0 * bias, height - world_pos.y);
    if (exposure <= 0.0 || height < -1e19) {
        return exposure;
    }
    // Feather only the open side, over at most 20 cm per axis.
    let uv = (world_pos.xz - rain_cover_grid.xy) * rain_cover_grid.z;
    let cell = vec2<i32>(floor(uv));
    let offset = fract(uv) - vec2<f32>(0.5);
    let step = vec2<i32>(sign(offset));
    let width = min(0.5, 0.20 * rain_cover_grid.z);
    let edge = smoothstep(vec2<f32>(0.5 - width), vec2<f32>(0.5), abs(offset));
    var result = exposure;
    if (edge.x > 0.0) {
        let x = rain_neighbor(cell + vec2<i32>(step.x, 0), world_pos.y, bias);
        result = min(result, mix(exposure, x, edge.x));
    }
    if (edge.y > 0.0) {
        let z = rain_neighbor(cell + vec2<i32>(0, step.y), world_pos.y, bias);
        result = min(result, mix(exposure, z, edge.y));
    }
    return result;
}
