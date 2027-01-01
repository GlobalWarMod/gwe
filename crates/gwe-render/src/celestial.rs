//! Outdoor celestial lighting. The clock comes from the same weather
//! sample as the sky colours. Never overwrite the original level environment.
use crate::{CloudProfile, CloudSettings, Environment, SkySettings};
use std::f32::consts::{PI, TAU};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SkyControls {
    pub stars: f32,
    pub milky: f32,
    pub twinkle: f32,
    pub moon: f32,
    pub phase: f32,
    /// January 1 = 0. Negative keeps the authored sun and manual moon phase.
    pub day: f32,
    pub twilight: f32,
    pub palette: f32,
    pub surge: f32,
    pub scattering: f32,
    pub haze: f32,
    pub moon_path: f32,
    pub water_stars: f32,
    pub water_ripples: f32,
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
    pub water_refraction: f32,
    pub water_shallow: f32,
    pub water_swell: f32,
    pub water_impacts: f32,
    pub water_displacement: f32,
    pub water_rain_rings: f32,
    pub water_rt_resolve: f32,
    pub water_rt_debug: f32,
    pub rain_dynamic_cover: f32,
    pub cloud_rejection: f32,
    pub cloud_time_response: f32,
    pub cloud_stop_stability: f32,
    pub water_reflection_fade: f32,
    pub water_rt: f32,
    pub cloud_structure: f32,
    pub cloud_scatter: f32,
    pub cloud_temporal: f32,
    pub sky_lut: f32,
    pub sky_multiscatter: f32,
    pub aerial_perspective: f32,
    pub fog_volume: f32,
    pub terrain_stochastic: f32,
    pub terrain_relief: f32,
    pub wet_patches: f32,
    pub puddle_runoff: f32,
    pub puddle_dynamic: bool,
    pub puddle_layers: bool,
    pub puddle_spill: bool,
    /// Allow parallel routing and bounded texture updates.
    pub puddle_async_update: bool,
    pub puddle_depth: f32,
    pub puddle_shelter: f32,
    pub rain_splashes: f32,
    pub rain_slant: f32,
    pub wet_drying: f32,
    pub puddle_fill_time: f32,
    pub puddle_evaporation_time: f32,
}

