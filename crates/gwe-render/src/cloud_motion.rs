//! Parameters shared by the sky, reflected sky and world receivers.
//! The last two vec4s are reserved for the footprint and weather front.
use crate::{
    celestial::SkyControls,
    clouds::{CloudProfileKind, CLOUD_UNIFORM_FLOATS},
};

// Store UNORM8 controls as an exactly representable integer in footprint.w.
fn control_byte(value: f32) -> f32 {
    if value.is_finite() {
        (value.clamp(0., 1.) * 255.).round()
    } else {
        0.
    }
}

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
    out[59] = control_byte(sky.cloud_structure) + 256. * control_byte(sky.cloud_scatter);
    out[56] = sky.shadow_edge.clamp(0.2, 2.);
    out[57] = sky.shadow_debug.clamp(0., 1.);
    if sky.front > 0. {
        let span = 4. * sky.front_width.clamp(250., 6000.);
        let travel = out[10] * out[11];
        let center = sky.front_offset + travel * sky.front_speed.clamp(0., 4.);
        out[60] = sky.front.min(1.);
        out[61] = span.recip();
        out[62] = (-center / span).rem_euclid(1.);
        out[63] = travel;
    }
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
    use crate::{
        clouds_profile::{pack_cloud_view, CloudWeather},
        CloudProfiles, CloudSettings,
    };

    #[test]
    fn cloud_scatter_preserves_structure_byte() {
        let sky = SkyControls { cloud_structure: 0.5, cloud_scatter: 1., ..Default::default() };
        let mut u = [0.; CLOUD_UNIFORM_FLOATS];
        u[2] = 1.;
        u[7] = 1.;
        apply(&mut u, CloudProfileKind::Mixed, sky);
        assert_eq!(u[59] as u32, 0xff80);
    }

    #[test]
    fn structure_keeps_uniform_size_and_legacy_modes() {
        let sky = SkyControls { cloud_structure: 1.5, ..Default::default() };
        let mut u = [0.; CLOUD_UNIFORM_FLOATS];
        u[2] = 1.;
        apply(&mut u, CloudProfileKind::Clear, sky);
        assert_eq!(u[59], 0.);
        u[7] = 2.;
        apply(&mut u, CloudProfileKind::Clear, sky);
        assert_eq!(u[59], 255.);
        assert_eq!(std::mem::size_of_val(&u), 256);
        assert_eq!(control_byte(f32::NAN), 0.);
    }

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
    fn front_moves_downwind_and_freezes_with_the_cloud_field() {
        let sky = SkyControls {
            front: 1.,
            front_width: 500.,
            front_offset: -50.,
            front_speed: 2.,
            ..Default::default()
        };
        let sample = |speed, time| {
            let mut u = [0.; CLOUD_UNIFORM_FLOATS];
            u[2] = 1.;
            u[7] = 1.;
            u[10] = speed;
            u[11] = time;
            apply(&mut u, CloudProfileKind::Mixed, sky);
            u
        };
        assert_eq!(sample(0., 10.)[60..], sample(0., 500.)[60..]);
        let front = sample(10., 10.);
        assert!((front[61] * 150. + front[62] - 1.).abs() < 1e-6);
        assert_eq!(front[63], 100.);
        assert!((front[62] - sample(10., 110.)[62]).abs() < 1e-6);
    }

    #[test]
    fn fair_weather_cell_size_preserves_drift_and_other_profiles() {
        let sky = SkyControls {
            cell_scale: 0.5,
            ..Default::default()
        };
        for kind in [
            CloudProfileKind::Clear,
            CloudProfileKind::Mixed,
            CloudProfileKind::Stratus,
        ] {
            let profile = CloudProfiles::by_kind(kind);
            let mut view = pack_cloud_view(
                &CloudSettings::default(),
                &profile,
                CloudWeather::default(),
                25.,
                true,
                false,
            );
            let base = view;
            apply(&mut view, kind, sky);
            assert_eq!(view[..20], base[..20]);
            assert_eq!(view[22..56], base[22..56]);
            let factor = if kind == CloudProfileKind::Clear {
                0.5
            } else {
                1.
            };
            assert_eq!(view[21], base[21] * factor);
        }
    }
}
