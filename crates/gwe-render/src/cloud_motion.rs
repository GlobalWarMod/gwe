//! Parameters shared by the sky, reflected sky and world receivers.
//! The last two vec4s are reserved for the footprint and weather front.
use crate::{celestial::SkyControls, clouds::{CloudProfileKind, CLOUD_UNIFORM_FLOATS}};

pub(crate) fn apply(
    out: &mut [f32; CLOUD_UNIFORM_FLOATS],
    kind: CloudProfileKind,
    sky: SkyControls,
) {
    if out[2] == 0. || out[7] == 0. {
        return;
    }
    // Change the real cloud scale. Rescaling only the shadow would detach
    // it from the visible deck, especially when looking towards the sun.
    if kind == CloudProfileKind::Clear {
        let count = out[2] as usize;
        for deck in out[20..56].chunks_exact_mut(12).take(count) {
            if deck[11] == 3.0 {
                deck[1] *= sky.cell_scale.clamp(0.25, 2.);
            }
        }
    }
    out[56] = sky.shadow_edge.clamp(0.2, 2.);
    out[57] = sky.shadow_debug.clamp(0., 1.);
}

// Do not infer the time of day from the radiance. A dim sun in a storm
// and a bright full moon can have comparable intensities.
pub(crate) fn apply_lunar(out: &mut [f32; CLOUD_UNIFORM_FLOATS], strength: f32, night: bool) {
    if !night || out[2] == 0. {
        return;
    }
    out[58] = 1.;
    if out[7] == 0. || out[18] <= 0. {
        out[16] = 0.;
    } else {
        out[16] *= strength.clamp(0., 1.);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CloudProfiles, CloudSettings, clouds_profile::{pack_cloud_view, CloudWeather}};

    #[test]
    fn moon_mask_is_independent_of_day_and_respects_the_horizon() {
        let mut u = [0.; CLOUD_UNIFORM_FLOATS];
        u[2] = 1.;
        u[7] = 1.;
        u[16] = 0.8;
        u[18] = 1.5;
        let original = u;
        apply_lunar(&mut u, 0., false);
        assert_eq!(u, original);
        apply_lunar(&mut u, 0.5, true);
        assert_eq!(u[16], 0.4);
        assert_eq!(u[58], 1.);
        u[18] = -0.5;
        apply_lunar(&mut u, 1., true);
        assert_eq!(u[16], 0.);
        let mut off = original;
        apply_lunar(&mut off, 0., true);
        assert_eq!(off[16], 0.);
    }

    #[test]
    fn fair_weather_cell_size_preserves_drift_and_other_profiles() {
        let sky = SkyControls { cell_scale: 0.5, ..Default::default() };
        for kind in [CloudProfileKind::Clear, CloudProfileKind::Mixed, CloudProfileKind::Stratus] {
            let profile = CloudProfiles::by_kind(kind);
            let mut view = pack_cloud_view(&CloudSettings::default(), &profile, CloudWeather::default(), 25., true, false);
            let base = view;
            apply(&mut view, kind, sky);
            assert_eq!(view[..20], base[..20]);
            assert_eq!(view[22..56], base[22..56]);
            let factor = if kind == CloudProfileKind::Clear { 0.5 } else { 1. };
            assert_eq!(view[21], base[21] * factor);
        }
    }
}
