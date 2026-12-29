//! Outdoor celestial lighting. The clock comes from the same weather
//! sample as the sky colours. Never overwrite the original level environment.
use crate::{CloudProfile, CloudSettings, Environment, SkySettings};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SkyControls {
    pub stars: f32,
    pub moon: f32,
    pub phase: f32,
    pub twilight: f32,
    pub palette: f32,
    pub surge: f32,
    pub scattering: f32,
    pub haze: f32,
    pub moon_path: f32,
    pub water_stars: f32,
    pub surge_front: f32,
    pub surge_arcs: f32,
    pub surge_blend: f32,
    pub cell_scale: f32,
    pub shadow_edge: f32,
    pub shadow_debug: f32,
    pub moon_shadow: f32,
    pub front: f32,
    pub front_width: f32,
    pub front_speed: f32,
    pub front_offset: f32,
}

impl Default for SkyControls {
    fn default() -> Self {
        Self {
            stars: 1.,
            moon: 1.,
            phase: 0.5,
            twilight: 1.,
            palette: -1.,
            surge: 1.,
            scattering: 1.0,
            haze: 1.0,
            moon_path: 1.0,
            water_stars: 1.0,
            surge_front: 1.0,
            surge_arcs: 1.0,
            surge_blend: 1.0,
            cell_scale: 0.62,
            shadow_edge: 0.58,
            shadow_debug: 0.0,
            moon_shadow: 1.0,
            front: 0.0,
            front_width: 1500.0,
            front_speed: 1.0,
            front_offset: 0.0,
        }
    }
}

fn smooth(a: f32, b: f32, x: f32) -> f32 {
    let v = ((x - a) / (b - a)).clamp(0., 1.);
    v * v * (3. - 2. * v)
}

pub(crate) fn night(hour: f32) -> f32 {
    1. - smooth(3.65, 5.55, hour) + smooth(20.9, 22.95, hour)
}

pub(crate) fn moon_direction(hour: f32) -> [f32; 3] {
    // Smooth arc across midnight. This is a seasonal art direction control,
    // not an ephemeris for a particular calendar date.
    let hours = (hour + 12.).rem_euclid(24.) - 12.;
    let azimuth = (145.0 + 14.0 * hours).to_radians();
    let elevation = (42. - 1.75 * hours * hours).max(1.0).to_radians();
    [
        azimuth.sin() * elevation.cos(),
        elevation.sin(),
        azimuth.cos() * elevation.cos(),
    ]
}

