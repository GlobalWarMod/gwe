#if hdr
fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {
    return c;
}
#else
fn finish_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {
    return tonemap_color(c, env);
}
#endif
