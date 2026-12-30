//! Client climate. Campaign time owns the clock when present. Surface mass
//! is independent of every presentation switch, including particle density.
use crate::climate_clock::{CalendarSample, ClimateClock};
use crate::climate_temperature::{ClimateTemperature, ThermalConfig, ThermalSample};
use gwe_core::{CVarDef, CVarFlags, CVarKind::*, CVars};
use gwe_render::Renderer;

pub const SNOW_STATE: &str = "g_snow_state";
pub const STATE_MAX: usize = 74 * 1024;

pub(crate) fn register(registry: &mut CVars) {
    registry.register(CVarDef::new(
        SNOW_STATE,
        "",
        StrBytes { max_len: STATE_MAX },
        "Saved climate, snow mass and local footprints (internal, not archived)",
    ));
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
            "g_snow_slowdown",
            "0.1",
            Float { min: 0., max: 0.2 },
            "Maximum offline speed loss in deep loose snow",
        ),
        (
            "g_snow_history",
            "512",
            Int { min: 64, max: 1024 },
            "Maximum footprint history across visited levels",
        ),
        (
            "g_snow_npc_radius",
            "24",
            Float { min: 0., max: 60. },
            "NPC snow contact range in metres, zero disables",
        ),
        (
            "g_snow_npc_budget",
            "8",
            Int { min: 0, max: 32 },
            "Maximum NPC snow contacts per frame, zero disables",
        ),
        (
            "g_snow_compaction",
            "0.4",
            Float { min: 0., max: 1. },
            "Fraction of loose snow packed per grounded contact",
        ),
        (
            "snd_snow_steps",
            "1",
            Float { min: 0., max: 1. },
            "Mix snow with ground footsteps for the player and nearby NPCs",
        ),
        (
            "r_snow_tracks",
            "1",
            Float { min: 0., max: 1. },
            "Footprint relief strength, independent of movement",
        ),
        (
            "r_snow_quality",
            "2",
            Int { min: 0, max: 2 },
            "Surface snow: 0 hidden, 1 uniform, 2 patchy and detailed",
        ),
        (
            "r_snow_mesh",
            "0",
            Int { min: 0, max: 2 },
            "Experimental snow geometry: 0 off, 1 coarse grid, 2 finer centre",
        ),
        (
            "r_snow_mesh_height",
            "1",
            Float { min: 0., max: 1.5 },
            "Height multiplier for experimental snow geometry",
        ),
        (
            "r_snow_mesh_tracks",
            "1",
            Float { min: 0., max: 1. },
            "Footprint depth multiplier for experimental snow geometry",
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
    slowdown: f32,
    history: usize,
    npc_radius: f32,
    npc_budget: usize,
    compaction: f32,
    relief: f32,
    step_gain: f32,
    quality: u8,
    mesh_quality: u8,
    mesh_height: f32,
    mesh_tracks: f32,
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
            slowdown: f("g_snow_slowdown", 0.1),
            history: reg.get_i32("g_snow_history").unwrap_or(512) as usize,
            npc_radius: f("g_snow_npc_radius", 24.),
            npc_budget: reg.get_i32("g_snow_npc_budget").unwrap_or(8) as usize,
            compaction: f("g_snow_compaction", 0.4),
            relief: f("r_snow_tracks", 1.),
            step_gain: f("snd_snow_steps", 1.),
            quality: reg.get_i32("r_snow_quality").unwrap_or(2) as u8,
            mesh_quality: reg.get_i32("r_snow_mesh").unwrap_or(0) as u8,
            mesh_height: f("r_snow_mesh_height", 1.),
            mesh_tracks: f("r_snow_mesh_tracks", 1.),
            particles: f("r_snow_particles", 1.),
            canopy: f("r_snow_canopy", 0.68),
            foliage: f("r_snow_foliage", 0.85),
        }
    }

    fn snow_mesh(self) -> (u8, f32, f32) {
        if !self.enabled || self.quality == 0 {
            return (0, 0., 0.);
        }
        // Uploaded footprint visibility already includes the global relief strength.
        let tracks = if self.relief > 0. { self.mesh_tracks } else { 0. };
        (self.mesh_quality, self.mesh_height, tracks)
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

struct Resume {
    water: f64,
    ground: f32,
    year: f64,
    marks: String,
}

fn parse_snapshot(src: &str) -> Option<Resume> {
    let mut fields = src.split(';');
    if fields.next()? != "v1" {
        return None;
    }
    let water = fields.next()?.parse::<f64>().ok()?;
    let ground = fields.next()?.parse::<f32>().ok()?;
    let year = fields.next()?.parse::<f64>().ok()?;
    let marks = fields.next()?;
    if fields.next().is_some()
        || !(0.0..=100.0).contains(&water)
        || !(-150.0..=150.0).contains(&ground)
        || !(0.0..31536000.).contains(&year)
        || !gwe_render::snow_tracks::SnowTracks::valid_snapshot(marks, water as f32)
    {
        return None;
    }
    Some(Resume {
        water,
        ground,
        year,
        marks: marks.to_owned(),
    })
}

pub fn valid_snapshot(src: &str) -> bool {
    src.is_empty() || parse_snapshot(src).is_some()
}

#[derive(Default)]
pub(crate) struct ClimateRuntime {
    pub tracks: gwe_render::snow_tracks::SnowTracks,
    primed: bool,
    pending: Option<Resume>,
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
    pub fn load(&mut self, cvars: &gwe_core::SharedCVars, force: bool) {
        if self.primed && !force {
            return;
        }
        self.primed = true;
        let reg = crate::cvars_app::lock(cvars);
        self.pending = reg.get(SNOW_STATE).and_then(parse_snapshot);
        if force || self.pending.is_some() {
            self.clock = Default::default();
            self.snow = Default::default();
            self.thermal = None;
            self.tracks.update(0., 0., 0., 0., true);
        }
    }

    pub fn sync(&self, cvars: &gwe_core::SharedCVars) {
        if !self.primed || self.pending.is_some() {
            return;
        }
        let state = match self.thermal {
            Some(ref sample) => format!(
                "v1;{};{};{};{}",
                self.snow.water_mm,
                sample.ground,
                self.clock.year_seconds,
                self.tracks.snapshot()
            ),
            None => String::new(),
        };
        if let Err(e) = crate::cvars_app::lock(cvars).set(SNOW_STATE, &state) {
            log::warn!("climate save failed: {e}");
        }
    }

    pub fn step_gain(&self) -> f32 {
        self.settings.map_or(0., |s| s.step_gain)
    }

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
            self.tracks.update(0., 0., 0., 0., true);
            *self = Self {
                tracks: self.tracks.clone(),
                primed: true,
                ..Default::default()
            };
            renderer.set_climate_day(None);
            renderer.set_snowfall(0., 1.);
            renderer.set_snow_cover(0., 0, 0., 0.);
            let (quality, height, tracks) = cfg.snow_mesh();
            renderer.set_snow_mesh(quality, height, tracks);
            return true;
        }
        self.seed = opts.dynamic.seed as u32;
        let day_seconds = if cfg.day_seconds > 0. {
            cfg.day_seconds
        } else {
            cycle
        };
        if let Some(saved) = &self.pending {
            self.clock.resume = Some(saved.year);
            self.temperature.ground = Some(saved.ground);
        }
        if self.tracks.take_travel() {
            self.clock.travel(self.stamp);
        }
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
            now.reset && self.pending.is_none(),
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
        let reset = now.reset || self.snow.initial != Some(cfg.initial);
        if let Some(saved) = &self.pending {
            self.snow.initial = Some(cfg.initial);
            self.snow.water_mm = saved.water;
        } else if !underground {
            self.snow.advance(
                cfg,
                now.elapsed,
                now.reset,
                self.flux * solid,
                thermal.air,
                thermal.ground,
            );
        }
        self.tracks.configure(
            self.snow.water_mm as f32,
            gwe_render::snow_tracks::TrackConfig {
                capacity: cfg.history,
                npc_radius: cfg.npc_radius,
                npc_budget: cfg.npc_budget,
                underground,
                compaction: cfg.compaction,
                drag: cfg.slowdown,
                strength: if cfg.quality > 0 { cfg.relief } else { 0. },
            },
            reset,
        );
        if let Some(saved) = self.pending.take() {
            self.tracks.restore(&saved.marks);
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
        let (quality, height, tracks) = cfg.snow_mesh();
        renderer.set_snow_mesh(quality, height, tracks);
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
        let (npc_contacts, pages, player_marks, gpu_marks) = self.tracks.history_stats();
        let (contacts, marks, uploads) = self.tracks.stats();
        Some(format!("climate: day {} hour {:.4} air {:.3} ground {:.3} rain {:.4} snow {:.4} depth_cm {:.5} seasons {:.3}/{:.3}/{:.3}/{:.3} contacts {contacts} marks {marks} uploads {uploads} npc_contacts {npc_contacts} pages {pages} player_marks {player_marks} gpu_marks {gpu_marks}",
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
            ("g_snow_compaction", "1.1"),
            ("g_snow_slowdown", "0.21"),
            ("g_snow_history", "63"),
            ("g_snow_history", "1025"),
            ("g_snow_npc_radius", "60.1"),
            ("g_snow_npc_budget", "33"),
            ("r_snow_tracks", "-0.1"),
            ("snd_snow_steps", "1.1"),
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
    fn snow_mesh_cvars_validate_archive_and_apply_without_restart() {
        let registry = new_registry();
        let mut reg = lock(&registry);
        let live = |reg: &CVars| crate::weather_app::WeatherRuntimeCvars::from_cvars(reg).climate;
        assert_eq!(live(&reg).snow_mesh(), (0, 0., 0.));
        reg.set("g_seasons", "1").unwrap();
        assert_eq!(live(&reg).snow_mesh(), (0, 1., 1.));

        for (name, value) in [
            ("r_snow_mesh", "-1"),
            ("r_snow_mesh", "3"),
            ("r_snow_mesh", "1.5"),
            ("r_snow_mesh_height", "-0.01"),
            ("r_snow_mesh_height", "1.51"),
            ("r_snow_mesh_height", "NaN"),
            ("r_snow_mesh_tracks", "-0.01"),
            ("r_snow_mesh_tracks", "1.01"),
            ("r_snow_mesh_tracks", "inf"),
        ] {
            assert!(reg.set(name, value).is_err(), "{name} = {value}");
        }
        assert_eq!(live(&reg).snow_mesh(), (0, 1., 1.));

        reg.set("r_snow_mesh", "1").unwrap();
        reg.set("r_snow_mesh_height", "0").unwrap();
        reg.set("r_snow_mesh_tracks", "0").unwrap();
        assert_eq!(live(&reg).snow_mesh(), (1, 0., 0.));

        reg.set("r_snow_mesh", "2").unwrap();
        reg.set("r_snow_mesh_height", "1.5").unwrap();
        reg.set("r_snow_mesh_tracks", "0.5").unwrap();
        assert_eq!(live(&reg).snow_mesh(), (2, 1.5, 0.5));

        let restored = new_registry();
        let mut restored = lock(&restored);
        assert!(restored.apply_archive(&reg.archive_text()).is_empty());
        assert_eq!(live(&restored).snow_mesh(), (2, 1.5, 0.5));

        reg.set("r_snow_tracks", "0").unwrap();
        assert_eq!(live(&reg).snow_mesh(), (2, 1.5, 0.));
        reg.set("r_snow_tracks", "0.5").unwrap();
        reg.set("r_snow_mesh_tracks", "1").unwrap();
        assert_eq!(live(&reg).snow_mesh(), (2, 1.5, 1.));
        reg.set("r_snow_quality", "0").unwrap();
        assert_eq!(live(&reg).snow_mesh(), (0, 0., 0.));
        reg.set("r_snow_quality", "1").unwrap();
        reg.set("g_seasons", "0").unwrap();
        assert_eq!(live(&reg).snow_mesh(), (0, 0., 0.));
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