pub(crate) fn transmission(profile: &CloudProfile, settings: CloudSettings) -> f32 {
    if !settings.enabled || settings.density_scale <= 0.0 {
        return 1.0;
    }
    let mut open = 1.0;
    for layer in &profile.layers {
        let opacity = (layer.opacity * settings.opacity_scale).clamp(0., 1.);
        let coverage = (layer.coverage * settings.density_scale).clamp(0., 1.);
        open *= 1. - coverage * opacity;
    }
    open
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SkyClock {
    pub hour: Option<f32>,
    pub controls: SkyControls,
    pub effect: Option<f32>,
}

impl SkyClock {
    pub fn palette(self, cover: f32, rain: f32) -> f32 {
        if self.controls.palette >= 0. {
            return self.controls.palette;
        }
        let evening = self.hour.unwrap_or(12.) > 12.;
        (if evening { 0.45 } else { 0.03 } + cover * 0.5 + rain * 0.3).clamp(0., 1.)
    }

    pub fn surge_light(self) -> f32 {
        let night = self.hour.map(night).unwrap_or_default();
        self.controls.surge * self.effect.unwrap_or_default() * (1.0 - 0.45 * night)
    }

    pub fn sky(self, mut s: SkySettings, open: f32) -> SkySettings {
        let Some(hour) = self.hour else { return s };
        let n = night(hour);
        if n <= 0.0 {
            return s;
        }
        if n > 0.5 {
            s.sun_dir = moon_direction(hour);
        }
        let light = 0.16 + 0.84 * open;
        for i in 0..3 {
            let blend = |base: f32, target: f32| base * (1. - n) + target * n;
            s.zenith_color[i] = blend(s.zenith_color[i], [0.019, 0.029, 0.055][i] * light);
            s.horizon_color[i] = blend(s.horizon_color[i], [0.044, 0.064, 0.105][i] * light);
            s.ground_color[i] = blend(s.ground_color[i], [0.012, 0.022, 0.042][i] * light);
            s.sun_color[i] = blend(s.sun_color[i], [0.29, 0.40, 0.62][i]);
        }
        let lunar = (self.controls.phase * std::f32::consts::PI).sin().powi(2) * self.controls.moon;
        s.sun_intensity = s.sun_intensity * (1. - n) + (0.055 * lunar).min(0.055) * n;
        s
    }

    pub fn environment(self, mut e: Environment, open: f32, rain: f32) -> (Environment, f32) {
        let Some(hour) = self.hour else {
            return (e, 0.);
        };
        let night = night(hour);
        let sun = smooth(4.0, 7.5, hour) * (1. - smooth(18.5, 22.3, hour));
        let dusk = (1. - sun) * (1. - night);
        let palette = self.palette(1. - open, rain);
        let moon = self.controls.moon * (std::f32::consts::PI * self.controls.phase).sin().powi(2);
        let lit = moon * open * open;
        if night > 0.5 {
            e.sun_dir = moon_direction(hour);
        }
        let glow = self.surge_light();
        // Only one directional shadow map is needed. Cross zero before
        // changing its direction, so the shadow cannot snap at twilight.
        let solar = 1. - smooth(0.20, 0.50, night);
        let lunar_direct = smooth(0.50, 0.85, night) * 0.22 * lit;
        e.sun_intensity = e.sun_intensity * (sun + dusk * 0.29) * solar + lunar_direct;
        for i in 0..3 {
            let warmth = [1.0, 0.53 - palette * 0.23, 0.18 + palette * 0.24][i];
            let lunar = [0.53, 0.69, 1.0][i];
            let orange = [1., 0.115, 0.035][i];
            e.sun_color[i] *= 1. - (1. - warmth) * dusk * self.controls.twilight.min(1.);
            e.sun_color[i] = e.sun_color[i] * (1. - night) + lunar * night;
            e.ambient[i] =
                e.ambient[i] * (sun + dusk * 0.33) + lunar * (0.012 + 0.15 * lit) * night;
            e.fog_color[i] = e.fog_color[i] * (sun + dusk * 0.48)
                + [0.043, 0.061, 0.101][i] * night * (0.18 + 0.82 * open);
            if glow > 0. {
                let red = glow.min(1.);
                e.sun_color[i] *= 1. - red * (1. - orange);
                e.ambient[i] = e.ambient[i] * (1. - red * 0.78) + orange * glow * 0.23;
                e.fog_color[i] += orange * glow * 0.085;
            }
        }
        // Only the baked outdoor daylight term is scaled. Local lights and
        // the player's flashlight are added after the material response.
        (e, 0.97 * night + 0.50 * dusk)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn changing_shadow_direction_fades_the_light_and_night_surge_is_weaker() {
        let mut clock = SkyClock {
            hour: Some(4.6),
            effect: Some(1.),
            ..Default::default()
        };
        let light = |clock: SkyClock| clock.environment(Environment::default(), 1., 0.).0;
        assert!(light(clock).sun_intensity < 0.00001);
        let dusk = clock.surge_light();
        clock.hour = Some(0.);
        assert!(clock.surge_light() > 0. && clock.surge_light() < dusk);
        clock.hour = Some(12.);
        assert!(clock.surge_light() > dusk);
    }

    #[test]
    fn moonlight_fades_under_overcast_and_surge_light_is_redder() {
        let mut clock = SkyClock {
            hour: Some(0.),
            ..Default::default()
        };
        let env = |c: SkyClock, open| c.environment(Environment::default(), open, 0.).0;
        let clear = env(clock, 1.);
        assert!(clear.sun_intensity > 0. && clear.sun_intensity < 0.25);
        assert!(env(clock, 0.1).sun_intensity < clear.sun_intensity * 0.02);
        clock.controls.phase = 0.;
        assert_eq!(env(clock, 1.).sun_intensity, 0.);
        assert_eq!(moon_direction(0.), moon_direction(24.));
        clock.hour = Some(12.);
        assert_eq!(env(clock, 1.), Environment::default());
        clock.effect = Some(1.);
        let flash = env(clock, 1.);
        assert!(flash.ambient[0] > flash.ambient[1] * 2.);
        clock.controls.surge = 0.;
        assert_eq!(env(clock, 1.), Environment::default());
    }
}
