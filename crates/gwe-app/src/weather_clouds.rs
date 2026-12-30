//! Cross-fade effective weather decks within the existing per-view layer budget.
use gwe_render::{
    CloudLayer, CloudProfile, CloudProfileKind, CloudSettings, CloudType, CLOUD_LAYERS_MAX,
};

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn tint(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    std::array::from_fn(|i| mix(a[i], b[i], t))
}

fn interpolate(a: CloudLayer, b: CloudLayer, t: f32) -> CloudLayer {
    CloudLayer {
        kind: if t < 0.5 { a.kind } else { b.kind },
        channel: a.channel,
        altitude: mix(a.altitude, b.altitude, t),
        scale: mix(a.scale, b.scale, t),
        stretch: mix(a.stretch, b.stretch, t),
        speed: mix(a.speed, b.speed, t),
        coverage: mix(a.coverage, b.coverage, t),
        opacity: mix(a.opacity, b.opacity, t),
        sharpness: mix(a.sharpness, b.sharpness, t),
        swirl: mix(a.swirl, b.swirl, t),
        tint: tint(a.tint, b.tint, t),
    }
}

fn compatible(a: CloudLayer, b: CloudLayer) -> bool {
    // Rain and thunder use the same noise field for each altitude band.
    let rain = |k| matches!(k, CloudType::Nimbus | CloudType::Cyclone);
    a.channel == b.channel && (a.kind == b.kind || rain(a.kind) && rain(b.kind))
}

/// Both endpoints have already passed type, altitude, quality and shadow filters.
/// The weather machine supplies a smoothstep ramp. Do not ease it a second time.
pub(super) fn blend(
    mut from: CloudProfile,
    mut to: CloudProfile,
    t: f32,
    settings: CloudSettings,
) -> CloudProfile {
    if !t.is_finite() || t <= 0.0 {
        return from;
    }
    if t >= 1.0 {
        return to;
    }
    let cap = settings
        .quality
        .max_layers()
        .min(settings.max_layers.map_or(CLOUD_LAYERS_MAX, usize::from));
    let mut unmatched = [false; CLOUD_LAYERS_MAX];
    for (i, layer) in from.layers.iter_mut().enumerate() {
        if let Some(j) = to.layers.iter().position(|&b| compatible(*layer, b)) {
            *layer = interpolate(*layer, to.layers.remove(j), t);
        } else {
            unmatched[i] = true;
        }
    }
    // Preserve each noise channel and its world-space phase. If the combined
    // decks don't fit, only the overflowing slots change type at zero weight.
    let mut overflow = (from.layers.len() + to.layers.len()).saturating_sub(cap);
    for (i, layer) in from.layers.iter_mut().enumerate() {
        if !unmatched[i] {
            continue;
        }
        if overflow > 0 {
            let incoming = to.layers.pop().unwrap();
            overflow -= 1;
            if t > 0.5 {
                *layer = incoming;
            }
            layer.opacity *= (2.0 * t - 1.0).abs();
        } else {
            layer.opacity *= 1.0 - t;
        }
    }
    from.layers.extend(to.layers.into_iter().map(|mut l| {
        l.opacity *= t;
        l
    }));
    from.layers
        .sort_unstable_by(|a, b| b.altitude.total_cmp(&a.altitude));
    // Keep the clear deck's cell scale and history key for its whole lifetime.
    if to.kind == CloudProfileKind::Clear {
        from.kind = to.kind;
    }
    from.tint = tint(from.tint, to.tint, t);
    from.shadow_strength = mix(from.shadow_strength, to.shadow_strength, t);
    from.shadow_lo = mix(from.shadow_lo, to.shadow_lo, t);
    from.shadow_hi = mix(from.shadow_hi, to.shadow_hi, t);
    from.shadow_soft = mix(from.shadow_soft, to.shadow_soft, t);
    from.storm = mix(from.storm, to.storm, t);
    from
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_render::{effective_profile, CloudProfiles, CloudQuality};
    use CloudProfileKind::*;

    #[test]
    fn cloud_weather_endpoints_filters_and_caps() {
        for cap in 0..=3 {
            let settings = CloudSettings {
                max_layers: Some(cap),
                quality: CloudQuality::High,
                ..Default::default()
            };
            let profile = |k| effective_profile(&CloudProfiles::by_kind(k), &settings);
            let kinds = [Clear, Stratus, Nimbus, Storm, Cumulus, Altocumulus, Mixed];
            for a in kinds {
                for b in kinds {
                    let sample = |t| blend(profile(a), profile(b), t, settings);
                    assert_eq!(sample(0.), profile(a));
                    assert_eq!(sample(1.), profile(b));
                    assert_eq!(sample(f32::NAN), profile(a));
                    for step in 1..30 {
                        let p = sample(step as f32 / 30.);
                        assert!(p.layers.len() <= cap as usize);
                        assert!(p.layers.windows(2).all(|l| l[0].altitude >= l[1].altitude));
                        assert!(p.layers.iter().all(|l| (0.0..=1.0).contains(&l.opacity)));
                    }
                }
            }
        }
    }

    #[test]
    fn cloud_weather_distinct_noise_fields_fade_without_moving_their_centers() {
        let s = CloudSettings {
            quality: CloudQuality::High,
            ..Default::default()
        };
        let profile = |k| effective_profile(&CloudProfiles::by_kind(k), &s);
        let a = profile(Clear);
        let b = profile(Nimbus);
        let p = blend(a.clone(), b.clone(), 0.5, s);
        assert_eq!(p.layers.len(), 3);
        for mut l in a.layers.into_iter().chain(b.layers) {
            l.opacity *= 0.5;
            assert!(p.layers.contains(&l));
        }
        let storm = blend(profile(Nimbus), profile(Storm), 0.5, s);
        assert_eq!(storm.layers.len(), 2);
        assert_eq!(storm.layers[0].swirl, 0.5);
        assert!((storm.storm - 0.65).abs() < 0.0001);
    }
}
