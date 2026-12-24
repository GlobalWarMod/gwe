//! Cloud WGSL snippets and their tests (`plans/38-clouds-and-weather.md`
//! §1.1, §1.4, §1.5): the shared `CloudUniform` layout + density math, the
//! sky-pass compositing [`cloud_sky_wgsl`] and the ground shadow
//! [`cloud_shadow_wgsl`] appended to the shared shadow block.

// ---------------------------------------------------------------------------
// WGSL
// ---------------------------------------------------------------------------

/// Shared cloud WGSL: the `CloudUniform` layout, the layer UV / swirl math
/// and the density functions (no bindings — declared by the callers).
pub const CLOUD_COMMON_WGSL: &str = r#"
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
"#;

/// Sky-pass cloud compositing (plan §1.1, §1.4): intersects the view ray with
/// every layer plane, evaluates the noise density + sun-side shading and
/// returns the cloud colour (rgb) + coverage (a) of the whole stack.
/// `uniform_binding` = binding of `clouds: CloudUniform` in group 0; the noise
/// texture / repeat sampler are passed in from the sky shader's own bindings.
pub fn cloud_sky_wgsl(uniform_binding: u32) -> String {
    format!(
        r#"{CLOUD_COMMON_WGSL}
@group(0) @binding({uniform_binding}) var<uniform> clouds: CloudUniform;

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
) -> vec4<f32> {{
    var col = vec3<f32>(0.0, 0.0, 0.0);
    var alpha = 0.0;
    let count = u32(clamp(cl.params.z, 0.0, 3.0));
    let ey = max(dir.y, 0.04);
    let wd = cloud_wind_dir(cl);
    let perp = vec2<f32>(-wd.y, wd.x);
    let sun_q = vec2<f32>(dot(sun.xz, wd), dot(sun.xz, perp));
    for (var i = 0u; i < count; i = i + 1u) {{
        let layer = cl.layers[i];
        // Ray / plane intersection on the virtual layer altitude.
        let alt = max(layer.geom.x, 40.0);
        let t = max(alt - cam.y, alt * 0.25) / ey;
        let pos = cloud_swirl_pos(cl, layer, cam.xz + dir.xz * t);
        let uv = cloud_layer_uv(cl, layer, pos);
        let d = cloud_density(tex, samp, cl, layer, uv);
        if (d > 0.001) {{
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
        }}
    }}
    return vec4<f32>(col / max(alpha, 1e-4), alpha);
}}
"#
    )
}

/// Cloud shadow WGSL appended to the shared shadow block: the cloud
/// `CloudUniform` at `uniform_binding` (+1 = noise texture, +2 = repeat
/// sampler) of `group` and `cloud_shadow_factor(world_pos, sun_dir) -> f32`.
/// Off (`shadow.x == 0`) and at night (`env.sun_dir.w == 0`) the factor is
/// exactly `1.0` and no noise is fetched.
pub fn cloud_shadow_wgsl(group: u32, uniform_binding: u32) -> String {
    format!(
        r#"{CLOUD_COMMON_WGSL}
@group({group}) @binding({uniform_binding}) var<uniform> clouds: CloudUniform;
@group({group}) @binding({tex_binding}) var cloud_noise_tex: texture_2d<f32>;
@group({group}) @binding({samp_binding}) var cloud_noise_sampler: sampler;

// The cloud shadow strength: profile strength scaled by the sun intensity
// (`0` at night → no shadow, no noise fetch).
fn cloud_shadow(strength: f32, sun_intensity: f32) -> f32 {{
    return max(strength, 0.0) * clamp(sun_intensity, 0.0, 1.0);
}}

// Sun visibility of the cloud deck at `world_pos` (`1.0` = full sun):
// projects the point along the sun ray onto the lowest cloud layer and
// returns `1 - strength * smoothstep(lo, hi, density)`.
fn cloud_shadow_factor(world_pos: vec3<f32>, sun_dir: vec3<f32>) -> f32 {{
    let strength = cloud_shadow(clouds.shadow.x, env.sun_dir.w);
    let count = u32(clamp(clouds.params.z, 0.0, 3.0));
    if (strength <= 1e-4 || count == 0u) {{
        return 1.0;
    }}
    let layer = clouds.layers[count - 1u];
    let alt = max(layer.geom.x, 40.0);
    let t = (alt + 30.0 - world_pos.y) / max(sun_dir.y, 0.12);
    let pos = world_pos.xz + sun_dir.xz * max(t, 0.0);
    let uv = cloud_layer_uv(clouds, layer, pos);
    var d = cloud_density_one(cloud_noise_tex, cloud_noise_sampler, clouds, layer, uv);
    if (clouds.shadow.w > 0.5) {{
        // Soft edge (rain / storm): average a second, shifted tap.
        let d2 = cloud_density_one(cloud_noise_tex, cloud_noise_sampler, clouds, layer, uv + vec2<f32>(0.31, 0.17));
        d = 0.5 * (d + d2);
    }}
    let occ = smoothstep(clouds.shadow.y, clouds.shadow.z, d);
    return clamp(1.0 - strength * occ, 0.0, 1.0);
}}
"#,
        tex_binding = uniform_binding + 1,
        samp_binding = uniform_binding + 2,
    )
}

