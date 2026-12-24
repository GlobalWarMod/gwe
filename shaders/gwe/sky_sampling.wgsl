fn sky_rot_y(v: vec3<f32>, ang: f32) -> vec3<f32> {
    let c = cos(ang);
    let s = sin(ang);
    return vec3<f32>(v.x * c + v.z * s, v.y, -v.x * s + v.z * c);
}

// Cube map face selection for the 3x2 atlas (`+X -X +Y -Y +Z -Z` in DDS face
// order, face f at cell (f % 3, f / 3)) with the D3D cube map texel mapping.
fn sky_cube_uv(dir: vec3<f32>) -> vec2<f32> {
    let a = abs(dir);
    var face = 0;
    var uv = vec2<f32>(0.0, 0.0);
    if (a.x >= a.y && a.x >= a.z) {
        if (dir.x >= 0.0) {
            face = 0;
            uv = vec2<f32>(-dir.z, -dir.y) / a.x;
        } else {
            face = 1;
            uv = vec2<f32>(dir.z, -dir.y) / a.x;
        }
    } else if (a.y >= a.z) {
        if (dir.y >= 0.0) {
            face = 2;
            uv = vec2<f32>(dir.x, dir.z) / a.y;
        } else {
            face = 3;
            uv = vec2<f32>(dir.x, -dir.z) / a.y;
        }
    } else {
        if (dir.z >= 0.0) {
            face = 4;
            uv = vec2<f32>(dir.x, -dir.y) / a.z;
        } else {
            face = 5;
            uv = vec2<f32>(-dir.x, -dir.y) / a.z;
        }
    }
    let fuv_raw = uv * 0.5 + vec2<f32>(0.5, 0.5);
    // The faces are packed back to back in a 3x2 atlas without a gutter, so
    // the UV is inset by half a texel of the face cell: bilinear taps at the
    // face border then stay inside the face instead of bleeding the
    // neighbouring face (shimmering seams in the sky and in the water
    // reflections). `sky_tex` is the 3x2 atlas: width / 3 = face texels.
    let face_px = max(f32(textureDimensions(sky_tex).x) / 3.0, 1.0);
    let half_texel = 0.5 / face_px;
    let fuv = clamp(
        fuv_raw,
        vec2<f32>(half_texel, half_texel),
        vec2<f32>(1.0 - half_texel, 1.0 - half_texel),
    );
    let col = f32(face % 3);
    let row = f32(face / 3);
    return vec2<f32>((col + fuv.x) / 3.0, (row + fuv.y) / 2.0);
}

// Cloud layer texel pair: the clouds dome is a unit hemisphere scaled by
// (10, 0.4, 10) around the camera (`xrHemisphereVertices(2)` in X-Ray), so a
// view direction `dir` hits it at `q`; the dome-space horizontal position
// `p = q.xz / 10` drives the two X-Ray scroll layers (`cloudconfig.h`:
// CLOUD_TILE0 0.7 / SPEED0 0.1, CLOUD_TILE1 2.8 / SPEED1 0.05, fixed wind
// directions 45 deg and 67.5 deg).
fn cloud_uv(dir: vec3<f32>, rot: f32, time: f32) -> array<vec2<f32>, 2> {
    let dr = sky_rot_y(dir, -rot);
    let denom = (dr.x * dr.x + dr.z * dr.z) / 100.0 + (dr.y * dr.y) / 0.16;
    let d = dr / sqrt(max(denom, 1e-6));
    let p = vec2<f32>(d.x, d.z) * 0.1;
    let d0 = vec2<f32>(0.70710678, 0.70710678);
    let d1 = vec2<f32>(0.38268343, 0.92387953);
    var out: array<vec2<f32>, 2>;
    out[0] = p * 0.7 + d0 * time * 0.1;
    out[1] = p * 2.8 + d1 * time * 0.05;
    return out;
}

// Dome height of the cloud shell at view direction `dir` (`p.y` of the X-Ray
// hemisphere vertex, `0` at the horizon and `1` at the zenith).
fn cloud_height(dir: vec3<f32>, rot: f32) -> f32 {
    let dr = sky_rot_y(dir, -rot);
    let denom = (dr.x * dr.x + dr.z * dr.z) / 100.0 + (dr.y * dr.y) / 0.16;
    let d = dr / sqrt(max(denom, 1e-6));
    return clamp(d.y / 0.4, 0.0, 1.0);
}
