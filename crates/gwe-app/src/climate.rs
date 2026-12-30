//! Client climate. Campaign time owns the clock when present. Surface mass
//! is independent of every presentation switch, including particle density.
use crate::climate_clock::{CalendarSample, ClimateClock};
use crate::climate_temperature::{ClimateTemperature, ThermalConfig, ThermalSample};
use gwe_core::{CVarDef, CVarFlags, CVarKind::*, CVars};
use gwe_render::Renderer;

pub(crate) fn register(registry: &mut CVars) {
    for (name, default, kind, help) in [
        (
            "g_seasons",
            "0",
            Bool,
            "Use the seasonal calendar, temperatures and precipitation phase",
        ),
        (
            "g_calendar_start_day",
            "0",
            Int { min: 0, max: 364 },
            "First day of the climate year, zero is January 1",
        ),
        (
            "g_calendar_day_seconds",
            "0",
            Float {
                min: 0.0,
                max: 86400.0,
            },
            "Autonomous seconds per day, zero follows weather cycle or holds date",
        ),
        (
            "g_temperature_offset",
            "0",
            Float {
                min: -40.0,
                max: 40.0,
            },
            "Regional air temperature bias in Celsius",
        ),
        (
            "g_temperature_override",
            "-80",
            Float {
                min: -80.0,
                max: 60.0,
            },
            "Fixed air temperature in Celsius, -80 uses climate",
        ),
        (
            "g_ground_tau",
            "1800",
            Float {
                min: 0.0,
                max: 86400.0,
            },
            "Ground response time in climate seconds",
        ),
        (
            "g_rain_temperature",
            "2.5",
            Float { min: 0.1, max: 6.0 },
            "Pure rain above this temperature in Celsius, pure snow at or below zero",
        ),
        (
            "g_snow_rate",
            "4",
            Float {
                min: 0.0,
                max: 100.0,
            },
            "Snow water equivalent in mm per hour at maximum precipitation",
        ),
        (
            "g_snow_melt",
            "0.3",
            Float {
                min: 0.0,
                max: 10.0,
            },
            "Melt in water mm per positive degree per hour",
        ),
        (
            "g_snow_initial",
            "0",
            Float {
                min: 0.0,
                max: 100.0,
            },
            "Initial fresh snow depth in cm, changing it resets the layer",
        ),
        (
            "r_snow_quality",
            "2",
            Int { min: 0, max: 2 },
            "Surface snow: 0 hidden, 1 uniform, 2 patchy and detailed",
        ),
        (
            "r_snow_canopy",
            "0.68",
            Float { min: 0., max: 1. },
            "Visible depth under foliage relative to open ground",
        ),
        (
            "r_snow_foliage",
            "0.85",
            Float { min: 0., max: 1. },
            "Snow retained on leaf and branch cutouts",
        ),
        (
            "r_snow_particles",
            "1",
            Float { min: 0.0, max: 1.0 },
            "Fraction of the flake budget, independent of snow mass",
        ),
    ] {
        registry
            .register(CVarDef::new(name, default, kind, help).flags(CVarFlags::new().archive()));
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ClimateSettings {
    pub enabled: bool,
    start_day: u32,
    day_seconds: f32,
    offset: f32,
    override_c: Option<f32>,
    ground_tau: f32,
    rain_threshold: f32,
    rate: f32,
    melt: f32,
    initial: f32,
    quality: u8,
    particles: f32,
    canopy: f32,
    foliage: f32,
}
impl ClimateSettings {
    pub(crate) fn read(reg: &CVars) -> Self {
        let f = |name, default| {
            reg.get_f32(name)
                .filter(|v| v.is_finite())
                .unwrap_or(default)
        };
        let temp = f("g_temperature_override", -80.);
        Self {
            enabled: reg.get_bool("g_seasons").unwrap_or(false),
            start_day: reg.get_i32("g_calendar_start_day").unwrap_or(0) as u32,
            day_seconds: f("g_calendar_day_seconds", 0.),
            offset: f("g_temperature_offset", 0.),
            override_c: (temp > -80.).then_some(temp),
            ground_tau: f("g_ground_tau", 1800.),
            rain_threshold: f("g_rain_temperature", 2.5),
            rate: f("g_snow_rate", 4.),
            melt: f("g_snow_melt", 0.3),
            initial: f("g_snow_initial", 0.),
            quality: reg.get_i32("r_snow_quality").unwrap_or(2) as u8,
            particles: f("r_snow_particles", 1.),
            canopy: f("r_snow_canopy", 0.68),
            foliage: f("r_snow_foliage", 0.85),
        }
    }
}

// One mm of water equivalent = one cm of fresh snow at 100 kg/m³.
// Preserve sub-frame contributions even at high framerates and deep snow.
#[derive(Default)]
struct Snowpack {
    water_mm: f64,
    initial: Option<f32>,
}

impl Snowpack {
    fn advance(
        &mut self,
        cfg: ClimateSettings,
        seconds: f32,
        reset: bool,
        flux: f32,
        air: f32,
        ground: f32,
    ) {
        if reset || self.initial != Some(cfg.initial) {
            self.initial = Some(cfg.initial);
            self.water_mm = cfg.initial as f64;
            return;
        }
        let gain = flux.clamp(0., 1.) * cfg.rate;
        let loss = cfg.melt * (0.6 * air.max(0.) + 0.4 * ground.max(0.));
        self.water_mm =
            (self.water_mm + (gain - loss) as f64 * seconds.max(0.) as f64 / 3600.).clamp(0., 100.);
    }
}

#[derive(Default)]
pub(crate) struct ClimateRuntime {
    pub stamp: Option<(u64, u128)>,
    clock: ClimateClock,
    calendar: Option<CalendarSample>,
    temperature: ClimateTemperature,
    thermal: Option<ThermalSample>,
    snow: Snowpack,
    settings: Option<ClimateSettings>,
    seed: u32,
    flux: f32,
}
impl ClimateRuntime {
    pub fn hour(&self) -> Option<f32> {
        self.calendar.as_ref().map(|s| s.hour)
    }

    /// Returns true on exit so the caller restores legacy weather once.
    pub fn begin(
        &mut self,
        renderer: &mut Renderer,
        opts: &crate::weather_app::WeatherRuntimeCvars,
        dt: f32,
        cycle: f32,
    ) -> bool {
        let cfg = opts.climate;
        if !cfg.enabled {
            if self.calendar.is_none() {
                return false;
            }
            *self = Self::default();
            renderer.set_climate_day(None);
            renderer.set_snowfall(0., 1.);
            renderer.set_snow_cover(0., 0, 0., 0.);
            return true;
        }
        self.seed = opts.dynamic.seed as u32;
        let day_seconds = if cfg.day_seconds > 0. {
            cfg.day_seconds
        } else {
            cycle
        };
        let now = self.clock.advance(
            self.stamp,
            dt,
            cfg.start_day,
            opts.weather_hour as f32,
            day_seconds,
        );
        renderer.set_climate_day(Some(now.day.floor()));
        renderer.set_sky_hour(now.hour);
        self.calendar = Some(now);
        self.settings = Some(cfg);
        false
    }

    /// Run once after sampling the current static, dynamic or event weather.
    /// Return the liquid fraction for automatic wet surfaces.
    pub fn finish(&mut self, renderer: &mut Renderer) -> f32 {
        let (Some(now), Some(cfg)) = (&self.calendar, self.settings) else {
            return 1.;
        };
        let underground = renderer.is_underground();
        let density = renderer.rain().density.clamp(0., 1.);
        let thermal = self.temperature.sample(
            now.day,
            now.hour,
            now.elapsed,
            now.reset,
            ThermalConfig {
                seed: self.seed,
                offset: cfg.offset,
                override_c: cfg.override_c,
                underground,
                overcast: renderer.sky().clouds_alpha.max(density),
                ground_tau: cfg.ground_tau,
                rain_threshold: cfg.rain_threshold,
            },
        );
        self.flux = if underground { 0. } else { density };
        let solid = thermal.snow_fraction;
        if !underground {
            self.snow.advance(
                cfg,
                now.elapsed,
                now.reset,
                self.flux * solid,
                thermal.air,
                thermal.ground,
            );
        }
        renderer.set_snowfall(solid, cfg.particles);
        renderer.set_snow_cover(
            if underground {
                0.
            } else {
                self.snow.water_mm as f32
            },
            cfg.quality,
            cfg.canopy,
            cfg.foliage,
        );
        self.thermal = Some(thermal);
        if underground {
            0.
        } else {
            1. - solid
        }
    }

    pub fn summary(&self) -> Option<String> {
        let now = self.calendar.as_ref()?;
        let s = self.thermal.as_ref()?;
        Some(format!("climate: day {} hour {:.4} air {:.3} ground {:.3} rain {:.4} snow {:.4} depth_cm {:.5} seasons {:.3}/{:.3}/{:.3}/{:.3}",
            now.day.floor(),now.hour,s.air,s.ground,self.flux*(1.-s.snow_fraction),self.flux*s.snow_fraction,
            self.snow.water_mm,s.season[0],s.season[1],s.season[2],s.season[3]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cvars_app::{lock, new_registry};

    fn settings() -> ClimateSettings {
        ClimateSettings::read(&lock(&new_registry()))
    }

    #[test]
    fn climate_cvars_validate_and_apply_without_restart() {
        let registry = new_registry();
        let mut reg = lock(&registry);
        let defaults = ClimateSettings::read(&reg);
        assert!(!defaults.enabled && defaults.override_c.is_none());
        for (k, v) in [
            ("g_calendar_start_day", "365"),
            ("g_calendar_day_seconds", "-1"),
            ("g_temperature_offset", "41"),
            ("g_temperature_override", "-81"),
            ("g_ground_tau", "-1"),
            ("g_rain_temperature", "0"),
            ("g_snow_rate", "101"),
            ("g_snow_melt", "-1"),
            ("g_snow_initial", "-1"),
            ("r_snow_quality", "3"),
            ("r_snow_particles", "1.1"),
            ("r_snow_foliage", "-0.1"),
            ("r_snow_canopy", "1.2"),
        ] {
            assert!(reg.set(k, v).is_err(), "{k}");
        }
        assert_eq!(defaults, ClimateSettings::read(&reg));
        reg.set("g_seasons", "1").unwrap();
        reg.set("g_temperature_override", "-5").unwrap();
        let live = crate::weather_app::WeatherRuntimeCvars::from_cvars(&reg).climate;
        assert!(live.enabled);
        assert_eq!(live.override_c, Some(-5.));
    }

    #[test]
    fn snow_accumulates_and_thaws_without_losing_small_steps() {
        let cfg = settings();
        let mut pack = Snowpack::default();
        pack.advance(cfg, 0., true, 1., -5., -2.);
        for _ in 0..216000 {
            pack.advance(cfg, 1. / 60., false, 0.5, -5., -2.);
        }
        assert!((pack.water_mm - 2.).abs() < 1e-5);
        pack.advance(cfg, 3600., false, 0., 0., 5.);
        assert!((pack.water_mm - 1.4).abs() < 1e-5);
        pack.advance(cfg, 86400., false, 0., 20., 5.);
        assert_eq!(pack.water_mm, 0.);
    }

    #[test]
    fn snow_survives_pause_visual_toggles_and_weather_but_resets_on_rebase() {
        let mut cfg = settings();
        let mut pack = Snowpack::default();
        cfg.initial = 5.;
        pack.advance(cfg, 1., true, 0., 5., 5.);
        pack.advance(cfg, 0., false, 1., -5., -5.);
        assert_eq!(pack.water_mm, 5.);
        cfg.particles = 0.;
        cfg.quality = 0;
        pack.advance(cfg, 3600., false, 1., -5., -5.);
        assert_eq!(pack.water_mm, 9.);
        pack.advance(cfg, 10., false, 0., -5., -5.);
        assert_eq!(pack.water_mm, 9.);
        pack.advance(cfg, 3600., true, 1., -5., -5.);
        assert_eq!(pack.water_mm, 5.);
        cfg.initial = 2.;
        pack.advance(cfg, 30., false, 1., -5., -5.);
        assert_eq!(pack.water_mm, 2.);
    }
}
