struct EnvironmentUniform {
    sun_dir: vec4<f32>,
    sun_color: vec4<f32>,
    ambient: vec4<f32>,
    fog_color: vec4<f32>,
};

fn safe_normalize(v: vec3<f32>) -> vec3<f32> {
    let len = length(v);
    return select(vec3<f32>(0.0, 1.0, 0.0), v / max(len, 1e-6), len > 1e-6);
}

fn tonemap_color(c: vec3<f32>, env: EnvironmentUniform) -> vec3<f32> {
    let exposure = select(1.0, env.sun_color.w, env.sun_color.w > 0.0);
    let mode = env.ambient.w;
    if (mode < 0.5) {
        // Identity path when exposure == 1.0 (multiplying by 1.0 is exact).
        return c * exposure;
    }
    let x = max(c, vec3<f32>(0.0, 0.0, 0.0)) * exposure;
    if (mode < 1.5) {
        return clamp(x / (vec3<f32>(1.0, 1.0, 1.0) + x), vec3<f32>(0.0, 0.0, 0.0), vec3<f32>(1.0, 1.0, 1.0));
    }
    if (mode > 2.5) {
        // X-Ray `tonemap()` (`common_functions.h`): white intensity 1.7
        // (1.7 * 1.7 = 2.89), `rgb * (1 + rgb / 2.89) / (rgb + 1)`.
        return clamp(x * (vec3<f32>(1.0, 1.0, 1.0) + x / vec3<f32>(2.89, 2.89, 2.89)) / (x + vec3<f32>(1.0, 1.0, 1.0)), vec3<f32>(0.0, 0.0, 0.0), vec3<f32>(1.0, 1.0, 1.0));
    }
    let a = 2.51;
    let b = 0.03;
    let cc = 2.43;
    let d = 0.59;
    let e = 0.14;
    let mapped = (x * (a * x + vec3<f32>(b, b, b)))
        / (x * (cc * x + vec3<f32>(d, d, d)) + vec3<f32>(e, e, e));
    return clamp(mapped, vec3<f32>(0.0, 0.0, 0.0), vec3<f32>(1.0, 1.0, 1.0));
}

fn shade_surface(albedo: vec3<f32>, normal: vec3<f32>, depth: f32, env: EnvironmentUniform, shadow_vis: f32) -> vec3<f32> {
    let n = safe_normalize(normal);
    let l = safe_normalize(env.sun_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    let light = env.ambient.rgb + env.sun_color.rgb * (env.sun_dir.w * ndl * shadow_vis);
    let lit = albedo * light;
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(depth, 0.0)), 0.0, 1.0);
    return finish_color(mix(lit, env.fog_color.rgb, fog), env);
}