impl Default for SkyControls {
    fn default() -> Self {
        Self {
            stars: 1.,
            milky: 0.6,
            twinkle: 0.25,
            moon: 1.,
            phase: 0.5,
            day: -1.,
            twilight: 1.,
            palette: -1.,
            surge: 1.,
            scattering: 1.0,
            haze: 1.0,
            moon_path: 1.0,
            water_stars: 1.0,
            water_ripples: 1.0,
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
            water_refraction: 0.0,
            water_shallow: 0.0,
            water_swell: 0.0,
            water_impacts: 0.0,
            water_displacement: 0.0,
            water_rain_rings: 0.0,
            water_rt_resolve: 0.0,
            water_rt_debug: 0.0,
            rain_dynamic_cover: 0.0,
            cloud_rejection: 0.0,
            cloud_time_response: 1.0,
            cloud_stop_stability: 1.0,
            water_reflection_fade: 0.0,
            water_rt: 0.0,
            cloud_structure: 0.0,
            cloud_scatter: 0.0,
            cloud_temporal: 0.0,
            sky_lut: 0.0,
            sky_multiscatter: 0.0,
            aerial_perspective: 0.0,
            fog_volume: 0.0,
            terrain_stochastic: 0.0,
            terrain_relief: 0.0,
            wet_patches: 1.0,
            puddle_runoff: 1.0,
            puddle_dynamic: true,
            puddle_layers: false,
            puddle_spill: false,
            puddle_async_update: true,
            puddle_depth: 0.0,
            puddle_shelter: 0.0,
            rain_splashes: 0.0,
            rain_slant: 0.0,
            wet_drying: 0.0,
            puddle_fill_time: 12.0,
            puddle_evaporation_time: 45.0,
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
    elapsed_days: f32,
    pub controls: SkyControls,
    pub effect: Option<f32>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SkySample {
    /// Time on the existing dawn / dusk curves shared with sky and water.
    pub hour: f32,
    pub night: f32,
    pub phase: f32,
    /// Local sidereal angle in radians, in the star catalogue's frame.
    pub sidereal: f32,
    pub sun: Option<[f32; 3]>,
    pub moon: [f32; 3],
}

impl SkySample {
    pub fn twilight(self, strength: f32) -> f32 {
        // The single directional light switches to the moon at half night.
        // Fade the solar aureole before that switch.
        if self.sun.is_some() {
            strength * (1. - smooth(0.20, 0.50, self.night))
        } else {
            strength
        }
    }

    fn moonlight(self, strength: f32) -> f32 {
        let visible = if self.sun.is_some() { smooth(0., 0.10, self.moon[1]) } else { 1. };
        (PI * self.phase).sin().powi(2) * strength * visible
    }

    fn direction(self, authored: [f32; 3]) -> [f32; 3] {
        if self.night > 0.5 { self.moon } else { self.sun.unwrap_or(authored) }
    }
}

// Circular orbits in the ecliptic. Use local solar hours and the same
// latitude and handedness as sky_stars.wgsl (north +Z, up +Y, east -X).
fn equatorial(longitude: f32) -> [f32; 3] {
    let (sin, cos) = longitude.sin_cos();
    let (tilt_sin, tilt_cos) = 23.44_f32.to_radians().sin_cos();
    [cos, sin * tilt_cos, sin * tilt_sin]
}

fn horizontal([x, y, pole]: [f32; 3], sidereal: f32) -> [f32; 3] {
    let (sin, cos) = sidereal.sin_cos();
    let (lat_sin, lat_cos) = 51.3_f32.to_radians().sin_cos();
    let meridian = x * cos + y * sin;
    [
        x * sin - y * cos,
        meridian * lat_cos + pole * lat_sin,
        pole * lat_cos - meridian * lat_sin,
    ]
}

impl SkyClock {
    /// The weather cycle supplies unwrapped hours. Derive days from the
    /// absolute clock so seeking, pausing and replaying never double-count.
    pub fn set_hour(&mut self, hour: f32) -> bool {
        let hour = if hour.is_finite() { hour } else { 12. };
        let days = (hour / 24.).floor();
        let local = hour.rem_euclid(24.);
        let dirty = self.hour != Some(local) || self.elapsed_days != days;
        self.hour = Some(local);
        self.elapsed_days = days;
        dirty
    }

    pub fn sample(self) -> Option<SkySample> {
        let local = self.hour?;
        if !self.controls.day.is_finite() || self.controls.day < 0. {
            return Some(SkySample {
                hour: local,
                night: night(local),
                phase: self.controls.phase,
                sidereal: (local / 24. + 335. / 1440.) * TAU,
                sun: None,
                moon: moon_direction(local),
            });
        }
        // Epoch at midnight on January 1. Only the solar orbit wraps at
        // New Year; the lunar cycle continues across the year boundary.
        let day = self.controls.day.min(364.) + self.elapsed_days + local / 24.;
        let longitude = (day.rem_euclid(365.) - 79.) * (TAU / 365.);
        let solar = equatorial(longitude);
        let sidereal = solar[1].atan2(solar[0]) + (local - 12.) * (TAU / 24.);
        let sun = horizontal(solar, sidereal);
        let phase = (self.controls.phase + day / 29.53059).rem_euclid(1.);
        let moon = horizontal(equatorial(longitude + phase * TAU), sidereal);
        // Match the endpoints of the authored night curves at the horizon.
        // About 11 degrees below the horizon gives full darkness. The
        // midday and midnight plateaus hide the two changes of branch.
        let hour = if local < 12. {
            (5.55 + 10. * sun[1]).clamp(0., 12.)
        } else {
            (20.9 - 10. * sun[1]).clamp(12., 24.)
        };
        Some(SkySample { hour, night: night(hour), phase, sidereal, sun: Some(sun), moon })
    }

    pub fn palette(self, cover: f32, rain: f32) -> f32 {
        if self.controls.palette >= 0. {
            return self.controls.palette;
        }
        let evening = self.hour.unwrap_or(12.) > 12.;
        (if evening { 0.45 } else { 0.03 } + cover * 0.5 + rain * 0.3).clamp(0., 1.)
    }

    pub fn surge_light(self) -> f32 {
        let Some(effect) = self.effect else { return 0. };
        let night = self.sample().map(|s| s.night).unwrap_or_default();
        self.controls.surge * effect * (1.0 - 0.45 * night)
    }

    pub fn sky(self, mut s: SkySettings, open: f32) -> SkySettings {
        let Some(sample) = self.sample() else { return s };
        let n = sample.night;
        s.sun_dir = sample.direction(s.sun_dir);
        if n <= 0.0 {
            return s;
        }
        if sample.sun.is_some() {
            for channel in &mut s.sky_color {
                *channel *= sample.twilight(1.);
            }
        }
        let light = 0.16 + 0.84 * open;
        for i in 0..3 {
            let blend = |base: f32, target: f32| base * (1. - n) + target * n;
            s.zenith_color[i] = blend(s.zenith_color[i], [0.019, 0.029, 0.055][i] * light);
            s.horizon_color[i] = blend(s.horizon_color[i], [0.044, 0.064, 0.105][i] * light);
            s.ground_color[i] = blend(s.ground_color[i], [0.012, 0.022, 0.042][i] * light);
            s.sun_color[i] = blend(s.sun_color[i], [0.29, 0.40, 0.62][i]);
        }
        let lunar = sample.moonlight(self.controls.moon);
        let lunar_weight = if sample.sun.is_some() { smooth(0.50, 0.85, n) } else { n };
        s.sun_intensity = s.sun_intensity * (1. - n) * sample.twilight(1.)
            + (0.055 * lunar).min(0.055) * lunar_weight;
        s
    }

    pub fn environment(self, mut e: Environment, open: f32, rain: f32) -> (Environment, f32) {
        let Some(sample) = self.sample() else {
            return (e, 0.);
        };
        let SkySample { hour, night, .. } = sample;
        let sun = smooth(4.0, 7.5, hour) * (1. - smooth(18.5, 22.3, hour));
        let dusk = (1. - sun) * (1. - night);
        let palette = self.palette(1. - open, rain);
        let moon = sample.moonlight(self.controls.moon);
        let lit = moon * open * open;
        e.sun_dir = sample.direction(e.sun_dir);
        let glow = self.surge_light();
        // Only one directional shadow map is needed. Cross zero before
        // changing its direction, so the shadow cannot snap at twilight.
        let solar = if let Some(dir) = sample.sun {
            smooth(0., 0.04, dir[1])
        } else {
            1. - smooth(0.20, 0.50, night)
        };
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

    fn calendar(day: f32, hour: f32) -> SkyClock {
        let mut clock = SkyClock::default();
        clock.controls.day = day;
        clock.set_hour(hour);
        clock
    }

    #[test]
    fn star_effects_are_independent_of_orbital_time() {
        let mut clock = calendar(170., 1.);
        let sample = clock.sample().unwrap();
        assert_eq!((clock.controls.milky, clock.controls.twinkle), (0.6, 0.25));
        clock.controls.milky = 0.;
        clock.controls.twinkle = 0.;
        assert_eq!(clock.sample().unwrap().sidereal, sample.sidereal);
        assert_eq!(clock.sample().unwrap().moon, sample.moon);
    }

    #[test]
    fn default_clock_keeps_the_authored_day_and_repeating_star_map() {
        let mut clock = SkyClock::default();
        assert!(clock.sample().is_none());
        clock.controls.phase = 0.27;
        clock.set_hour(2.);
        let a = clock.sample().unwrap();
        assert_eq!(a.sun, None);
        assert_eq!(a.phase, 0.27);
        assert_eq!(a.moon, moon_direction(2.));
        assert_eq!(a.night, night(2.));
        clock.set_hour(26.);
        assert_eq!(clock.sample().unwrap().sidereal, a.sidereal);
        clock.set_hour(f32::NAN);
        assert_eq!(clock.sample().unwrap().hour, 12.);
    }

    #[test]
    fn solar_arc_and_star_map_share_the_seasons() {
        let sample = |d, h| calendar(d, h).sample().unwrap();
        let sun = |d, h| sample(d, h).sun.unwrap();
        // Equinox sunrise in the east (-X), noon in the south (-Z).
        assert!(sun(79., 6.)[0] < -0.999 && sun(79., 6.)[1].abs() < 0.01);
        assert!(sun(79., 12.)[2] < -0.77);
        assert!(sun(79., 18.)[0] > 0.999);
        let (summer, winter) = (171., 354.);
        assert!(sun(summer, 12.)[1] > 0.88 && sun(winter, 12.)[1] < 0.27);
        for hour in [5., 19.] {
            assert!(sun(summer, hour)[1] > 0. && sun(winter, hour)[1] < 0.);
            assert_eq!(sample(summer, hour).night, 0.);
            assert_eq!(sample(winter, hour).night, 1.);
        }
        let separation = sample(summer, 0.).sidereal - sample(winter, 0.).sidereal;
        assert!(separation.cos() < -0.999);
    }

    #[test]
    fn weather_cycle_is_seekable_and_keeps_lunar_phase_across_new_year() {
        let mut clock = calendar(364., 23.999);
        let before = clock.sample().unwrap();
        assert!(clock.set_hour(24.));
        assert!(!clock.set_hour(24.));
        let after = clock.sample().unwrap();
        let first = calendar(0., 0.).sample().unwrap();
        assert_eq!(after.sun, first.sun);
        assert!((before.phase - after.phase).abs() < 0.00001);
        assert!((before.sidereal - after.sidereal).cos() > 0.99999);
        assert!((after.phase - first.phase).abs() > 0.3);
        clock.set_hour(23.999);
        assert_eq!(clock.sample().unwrap().phase, before.phase);
        let next = calendar(0., 24.).sample().unwrap();
        assert!((next.phase - first.phase - 1. / 29.53059).abs() < 1e-6);
        assert!((next.sidereal - first.sidereal).abs() > 0.015);
    }

    #[test]
    fn calendar_lights_follow_the_visible_body_and_fade_below_the_horizon() {
        let mut clock = calendar(0., 0.);
        let env = |c: SkyClock| c.environment(Environment::default(), 1., 0.).0;
        let sky = |c: SkyClock| c.sky(SkySettings::default(), 1.);
        let full = clock.sample().unwrap();
        assert!(full.moon[1] > 0.87 && env(clock).sun_intensity > 0.2);
        assert_eq!(sky(clock).sun_dir, env(clock).sun_dir);
        clock.controls.phase = 0.1;
        assert!(clock.sample().unwrap().moon[1] < 0.);
        assert_eq!(env(clock).sun_intensity, 0.);
        assert_eq!(sky(clock).sun_intensity, 0.);
        clock.set_hour(12.);
        assert_eq!(sky(clock).sun_dir, clock.sample().unwrap().sun.unwrap());
        assert_eq!(sky(clock).sun_dir, env(clock).sun_dir);
        assert!(env(clock).sun_intensity > 0.);
    }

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