/// The strength used by `cloud_shadow_factor`: the profile strength scaled by
/// the sun intensity (`0` at night → no shadow, no noise fetch).
pub fn cloud_shadow_strength(strength: f32, sun_intensity: f32) -> f32 {
    let s = if strength.is_finite() { strength.max(0.0) } else { 0.0 };
    let i = if sun_intensity.is_finite() {
        sun_intensity.clamp(0.0, 1.0)
    } else {
        0.0
    };
    s * i
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clouds::*;
    use crate::sky::Weather;

    fn naga_validate(name: &str, src: &str) {
        let module = naga::front::wgsl::parse_str(src)
            .unwrap_or_else(|e| panic!("{name}: WGSL parse error:\n{}", e.to_string()));
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        );
        validator
            .validate(&module)
            .unwrap_or_else(|e| panic!("{name}: WGSL validation error:\n{}", e.to_string()));
    }

    fn channel_mean(data: &[u8], c: usize) -> (f32, f32, f32) {
        let mut sum = 0.0f32;
        let mut min = 255.0f32;
        let mut max = 0.0f32;
        let n = (data.len() / 4) as f32;
        for px in data.chunks_exact(4) {
            let v = px[c] as f32;
            sum += v;
            min = min.min(v);
            max = max.max(v);
        }
        (sum / n, min, max)
    }

    #[test]
    fn noise_texture_is_deterministic_and_in_range() {
        let a = cloud_noise_texture();
        let b = cloud_noise_texture();
        assert_eq!(a.len(), 256 * 256 * 4, "256x256 RGBA8 = 256 KB");
        assert_eq!(a, b, "noise generation is deterministic");
        for c in 0..4 {
            let (mean, min, max) = channel_mean(&a, c);
            assert!(
                (60.0..=195.0).contains(&mean),
                "channel {c} mean {mean} out of the expected range"
            );
            assert!(
                max - min > 90.0,
                "channel {c} range {min}..{max} too flat"
            );
        }
    }

    #[test]
    fn noise_tile_wraps_without_a_seam() {
        let a = cloud_noise_texture();
        let n = CLOUD_NOISE_SIZE as usize;
        let px = |x: usize, y: usize, c: usize| a[(y * n + x) * 4 + c] as f32;
        let mut seam_x = 0.0;
        let mut inner_x = 0.0;
        let mut seam_y = 0.0;
        let mut inner_y = 0.0;
        for i in 0..n {
            for c in 0..4 {
                seam_x += (px(0, i, c) - px(n - 1, i, c)).abs();
                inner_x += (px(1, i, c) - px(0, i, c)).abs();
                seam_y += (px(i, 0, c) - px(i, n - 1, c)).abs();
                inner_y += (px(i, n - 1, c) - px(i, n - 2, c)).abs();
            }
        }
        let k = (n * 4) as f32;
        assert!(
            seam_x / k < (inner_x / k) * 2.0 + 1.0,
            "horizontal seam {} vs inner {}",
            seam_x / k,
            inner_x / k
        );
        assert!(
            seam_y / k < (inner_y / k) * 2.0 + 1.0,
            "vertical seam {} vs inner {}",
            seam_y / k,
            inner_y / k
        );
        // Bilinear CPU sampling wraps instead of clamping.
        assert_eq!(noise_sample([0.0, 0.0]), noise_sample([1.0, 1.0]));
        assert_eq!(noise_sample([0.25, 0.5]), noise_sample([1.25, 0.5]));
    }

    #[test]
    fn settings_defaults_match_the_stalker_profile() {
        let s = CloudSettings::default();
        assert!(s.enabled);
        assert_eq!(s.preset, CloudPreset::Stalker);
        assert_eq!(s.density_scale, 1.0);
        assert_eq!(s.opacity_scale, 1.0);
        assert_eq!(s.shadow_strength_scale, 1.0);
        assert_eq!(s.speed_scale, 1.0);
        assert_eq!(s.scale, 1.0);
        assert_eq!(s.min_altitude, None);
        assert_eq!(s.max_layers, None);
        assert_eq!(s.types, None);
        assert_eq!(s.quality, CloudQuality::High);
        assert_eq!(s.horizon_fade, 1.0);
        assert_eq!(s.mode, CloudMode::Auto);
        assert_eq!(s, s.sanitized(), "defaults are already sanitized");
    }

    #[test]
    fn presets_encode_the_documented_rts_and_cinematic_rules() {
        let rts = CloudSettings::preset(CloudPreset::Rts);
        assert_eq!(rts.preset, CloudPreset::Rts);
        assert_eq!(rts.opacity_scale, 0.35);
        assert_eq!(rts.shadow_strength_scale, 0.0);
        assert_eq!(rts.max_layers, Some(1));
        assert_eq!(rts.types, Some(CloudType::Cirrus.bit()));
        assert_eq!(rts.min_altitude, Some(6000.0));
        assert_eq!(rts.quality, CloudQuality::Low);
        assert_eq!(rts.mode, CloudMode::Profile(CloudProfileKind::Cirrus));

        let prof = effective_profile(&CloudProfiles::by_kind(CloudProfileKind::Nimbus), &rts);
        assert_eq!(prof.layers.len(), 1, "RTS keeps ≤ 1 layer");
        assert!(prof.layers[0].kind == CloudType::Cirrus);
        assert!(prof.layers[0].altitude >= 6000.0, "only high layers");
        assert!(
            prof.shadow_strength <= 1e-6,
            "RTS clouds never cast ground shadows"
        );
        assert!(
            coverage_fraction(&prof, &rts) <= 0.15,
            "RTS coverage stays sparse: {}",
            coverage_fraction(&prof, &rts)
        );

        let cine = CloudSettings::preset(CloudPreset::Cinematic);
        assert!(cine.speed_scale < 1.0, "cinematic evolves slower");
        assert_eq!(cine.quality, CloudQuality::High);
        let cth = CloudSettings::preset(CloudPreset::ClearToHigh);
        assert_eq!(
            cth.types,
            Some(CloudType::Cirrus.bit() | CloudType::Altocumulus.bit())
        );
        // Every preset survives sanitizing unchanged.
        for p in [
            CloudPreset::Stalker,
            CloudPreset::Cinematic,
            CloudPreset::Rts,
            CloudPreset::ClearToHigh,
        ] {
            let s = CloudSettings::preset(p);
            assert_eq!(s, s.sanitized(), "preset {} must be sanitized", p.as_str());
            assert_eq!(CloudPreset::parse(p.as_str()), Some(p));
        }
    }

    #[test]
    fn overrides_parse_ltx_text_and_cli_values() {
        let ltx = "[clouds]\n; comment\nenabled = true\npreset = cinematic\ndensity_scale = 0.5\nopacity_scale = 0.4\nshadow_strength_scale = 0.0\nspeed_scale = 0.25\nscale = 1.5\nmin_altitude = 2000\nmax_layers = 2\ntypes = cirrus, cumulus\nquality = low\nhorizon_fade = 0.6\nunknown_key = 7\n";
        let o = CloudOverrides::parse_ltx(ltx).expect("parse ltx");
        assert_eq!(o.enabled, Some(true));
        assert_eq!(o.preset, Some(CloudPreset::Cinematic));
        assert_eq!(o.density_scale, Some(0.5));
        assert_eq!(o.opacity_scale, Some(0.4));
        assert_eq!(o.shadow_strength_scale, Some(0.0));
        assert_eq!(o.speed_scale, Some(0.25));
        assert_eq!(o.scale, Some(1.5));
        assert_eq!(o.min_altitude, Some(2000.0));
        assert_eq!(o.max_layers, Some(2));
        assert_eq!(
            o.types,
            Some(CloudType::Cirrus.bit() | CloudType::Cumulus.bit())
        );
        assert_eq!(o.quality, Some(CloudQuality::Low));
        assert_eq!(o.horizon_fade, Some(0.6));

        let mut cli = CloudOverrides::default();
        cli.set_mode("off").expect("off");
        assert_eq!(cli.mode, Some(CloudMode::Off));
        assert_eq!(cli.enabled, Some(false));
        assert!(CloudOverrides::default().is_empty());
        for (text, kind) in [
            ("cirrus", CloudProfileKind::Cirrus),
            ("cumulus", CloudProfileKind::Cumulus),
            ("stratus", CloudProfileKind::Stratus),
            ("altocumulus", CloudProfileKind::Altocumulus),
            ("nimbus", CloudProfileKind::Nimbus),
            ("storm", CloudProfileKind::Storm),
        ] {
            let mut o = CloudOverrides::default();
            o.set_mode(text).expect("profile mode");
            assert_eq!(o.mode, Some(CloudMode::Profile(kind)));
        }
        let mut leg = CloudOverrides::default();
        leg.set_mode("legacy").unwrap();
        assert_eq!(leg.mode, Some(CloudMode::Legacy));
        let mut rts = CloudOverrides::default();
        rts.set_mode("rts").unwrap();
        assert_eq!(rts.preset, Some(CloudPreset::Rts));
        let mut c = CloudOverrides::default();
        c.set_mode("cinematic").unwrap();
        assert_eq!(c.preset, Some(CloudPreset::Cinematic));
        assert!(CloudOverrides::default().set_mode("nope").is_err());
        assert!(CloudOverrides::parse_ltx("[clouds]\nquality = ultra\n").is_err());
    }

    #[test]
    fn priority_is_code_over_ltx_over_cli_over_auto() {
        let auto = CloudSettings::default();
        let mut cli = CloudOverrides::default();
        cli.density_scale = Some(0.4);
        cli.opacity_scale = Some(0.6);
        let mut ltx = CloudOverrides::default();
        ltx.density_scale = Some(0.8);
        ltx.speed_scale = Some(0.3);

        // auto only
        let r = resolve_clouds(&auto, &CloudOverrides::default(), &CloudOverrides::default(), None);
        assert_eq!(r.density_scale, 1.0);
        // CLI wins over auto
        let r = resolve_clouds(&auto, &cli, &CloudOverrides::default(), None);
        assert_eq!(r.density_scale, 0.4);
        assert_eq!(r.opacity_scale, 0.6);
        // LTX wins over CLI
        let r = resolve_clouds(&auto, &cli, &ltx, None);
        assert_eq!(r.density_scale, 0.8, "LTX overrides the CLI");
        assert_eq!(r.opacity_scale, 0.6, "CLI value kept where LTX is silent");
        assert_eq!(r.speed_scale, 0.3);
        // code wins over everything
        let code = CloudSettings::preset(CloudPreset::Rts);
        let r = resolve_clouds(&auto, &cli, &ltx, Some(&code));
        assert_eq!(r, code.sanitized());
        assert_eq!(r.density_scale, 0.3);
    }

    #[test]
    fn weather_names_map_to_the_profiles_plan_1_3_lists() {
        let w = |name: &str, alpha: f32, rain: f32, tint: [f32; 3]| Weather {
            name: name.to_string(),
            section: "s".to_string(),
            sky_color: [1.0; 3],
            sky_texture: String::new(),
            sky_rotation: 0.0,
            clouds_texture: String::new(),
            clouds_color: tint,
            clouds_alpha: alpha,
            clouds_multiplier: 1.0,
            clouds_rotation: 0.0,
            far_plane: 350.0,
            fog_color: [0.2; 3],
            fog_density: 0.9,
            fog_distance: 350.0,
            sun_color: [0.5, 0.47, 0.415],
            sun_dir: [10.0, 20.0],
            hemi_color: [1.0; 4],
            ambient: [0.07; 3],
            rain_density: rain,
            rain_color: [1.0; 3],
            wind_velocity: 20.0,
            wind_direction: 0.0,
            water_intensity: 1.0,
        };
        let clear = CloudProfiles::for_weather(&w("weather_default_clear", 0.5, 0.0, [0.675; 3]));
        assert_eq!(clear.kind, CloudProfileKind::Clear);
        let c = CloudProfiles::for_weather(&w("weather_default", 1.0, 0.85, [0.333, 0.341, 0.431]));
        assert_eq!(c.kind, CloudProfileKind::Cumulus);
        assert!(
            c.layers.iter().any(|l| l.kind == CloudType::Cumulus)
                && c.layers.iter().any(|l| l.kind == CloudType::Cirrus),
            "weather_default = cumulus + high cirrus"
        );
        let p = CloudProfiles::for_weather(&w("weather_default_pasmurno", 1.0, 0.0, [0.333; 3]));
        assert_eq!(p.kind, CloudProfileKind::Stratus);
        let r = CloudProfiles::for_weather(&w("weather_default_rain", 1.0, 0.85, [0.333; 3]));
        assert_eq!(r.kind, CloudProfileKind::Nimbus);
        let g = CloudProfiles::for_weather(&w("weather_default_groza", 1.0, 1.0, [0.333; 3]));
        assert_eq!(g.kind, CloudProfileKind::Storm);
        assert!(
            g.layers.iter().any(|l| l.kind == CloudType::Cyclone && l.swirl > 0.0),
            "groza = nimbus + cyclone swirl"
        );
        // Unknown names fall back to the weather attributes.
        assert_eq!(
            CloudProfiles::for_weather(&w("weather_custom", 0.9, 0.8, [0.4; 3])).kind,
            CloudProfileKind::Nimbus
        );
        assert_eq!(
            CloudProfiles::for_weather(&w("weather_custom", 0.9, 0.0, [0.4; 3])).kind,
            CloudProfileKind::Stratus
        );
        assert_eq!(
            CloudProfiles::for_weather(&w("weather_custom", 0.6, 0.0, [0.4; 3])).kind,
            CloudProfileKind::Altocumulus
        );
        assert_eq!(
            CloudProfiles::for_weather(&w("weather_custom", 0.1, 0.0, [0.4; 3])).kind,
            CloudProfileKind::Clear
        );
        // The weather tint dims the layer colours but never blacks them out.
        assert!(c.tint[0] >= 0.7 && c.tint[0] <= 1.15);
        let sunny = CloudProfiles::for_weather(&w("weather_default_clear", 0.5, 0.0, [0.675; 3]));
        assert_eq!(sunny.tint, [1.0, 1.0, 1.0], "the reference tint is neutral");
    }

    #[test]
    fn real_weather_files_map_to_sane_profiles() {
        let dir = std::path::Path::new(r"D:\Games\GlobalWarRust\gamedata\configs\weathers");
        if !dir.is_dir() {
            eprintln!("skipping: test root {} is missing", dir.display());
            return;
        }
        let mut checked = 0;
        for entry in std::fs::read_dir(dir).expect("read weathers dir") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("ltx") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let text = std::fs::read_to_string(&path).expect("read weather file");
            let Some(w) = Weather::parse(stem, &text) else {
                continue;
            };
            let p = CloudProfiles::for_weather(&w);
            let s = CloudSettings::default();
            let frac = coverage_fraction(&p, &s);
            assert!(
                (0.0..=1.0).contains(&frac),
                "{stem}: coverage {frac} out of range"
            );
            assert!(!p.layers.is_empty(), "{stem}: profile has no layers");
            assert!(
                p.layers.len() <= CLOUD_LAYERS_MAX,
                "{stem}: too many layers"
            );
            assert!(p.layers.iter().all(|l| l.altitude >= 900.0), "{stem}: layer too low");
            assert!(
                p.shadow_strength >= 0.0 && p.shadow_strength < 0.5,
                "{stem}: shadow strength {} out of range",
                p.shadow_strength
            );
            // Layers arrive sorted high → low.
            for pair in p.layers.windows(2) {
                assert!(pair[0].altitude >= pair[1].altitude, "{stem}: layer order");
            }
            // A forced profile ignores the weather name.
            let mut forced = CloudSettings::default();
            forced.mode = CloudMode::Profile(CloudProfileKind::Cirrus);
            let e = effective_profile(&p, &forced);
            assert_eq!(e.kind, CloudProfileKind::Cirrus);
            checked += 1;
        }
        assert!(checked >= 5, "expected the STALKER weathers, checked {checked}");
        eprintln!("checked {checked} weather files");
    }

    #[test]
    fn coverage_and_shadow_follow_the_profile_ordering() {
        let s = CloudSettings::default();
        let w = CloudWeather::from_weather(20.0, 0.0);
        let frac = |k: CloudProfileKind| coverage_fraction(&CloudProfiles::by_kind(k), &s);
        let clear = frac(CloudProfileKind::Clear);
        let cirrus = frac(CloudProfileKind::Cirrus);
        let cumulus = frac(CloudProfileKind::Cumulus);
        let stratus = frac(CloudProfileKind::Stratus);
        let nimbus = frac(CloudProfileKind::Nimbus);
        let storm = frac(CloudProfileKind::Storm);
        assert!(clear < cirrus, "clear {clear} < cirrus {cirrus}");
        assert!(cirrus < cumulus, "cirrus {cirrus} < cumulus {cumulus}");
        assert!(cumulus < stratus, "cumulus {cumulus} < stratus {stratus}");
        assert!(stratus < nimbus, "stratus {stratus} < nimbus {nimbus}");
        assert!(nimbus <= storm + 1e-6, "nimbus {nimbus} <= storm {storm}");
        assert!(frac(CloudProfileKind::Altocumulus) > clear);
        assert!(frac(CloudProfileKind::Altocumulus) < stratus);
        assert!(clear <= 0.15, "clear stays nearly empty");

        // Sampling the CPU reference over a grid matches the ordering.
        let mean_cov = |k: CloudProfileKind| {
            let p = CloudProfiles::by_kind(k);
            let mut sum = 0.0;
            let mut n = 0;
            for i in 0..24 {
                for j in 0..24 {
                    sum += cloud_coverage([i as f32 * 900.0, j as f32 * 900.0], 12.0, &p, &s, w);
                    n += 1;
                }
            }
            sum / n as f32
        };
        let m_clear = mean_cov(CloudProfileKind::Clear);
        let m_cumulus = mean_cov(CloudProfileKind::Cumulus);
        let m_stratus = mean_cov(CloudProfileKind::Stratus);
        let m_nimbus = mean_cov(CloudProfileKind::Nimbus);
        assert!(
            m_clear < m_cumulus && m_cumulus < m_stratus && m_stratus <= m_nimbus + 0.05,
            "mean density ordering: clear {m_clear}, cumulus {m_cumulus}, stratus {m_stratus}, nimbus {m_nimbus}"
        );
        assert!(
            m_nimbus > 0.8,
            "nimbus is a solid deck, mean density {m_nimbus}"
        );
        assert!(m_clear < 0.15, "clear has almost no sampling: {m_clear}");
    }

    #[test]
    fn shadow_multiplier_is_bounded_and_weaker_in_rain_or_at_night() {
        let s = CloudSettings::default();
        let w = CloudWeather::from_weather(20.0, 0.0);
        let sun = [0.44, 0.83, 0.34];
        let sunny = CloudProfiles::by_kind(CloudProfileKind::Cumulus);
        let nimbus = CloudProfiles::by_kind(CloudProfileKind::Nimbus);
        let storm = CloudProfiles::by_kind(CloudProfileKind::Storm);

        // Night (`sun_intensity == 0`): no cloud shadows at all.
        for x in 0..8 {
            for y in 0..8 {
                let m = cloud_shadow_multiplier(
                    [x as f32 * 700.0, y as f32 * 700.0],
                    3.0,
                    &sunny,
                    &s,
                    w,
                    sun,
                    0.0,
                );
                assert_eq!(m, 1.0, "no cloud shadow at night");
            }
        }
        assert_eq!(cloud_shadow_strength(0.45, 0.0), 0.0);

        // Values always stay in 0..=1 and cumulus does cast shadows.
        let mut darkest_sunny = 1.0f32;
        let mut darkest_rain = 1.0f32;
        let mut darkest_storm = 1.0f32;
        for x in 0..32 {
            for y in 0..32 {
                let xz = [x as f32 * 500.0, y as f32 * 500.0];
                for (p, acc) in [
                    (&sunny, &mut darkest_sunny),
                    (&nimbus, &mut darkest_rain),
                    (&storm, &mut darkest_storm),
                ] {
                    let m = cloud_shadow_multiplier(xz, 5.0, p, &s, w, sun, 0.7);
                    assert!((0.0..=1.0).contains(&m), "shadow multiplier {m} out of 0..1");
                    *acc = acc.min(m);
                }
            }
        }
        assert!(darkest_sunny < 0.75, "cumulus shadows the ground: {darkest_sunny}");
        assert!(
            darkest_rain > darkest_sunny,
            "rain shadows are weaker: rain {darkest_rain} vs sun {darkest_sunny}"
        );
        assert!(
            darkest_storm > darkest_sunny,
            "storm shadows are weaker: storm {darkest_storm} vs sun {darkest_sunny}"
        );
        assert!(nimbus.shadow_soft > sunny.shadow_soft, "rain edges are softer");
        // `shadow_strength_scale = 0` (RTS) removes the shadows entirely.
        let mut no_shadow = s;
        no_shadow.shadow_strength_scale = 0.0;
        for x in 0..8 {
            for y in 0..8 {
                assert_eq!(
                    cloud_shadow_multiplier(
                        [x as f32 * 300.0, y as f32 * 300.0],
                        1.0,
                        &sunny,
                        &no_shadow,
                        w,
                        sun,
                        1.0
                    ),
                    1.0
                );
            }
        }
    }

    #[test]
    fn uniform_packing_matches_the_layout_and_modes() {
        let s = CloudSettings::default();
        let p = CloudProfiles::by_kind(CloudProfileKind::Cumulus);
        let w = CloudWeather::from_weather(20.0, 0.0);
        let u = pack_cloud_uniform(&s, &p, w, 12.5);
        assert_eq!(u.len(), CLOUD_UNIFORM_FLOATS);
        assert_eq!(CLOUD_UNIFORM_BYTES, 224);
        assert_eq!(u[0], 1.0, "procedural mode");
        assert_eq!(u[1], 1.0, "high quality");
        assert_eq!(u[2] as usize, p.layers.len());
        assert_eq!(u[3], 1.0, "horizon fade");
        assert!((u[11] - 12.5).abs() < 1e-6, "time");
        assert!(u[20] > u[32], "layers sorted by altitude descending");
        assert_eq!(u[20], p.layers[0].altitude, "highest layer first");
        assert_eq!(u[21], p.layers[0].scale);
        assert_eq!(u[31], p.layers[0].channel);
        assert!(u[16] > 0.0, "cumulus shadow strength");
        // Off: no layers, no shadow.
        let mut off = s;
        off.mode = CloudMode::Off;
        off.enabled = false;
        let u = pack_cloud_uniform(&off, &p, w, 0.0);
        assert_eq!(u[0], 0.0);
        assert_eq!(u[2], 0.0);
        assert_eq!(u[16], 0.0);
        // Legacy: the old texture path, no procedural layers / shadows.
        let mut leg = s;
        leg.mode = CloudMode::Legacy;
        let u = pack_cloud_uniform(&leg, &p, w, 0.0);
        assert_eq!(u[0], CLOUD_MODE_LEGACY);
        assert_eq!(u[2], 0.0);
        assert_eq!(u[16], 0.0);
        // RTS: one layer, zero shadow strength.
        let rts = CloudSettings::preset(CloudPreset::Rts);
        let rp = effective_profile(&p, &rts);
        let u = pack_cloud_uniform(&rts, &rp, w, 0.0);
        assert_eq!(u[2], 1.0);
        assert_eq!(u[16], 0.0);
        assert_eq!(u[1], 0.0, "low quality flag");
        assert!(u[21] >= 6000.0, "RTS layer is a high cirrus deck");
        // speed_scale multiplies the wind speed.
        let mut fast = s;
        fast.speed_scale = 2.0;
        let uf = pack_cloud_uniform(&fast, &p, w, 0.0);
        assert!((uf[10] - 2.0 * w.wind_speed).abs() < 1e-4);
    }

    #[test]
    fn effective_profile_applies_the_settings_filters() {
        let nimbus = CloudProfiles::by_kind(CloudProfileKind::Nimbus);
        let s = CloudSettings::default();
        let e = effective_profile(&nimbus, &s);
        assert_eq!(e.layers.len(), 2, "high quality keeps both nimbus layers");
        let mut low = s;
        low.quality = CloudQuality::Low;
        assert_eq!(effective_profile(&nimbus, &low).layers.len(), 2);
        let mut one = s;
        one.max_layers = Some(1);
        assert_eq!(effective_profile(&nimbus, &one).layers.len(), 1);
        let mut high_only = s;
        high_only.min_altitude = Some(2000.0);
        let e = effective_profile(&nimbus, &high_only);
        assert_eq!(e.layers.len(), 1);
        assert!(e.layers[0].altitude >= 2000.0);
        let mut types = s;
        types.types = Some(CloudType::Cumulus.bit());
        assert!(effective_profile(&nimbus, &types).layers.is_empty());
        assert_eq!(effective_profile(&nimbus, &types).shadow_strength, 0.0);
        let mut off = s;
        off.mode = CloudMode::Off;
        assert!(effective_profile(&nimbus, &off).layers.is_empty());
        let mut leg = s;
        leg.mode = CloudMode::Legacy;
        assert!(effective_profile(&nimbus, &leg).layers.is_empty());
        // Shadow scales: 0 removes them, storm profiles are weaker than
        // sunny cumulus.
        let mut zero = s;
        zero.shadow_strength_scale = 0.0;
        assert_eq!(
            effective_profile(&CloudProfiles::by_kind(CloudProfileKind::Cumulus), &zero)
                .shadow_strength,
            0.0
        );
        let cs = effective_profile(&CloudProfiles::by_kind(CloudProfileKind::Cumulus), &s);
        let st = effective_profile(&CloudProfiles::by_kind(CloudProfileKind::Storm), &s);
        let nh = effective_profile(&CloudProfiles::by_kind(CloudProfileKind::Nimbus), &s);
        assert!(cs.shadow_strength > nh.shadow_strength);
        assert!(cs.shadow_strength > st.shadow_strength);
    }

    #[test]
    fn cloud_wgsl_validates_with_naga() {
        let sky = cloud_sky_wgsl(6);
        assert!(sky.contains("@group(0) @binding(6) var<uniform> clouds: CloudUniform;"));
        assert!(sky.contains("fn cloud_sky("));
        assert!(sky.contains("struct CloudUniform {"));
        // The snippet alone is not a complete shader: wrap the sky function in
        // a minimal fragment entry point so naga validates the whole module.
        let deferred = format!(
            "{sky}\n@group(0) @binding(4) var clouds_tex: texture_2d<f32>;\n@group(0) @binding(5) var clouds_sampler: sampler;\n@fragment\nfn fs(@location(0) dir: vec3<f32>) -> @location(0) vec4<f32> {{\n    let c = cloud_sky(dir, vec3<f32>(0.0, 1.0, 0.0), clouds, clouds_tex, clouds_sampler, vec3<f32>(1.0, 1.0, 1.0), 0.7, vec3<f32>(0.3, 0.3, 0.3), vec3<f32>(0.0, 2.0, 0.0));\n    return c;\n}}\n"
        );
        naga_validate("cloud_sky", &deferred);
    }

    #[test]
    fn cloud_shadow_wgsl_validates_with_naga_for_both_groups() {
        for group in [1u32, 2u32] {
            let snippet = cloud_shadow_wgsl(group, 5);
            assert!(snippet
                .contains(&format!("@group({group}) @binding(5) var<uniform> clouds: CloudUniform;")));
            assert!(snippet.contains(&format!(
                "@group({group}) @binding(6) var cloud_noise_tex: texture_2d<f32>;"
            )));
            assert!(snippet.contains(&format!(
                "@group({group}) @binding(7) var cloud_noise_sampler: sampler;"
            )));
            assert!(snippet.contains("fn cloud_shadow_factor("));
            let src = format!(
                "struct Env {{ sun_dir: vec4<f32> }}\n@group(0) @binding(0) var<uniform> env: Env;\n{snippet}\n@fragment\nfn fs(@location(0) wp: vec3<f32>) -> @location(0) vec4<f32> {{\n    let f = cloud_shadow_factor(wp, vec3<f32>(0.4, 0.8, 0.3));\n    return vec4<f32>(f, f, f, 1.0);\n}}\n"
            );
            naga_validate(&format!("cloud_shadow_g{group}"), &src);
        }
    }

    #[test]
    fn assembled_shaders_call_the_cloud_hooks_and_validate() {
        // Sky pass: the procedural cloud stack is composited over the sky
        // (`cloud_sky`); the shared shadow block exposes `cloud_shadow_factor`.
        let sky = crate::shaders::sky_wgsl(true);
        assert!(sky.contains("fn cloud_sky("), "sky shader missing the cloud stack");
        assert!(sky.contains("color = mix(color, ccloud.rgb, ccloud.a);"));
        assert!(sky.contains("@group(0) @binding(6) var<uniform> clouds: CloudUniform;"));
        let world = crate::shaders::world_wgsl_for(true);
        assert!(
            world.contains("cloud_shadow_factor(in.world_pos, l)"),
            "world shader lacks the cloud shadow"
        );
        assert!(world.contains("@group(2) @binding(5) var<uniform> clouds: CloudUniform;"));
        let lighting = crate::shaders::lighting_wgsl(true);
        assert!(lighting.contains("let cloud_vis = cloud_shadow_factor(world_pos, l);"));
        assert!(lighting.contains("@group(1) @binding(6) var cloud_noise_tex: texture_2d<f32>;"));
        naga_validate("sky_with_clouds", &sky);
        naga_validate("world_with_clouds", &world);
        naga_validate("lighting_with_clouds", &lighting);
    }
}
