//! Client climate. Campaign time owns the clock when present. Surface mass
//! is independent of every presentation switch, including particle density.
use crate::climate_clock::{CalendarSample, ClimateClock};
use crate::climate_temperature::{ClimateTemperature, ThermalConfig, ThermalSample};
use crate::ice::Ice;
mod breath;
use gwe_core::{CVarDef, CVarFlags, CVarKind::*, CVars};
use gwe_render::Renderer;

pub const SNOW_STATE: &str = "g_snow_state";
pub const LEAF_LITTER_STATE: &str = "r_leaf_litter_state";
pub const LEAF_LITTER_SAVE: &str = "r_leaf_litter_save";
const LEAF_LITTER_STATE_BYTES: usize = "v2:".len() + 48;
// Full footprint history plus up to 128 bounded, level-keyed ice marks.
pub const STATE_MAX: usize = 81 * 1024;

pub(crate) fn register(registry: &mut CVars) {
    registry.register(CVarDef::new(
        SNOW_STATE,
        "",
        StrBytes { max_len: STATE_MAX },
        "Saved climate, snow mass, local footprints and water heat (internal, not archived)",
    ));
    registry.register(CVarDef::new(
        LEAF_LITTER_STATE,
        "",
        StrBytes {
            max_len: LEAF_LITTER_STATE_BYTES,
        },
        "Saved coverage and drift of fallen leaves (internal, not archived)",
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
            "g_water_freeze",
            "0",
            Bool,
            "Simulate seasonal cooling and freezing of surface water",
        ),
        ("g_ice_snow_load", "0", Bool, "Track snow on ice and weaken the sheet under its load"),
        (
            "g_ice_support",
            "0",
            Bool,
            "Enable local player support and breakage on seasonal ice",
        ),
        (
            "g_swim",
            "0",
            Bool,
            "Swim on deep water in offline play",
        ),
        (
            "g_swim_depth",
            "1.2",
            Float { min: 0.6, max: 2. },
            "Depth threshold for swimming, metres",
        ),
        (
            "g_swim_speed",
            "2.1",
            Float { min: 0.5, max: 5. },
            "Swimming speed in metres per second",
        ),
        (
            "g_swim_vertical",
            "1.4",
            Float { min: 0.3, max: 4. },
            "Vertical swimming speed in metres per second",
        ),
        (
            "g_swim_npc",
            "0",
            Bool,
            "Swim NPCs in open water and through ice holes in offline play",
        ),
        (
            "g_swim_npc_depth",
            "1.2",
            Float { min: 0.6, max: 2.0 },
            "Minimum water depth for swimming NPCs, metres",
        ),
        (
            "g_swim_npc_speed",
            "1.6",
            Float { min: 0.3, max: 5.0 },
            "Maximum NPC swimming speed in metres per second",
        ),
        (
            "g_swim_npc_vertical",
            "1.4",
            Float { min: 0.3, max: 4.0 },
            "Vertical NPC swimming speed in metres per second",
        ),
        ("g_ice_npc_exit", "1", Bool, "Allow swimming NPCs to climb onto stable ice"),
        ("g_ice_npc_exit_time", "0.8", Float { min: 0.3, max: 3.0 }, "NPC climb time in seconds"),
        ("g_ice_npc_exit_reach", "1.5", Float { min: 0.7, max: 3.0 }, "Horizontal reach of NPC ice exit in metres"),
        ("g_water_current_x", "0", Float { min: -4.0, max: 4.0 }, "Water velocity along world X in metres per second"),
        ("g_water_current_z", "0", Float { min: -4.0, max: 4.0 }, "Water velocity along world Z in metres per second"),
        (
            "g_ice_exit",
            "1",
            Bool,
            "Climb from the water onto intact ice with the jump action",
        ),
        (
            "g_ice_exit_time",
            "0.65",
            Float { min: 0.3, max: 2.0 },
            "Climb duration in seconds",
        ),
        (
            "g_ice_exit_reach",
            "1.15",
            Float { min: 0.65, max: 1.8 },
            "Maximum ice edge reach in metres",
        ),
        (
            "g_buoyancy",
            "0",
            Bool,
            "Use partial submersion for free dynamic props in offline play",
        ),
        (
            "g_buoyancy_density",
            "1",
            Float { min: 0.01, max: 1000.0 },
            "Scale effective prop density for buoyancy only",
        ),
        (
            "g_buoyancy_drag",
            "3",
            Float { min: 0.0, max: 20.0 },
            "Water drag on linear velocity per second",
        ),
        (
            "g_buoyancy_angular_drag",
            "2",
            Float { min: 0.0, max: 20.0 },
            "Water drag on angular velocity per second",
        ),
        (
            "g_ice_npc",
            "1",
            Bool,
            "NPCs can break local ice",
        ),
        (
            "g_ice_npc_kg",
            "80",
            Float { min: 10., max: 300. },
            "Effective ice load for one NPC in kg",
        ),
        (
            "g_ice_npc_budget",
            "64",
            Int { min: 1, max: 512 },
            "NPC ice contact budget per physics step",
        ),
        (
            "g_ice_props",
            "1",
            Bool,
            "Dynamic props can break local ice",
        ),
        (
            "g_ice_prop_scale",
            "1",
            Float { min: 0.1, max: 1000. },
            "Scale prop mass only when loading ice",
        ),
        (
            "g_water_fast",
            "1",
            Bool,
            "Use a compact pair of terrain and water meshes for crowd queries when possible",
        ),
        (
            "g_ice_min_cm",
            "5",
            Float { min: 1., max: 40. },
            "Reference ice thickness for a stationary 80 kg player, cm",
        ),
        (
            "g_ice_load_kg",
            "80",
            Float { min: 10., max: 300. },
            "Effective player mass for local ice contacts, kg",
        ),
        (
            "g_ice_break_radius",
            "1.15",
            Float { min: 0.4, max: 3. },
            "Radius of a local ice failure, metres",
        ),
        (
            "r_ice_snow",
            "1",
            Float { min: 0., max: 2. },
            "Snow cover multiplier on exposed ice, zero hides the cap",
        ),
        (
            "g_ice_heat_exchange",
            "1",
            Float { min: 0., max: 20. },
            "Water heat exchange multiplier, zero pauses freezing and thawing",
        ),
        (
            "g_water_initial_c",
            "4",
            Float { min: 0., max: 30. },
            "Initial water temperature in Celsius, changing it resets the ice",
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
        ("r_snow_drift", "0", Float { min: 0., max: 1. }, "Snow drifts along solid obstacles"),
        ("r_snow_drift_shape", "0", Bool, "Smooth distance-based profile for snow drifts"),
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
            "r_snow_mesh_budget_kib",
            "192",
            Int { min: 0, max: 1024 },
            "Snow geometry upload budget in KiB per frame, zero is unlimited, minimum active budget is 32",
        ),
        (
            "r_cold_breath",
            "1",
            Float { min: 0., max: 2. },
            "First-person visible exhalation below freezing, zero disables",
        ),
        (
            "r_ice_quality",
            "2",
            Int { min: 0, max: 2 },
            "Visual ice quality: 0 hidden, 1 basic, 2 detailed",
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
            "r_season_foliage",
            "1",
            Bool,
            "Change deciduous leaves with the seasonal calendar",
        ),
        (
            "r_season_foliage_strength",
            "1",
            Float { min: 0., max: 1. },
            "Strength of seasonal foliage colour and thinning",
        ),
        (
            "r_winter_branches",
            "0",
            Float { min: 0., max: 1. },
            "Winter leaf loss on living trees, shrubs and cutout LODs",
        ),
        (
            "r_autumn_leaves",
            "1",
            Float { min: 0., max: 1. },
            "Density of windblown leaves during autumn",
        ),
        (
            "r_autumn_leaf_canopy",
            "1",
            Bool,
            "Emit autumn leaves from nearby deciduous canopy geometry",
        ),
        (
            "r_leaf_litter",
            "1",
            Float { min: 0., max: 1. },
            "Ground coverage of fallen autumn leaves",
        ),
        (
            "r_leaf_drift",
            "0",
            Float { min: 0., max: 1. },
            "Strength of local leaf accumulation and wind transport",
        ),
        (
            LEAF_LITTER_SAVE,
            "1",
            Bool,
            "Keep fallen leaves and wind deposition in local saves",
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
    freeze: bool,
    ice_support: bool,
    ice_snow_load: bool,
    water_motion: gwe_render::snow_tracks::WaterMotion,
    ice_min_cm: f32,
    ice_load_kg: f32,
    ice_break_radius: f32,
    ice_snow: f32,
    heat_exchange: f32,
    water_initial_c: f32,
    ice_quality: u8,
    breath_gain: f32,
    slowdown: f32,
    history: usize,
    npc_radius: f32,
    npc_budget: usize,
    compaction: f32,
    relief: f32,
    step_gain: f32,
    quality: u8,
    pub(crate) drift: f32,
    drift_shape: bool,
    mesh_quality: u8,
    mesh_height: f32,
    mesh_tracks: f32,
    mesh_budget_kib: u32,
    particles: f32,
    canopy: f32,
    foliage: f32,
    leaf_litter_strength: f32,
    leaf_drift: f32,
    seasonal_leaves: bool,
    seasonal_leaves_strength: f32,
    winter_branches: f32,
    autumn_leaves: f32,
    autumn_leaf_canopy: bool,
}
impl ClimateSettings {
    pub(crate) fn read(reg: &CVars) -> Self {
        let f = |name, default| {
            reg.get_f32(name)
                .filter(|v| v.is_finite())
                .unwrap_or(default)
        };
        let temp = f("g_temperature_override", -80.);
        let mesh_budget_kib = reg.get_i32("r_snow_mesh_budget_kib").unwrap_or(192) as u32;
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
            freeze: reg.get_bool("g_water_freeze").unwrap_or(false),
            ice_snow_load: reg.get_bool("g_ice_snow_load").unwrap_or(false),
            ice_support: reg.get_bool("g_ice_support").unwrap_or(false),
            water_motion: gwe_render::snow_tracks::WaterMotion {
                swim: reg.get_bool("g_swim").unwrap_or(false).then(|| [
                    f("g_swim_depth", 1.2), f("g_swim_speed", 2.1), f("g_swim_vertical", 1.4),
                ]),
                current: [f("g_water_current_x", 0.), f("g_water_current_z", 0.)],
                npc_exit: (reg.get_bool("g_swim_npc").unwrap_or(false)
                    && reg.get_bool("g_ice_npc_exit").unwrap_or(true)).then(|| [
                    f("g_ice_npc_exit_time", 0.8), f("g_ice_npc_exit_reach", 1.5),
                ]),
                npc_swim: reg.get_bool("g_swim_npc").unwrap_or(false).then(|| [
                    f("g_swim_npc_depth", 1.2), f("g_swim_npc_speed", 1.6), f("g_swim_npc_vertical", 1.4),
                ]),
                ice_exit: (reg.get_bool("g_swim").unwrap_or(false)
                    && reg.get_bool("g_ice_exit").unwrap_or(true)).then(|| [
                    f("g_ice_exit_time", 0.65), f("g_ice_exit_reach", 1.15),
                ]),
                buoyancy: reg.get_bool("g_buoyancy").unwrap_or(false).then(|| [
                    f("g_buoyancy_density", 1.), f("g_buoyancy_drag", 3.), f("g_buoyancy_angular_drag", 2.),
                ]),
                npc_kg: if reg.get_bool("g_ice_npc").unwrap_or(true) { f("g_ice_npc_kg", 80.) } else { 0. },
                npc_budget: reg.get_i32("g_ice_npc_budget").unwrap_or(64) as usize,
                prop_scale: if reg.get_bool("g_ice_props").unwrap_or(true) { f("g_ice_prop_scale", 1.) } else { 0. },
            },
            ice_min_cm: f("g_ice_min_cm", 5.),
            ice_load_kg: f("g_ice_load_kg", 80.),
            ice_break_radius: f("g_ice_break_radius", 1.15),
            ice_snow: f("r_ice_snow", 1.),
            heat_exchange: f("g_ice_heat_exchange", 1.),
            water_initial_c: f("g_water_initial_c", 4.),
            breath_gain: f("r_cold_breath", 1.),
            ice_quality: reg.get_i32("r_ice_quality").unwrap_or(2) as u8,
            slowdown: f("g_snow_slowdown", 0.1),
            history: reg.get_i32("g_snow_history").unwrap_or(512) as usize,
            npc_radius: f("g_snow_npc_radius", 24.),
            npc_budget: reg.get_i32("g_snow_npc_budget").unwrap_or(8) as usize,
            compaction: f("g_snow_compaction", 0.4),
            relief: f("r_snow_tracks", 1.),
            step_gain: f("snd_snow_steps", 1.),
            quality: reg.get_i32("r_snow_quality").unwrap_or(2) as u8,
            drift: f("r_snow_drift", 0.),
            drift_shape: reg.get_bool("r_snow_drift_shape").unwrap_or(false),
            mesh_quality: reg.get_i32("r_snow_mesh").unwrap_or(0) as u8,
            mesh_height: f("r_snow_mesh_height", 1.),
            mesh_tracks: f("r_snow_mesh_tracks", 1.),
            mesh_budget_kib: if mesh_budget_kib == 0 {
                0
            } else {
                mesh_budget_kib.max(32)
            },
            particles: f("r_snow_particles", 1.),
            canopy: f("r_snow_canopy", 0.68),
            foliage: f("r_snow_foliage", 0.85),
            leaf_litter_strength: f("r_leaf_litter", 1.),
            leaf_drift: f("r_leaf_drift", 0.),
            seasonal_leaves: reg.get_bool("r_season_foliage").unwrap_or(true),
            seasonal_leaves_strength: f("r_season_foliage_strength", 1.),
            winter_branches: f("r_winter_branches", 0.),
            autumn_leaves: f("r_autumn_leaves", 1.),
            autumn_leaf_canopy: reg.get_bool("r_autumn_leaf_canopy").unwrap_or(true),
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

// Extra snow beside obstacles. It is sheltered from the weather and
// recedes later than the exposed cover. A level reset seeds only a fraction
// of the configured initial cover.
fn advance_drift(depth: f64, cfg: ClimateSettings, elapsed: f32, reset: bool, flux: f32, air: f32, ground: f32) -> f64 {
    if cfg.drift <= 0. {
        return 0.;
    }
    if reset {
        return (f64::from(cfg.initial) * 0.6).min(15.5);
    }
    let gain = 0.65 * flux.clamp(0., 1.) * cfg.rate;
    let loss = 0.35 * cfg.melt * (0.6 * air.max(0.) + 0.4 * ground.max(0.));
    (depth + f64::from(gain - loss) * f64::from(elapsed.max(0.)) / 3600.).clamp(0., 15.5)
}

// Build a full layer in one in-game hour at the autumn peak. Once the
// drop subsides, the layer takes an in-game day to clear.
#[derive(Clone, Copy, Default)]
pub(crate) struct LeafLitterState {
    coverage: f64,
    // Normalized displacement of deposits, in world X/Z.
    drift: [f64; 2],
}

#[derive(Default)]
struct LeafLitter {
    state: LeafLitterState,
    restored: bool,
}

impl LeafLitter {
    fn restore(&mut self, state: Option<LeafLitterState>) {
        self.state = state.unwrap_or_default();
        self.restored = state.is_some();
    }

    fn snapshot(&self) -> String {
        if self.state.coverage == 0. {
            return String::new();
        }
        let coverage = self.state.coverage.to_bits();
        let [x, z] = self.state.drift;
        if x == 0. && z == 0. {
            format!("v1:{coverage:016x}")
        } else {
            format!("v2:{coverage:016x}{:016x}{:016x}", x.to_bits(), z.to_bits())
        }
    }

    fn advance(&mut self, now: &CalendarSample, autumn: f32, underground: bool, wind: [f64; 2]) {
        // The first calendar sample establishes the clock after a slot load.
        if std::mem::take(&mut self.restored) {
            return;
        }
        if now.reset {
            self.state = Default::default();
        } else if !underground {
            let falling = ((f64::from(autumn) - 0.45) / 0.55).clamp(0., 1.);
            let per_second = falling / 3600. - (1. - falling) / 86_400.;
            let elapsed = f64::from(now.elapsed);
            self.state.coverage = (self.state.coverage + per_second * elapsed).clamp(0., 1.);
            let speed = wind[0].hypot(wind[1]);
            if self.state.coverage == 0. {
                self.state.drift = [0.; 2];
            } else if speed > 0.001 {
                // In calm weather deposits stay where the previous wind left them.
                let blend = -(-elapsed * speed / 240.).exp_m1();
                for (offset, target) in self.state.drift.iter_mut().zip(wind) {
                    *offset += (target - *offset) * blend;
                }
            }
        }
    }

    fn visible(&self, strength: f32, underground: bool) -> f32 {
        if underground { 0. } else { self.state.coverage as f32 * strength }
    }
}

fn leaf_drift_wind(direction: f32, velocity: f32) -> [f64; 2] {
    if !direction.is_finite() || !velocity.is_finite() {
        return [0.; 2];
    }
    let speed = (f64::from(velocity) / 20.).clamp(0., 1.);
    let (z, x) = f64::from(direction).to_radians().sin_cos();
    [x * speed, z * speed]
}

pub(crate) fn parse_leaf_litter_snapshot(text: &str) -> Option<LeafLitterState> {
    let (version, bits) = text.split_once(':')?;
    let read = |hex: &str| Some(f64::from_bits(u64::from_str_radix(hex, 16).ok()?));
    if !bits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let (coverage, drift) = match (version, bits.len()) {
        ("v1", 16) => (read(bits)?, [0.; 2]),
        ("v2", 48) => (read(&bits[..16])?, [read(&bits[16..32])?, read(&bits[32..])?]),
        _ => return None,
    };
    let [x, z] = drift;
    ((0.0..=1.0).contains(&coverage) && x.hypot(z) <= 1. + 1e-12)
        .then_some(LeafLitterState { coverage, drift })
}

struct Resume {
    water: f64,
    drift_cm: Option<f64>,
    ground: f32,
    year: f64,
    marks: String,
    ice: Option<WaterHeat>,
    damage: String,
}

struct WaterHeat {
    initial_c: f32,
    ice: Ice,
}

fn encode_snapshot(
    water: f64,
    ground: f32,
    year: f64,
    marks: &str,
    ice: Option<&WaterHeat>,
    damage: &str,
    drift_cm: Option<f64>,
) -> String {
    let state = if let Some(heat) = ice {
        let initial = heat.initial_c;
        let energy = heat.ice.snapshot();
        if damage.is_empty() {
            format!("v2;{water};{ground};{year};{marks};{initial};{energy}")
        } else {
            format!("v3;{water};{ground};{year};{marks};{initial};{energy};{damage}")
        }
    } else {
        format!("v1;{water};{ground};{year};{marks}")
    };
    if let Some(depth) = drift_cm {
        format!("v4;{depth};{state}")
    } else {
        state
    }
}

fn parse_snapshot(src: &str) -> Option<Resume> {
    if src.len() > STATE_MAX {
        return None;
    }
    let (drift_cm, src) = if let Some(data) = src.strip_prefix("v4;") {
        let (depth, state) = data.split_once(';')?;
        let depth = depth.parse::<f64>().ok()?;
        if !(0.0..=15.5).contains(&depth) {
            return None;
        }
        (Some(depth), state)
    } else {
        (None, src)
    };
    let mut fields = src.split(';');
    let version = fields.next()?;
    let water = fields.next()?.parse::<f64>().ok()?;
    let ground = fields.next()?.parse::<f32>().ok()?;
    let year = fields.next()?.parse::<f64>().ok()?;
    let marks = fields.next()?;
    let ice = match version {
        "v1" => None,
        "v2" | "v3" => {
            let initial_c = fields.next()?.parse::<f32>().ok()?;
            if !(0.0..=30.0).contains(&initial_c) {
                return None;
            }
            Some(WaterHeat {
                initial_c,
                ice: Ice::restore(fields.next()?)?,
            })
        }
        _ => return None,
    };
    let damage = if version == "v3" {
        let data = fields.next()?;
        if data.is_empty() || !gwe_render::snow_tracks::SnowTracks::valid_ice_snapshot(data) {
            return None;
        }
        data
    } else {
        ""
    };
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
        drift_cm,
        ground,
        year,
        marks: marks.to_owned(),
        damage: damage.to_owned(),
        ice,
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
    drift_cm: f64,
    leaf_litter: LeafLitter,
    water_heat: Option<WaterHeat>,
    face: breath::FaceCover,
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
        let litter = if reg.get_bool(LEAF_LITTER_SAVE).unwrap_or(false) {
            reg.get(LEAF_LITTER_STATE).and_then(parse_leaf_litter_snapshot)
        } else {
            None
        };
        self.leaf_litter.restore(litter);
        if force || self.pending.is_some() {
            self.clock = Default::default();
            self.snow = Default::default();
            self.drift_cm = 0.;
            self.water_heat = None;
            self.tracks.reset_ice();
            if let Some(saved) = &self.pending {
                self.tracks.restore_ice(&saved.damage);
            }
            self.thermal = None;
            self.tracks.update(0., 0., 0., 0., true);
        }
    }

    fn configure_motion(&self, cfg: ClimateSettings, underground: bool) {
        let mut motion = cfg.water_motion;
        if underground {
            motion = Default::default();
        } else if !(cfg.enabled && cfg.freeze && cfg.ice_support) {
            // Open-water motion is independent of the seasonal model.
            motion.npc_kg = 0.;
            motion.prop_scale = 0.;
            motion.ice_exit = None;
            motion.npc_exit = None;
            if motion.npc_swim.is_none() {
                motion.npc_budget = 0;
            }
        }
        self.tracks.configure_water_motion(motion);
    }

    /// The player can enter the water before the first weather frame.
    /// Restore the support plane now, without advancing the calendar or heat.
    pub(super) fn prime_ice(&mut self, cvars: &gwe_core::SharedCVars, underground: bool) {
        if self.primed && self.pending.is_none() && !self.tracks.travel_pending() {
            return;
        }
        self.load(cvars, false);
        let cfg = ClimateSettings::read(&crate::cvars_app::lock(cvars));
        self.configure_motion(cfg, underground);
        if !cfg.enabled || !cfg.freeze || !cfg.ice_support || underground {
            return;
        }
        let heat = self.pending.as_ref().and_then(|saved| saved.ice.as_ref())
            .or(self.water_heat.as_ref())
            .filter(|heat| heat.initial_c == cfg.water_initial_c);
        let (cm, load) = heat.map_or(([0.; 3], 0.), |heat| {
            if cfg.ice_snow_load {
                (heat.ice.bearing_thickness_cm(), heat.ice.snow_cm())
            } else {
                (heat.ice.thickness_cm(), 0.)
            }
        });
        self.tracks.configure_ice_with_snow(
            cm, 0., 0., cfg.ice_min_cm, cfg.ice_load_kg, cfg.ice_break_radius, load,
        );
    }

    pub fn sync(&self, cvars: &gwe_core::SharedCVars) {
        if !self.primed {
            return;
        }
        let mut reg = crate::cvars_app::lock(cvars);
        let cfg = ClimateSettings::read(&reg);
        let litter = if cfg.enabled && reg.get_bool(LEAF_LITTER_SAVE).unwrap_or(false) {
            self.leaf_litter.snapshot()
        } else {
            String::new()
        };
        if let Err(e) = reg.set(LEAF_LITTER_STATE, &litter) {
            log::warn!("leaf litter save failed: {e}");
        }
        let keep_heat = |heat: &&WaterHeat| {
            cfg.enabled && cfg.freeze && heat.initial_c == cfg.water_initial_c
        };
        let state = if let Some(saved) = &self.pending {
            if saved.ice.is_none() || saved.ice.as_ref().filter(keep_heat).is_some() {
                return;
            }
            encode_snapshot(saved.water, saved.ground, saved.year, &saved.marks, None, "", saved.drift_cm)
        } else if let Some(sample) = &self.thermal {
            encode_snapshot(
                self.snow.water_mm,
                sample.ground,
                self.clock.year_seconds,
                &self.tracks.snapshot(),
                self.water_heat.as_ref().filter(keep_heat),
                &self.tracks.ice_snapshot(),
                self.settings.filter(|cfg| cfg.drift > 0.).map(|_| self.drift_cm),
            )
        } else {
            String::new()
        };
        if let Err(e) = reg.set(SNOW_STATE, &state) {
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
        self.configure_motion(cfg, renderer.is_underground());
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
            renderer.set_seasonal_leaves([0.; 4], 0.);
            renderer.set_autumn_leaves(0.);
            renderer.set_leaf_litter(0.);
            renderer.set_leaf_drift(0.);
            renderer.set_leaf_deposition_offset([0.; 2]);
            renderer.set_snowfall(0., 1.);
            renderer.set_snow_cover(0., 0, 0., 0.);
            renderer.set_snow_drift(0.);
            renderer.set_snow_drift_shape(false);
            renderer.set_water_ice([0.; 3], 0);
            renderer.set_ice_surface(0., &[]);
            self.tracks.reset_ice();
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
        let rain = renderer.rain();
        let wind = if cfg.leaf_drift > 0. {
            leaf_drift_wind(rain.wind_direction, rain.wind_velocity)
        } else {
            [0.; 2]
        };
        self.leaf_litter.advance(now, thermal.season[3], underground, wind);
        renderer.set_leaf_deposition_offset(self.leaf_litter.state.drift.map(|v| v as f32));
        renderer.set_leaf_litter(self.leaf_litter.visible(cfg.leaf_litter_strength, underground));
        renderer.set_leaf_drift(if underground { 0. } else { cfg.leaf_drift });
        let leaves_strength = if underground || !cfg.seasonal_leaves {
            0.
        } else {
            cfg.seasonal_leaves_strength
        };
        renderer.set_winter_leaves(thermal.season, leaves_strength, cfg.winter_branches);
        renderer.set_autumn_leaf_canopy(cfg.autumn_leaf_canopy);
        renderer.set_autumn_leaves(if underground { 0. } else { thermal.season[3] * cfg.autumn_leaves });
        self.flux = if underground { 0. } else { density };
        let solid = thermal.snow_fraction;
        let reset = now.reset || self.snow.initial != Some(cfg.initial);
        let saved = self.pending.take();
        if let Some(saved) = &saved {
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
        if let Some(depth) = saved.as_ref().and_then(|saved| saved.drift_cm) {
            self.drift_cm = depth;
        } else if !underground {
            self.drift_cm = advance_drift(
                self.drift_cm, cfg, now.elapsed, reset || saved.is_some(),
                self.flux * solid, thermal.air, thermal.ground,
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
        let ice_elapsed = if underground || saved.is_some() {
            0.
        } else {
            now.elapsed
        };
        if let Some(saved) = saved {
            self.tracks.restore(&saved.marks);
            self.water_heat = saved.ice;
        }
        self.update_water_heat(cfg, ice_elapsed, thermal.air, self.flux * solid);
        // Graphics settings never change the player's footing. Keep the
        // low-cost film visible if an otherwise invisible floor is enabled.
        let quality = cfg.ice_quality.max(u8::from(cfg.ice_support));
        let (ice_cm, ice_quality) = self.visible_ice(underground, quality);
        let (snow, stress) = if cfg.ice_snow_load {
            self.water_heat.as_ref().map_or((0., 0.), |heat| (heat.ice.snow_cm(), heat.ice.fatigue()))
        } else {
            (self.snow.water_mm as f32, 0.)
        };
        self.tracks.configure_ice_with_snow(
            ice_cm, thermal.air, ice_elapsed * cfg.heat_exchange,
            if cfg.ice_support && cfg.freeze && !underground { cfg.ice_min_cm } else { 0. },
            cfg.ice_load_kg, cfg.ice_break_radius,
            if cfg.ice_snow_load { snow } else { 0. },
        );
        renderer.set_water_ice(ice_cm, ice_quality);
        if ice_quality > 0 && ice_cm.iter().any(|&v| v > 0.) {
            let snow = if cfg.quality > 0 { snow * cfg.ice_snow } else { 0. };
            let marks = self.tracks.ice_damage();
            renderer.set_loaded_ice_surface(snow, &marks, stress);
        }
        renderer.set_snowfall(solid, cfg.particles);
        renderer.set_snow_drift(if underground || cfg.quality == 0 {
            0.
        } else {
            self.drift_cm as f32 * cfg.drift
        });
        renderer.set_snow_drift_shape(cfg.drift_shape);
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
        renderer.set_snow_mesh_budget(cfg.mesh_budget_kib);
        renderer.set_snow_mesh(quality, height, tracks);
        self.thermal = Some(thermal);
        if underground {
            0.
        } else {
            1. - solid
        }
    }

    fn update_water_heat(&mut self, cfg: ClimateSettings, elapsed: f32, air: f32, solid_flux: f32) {
        if !cfg.freeze {
            if self.water_heat.take().is_some() {
                self.tracks.reset_ice();
            }
        } else if let Some(heat) = self
            .water_heat
            .as_mut()
            .filter(|heat| heat.initial_c == cfg.water_initial_c)
        {
            let thawing = elapsed > 0. && air > 0. && heat.ice.thickness_cm().iter().any(|&v| v > 0.);
            if cfg.ice_snow_load {
                if elapsed > 0. {
                    heat.ice.advance_snow_load(elapsed, air, cfg.heat_exchange, solid_flux * cfg.rate, cfg.melt);
                }
            } else {
                heat.ice.clear_snow_load();
                heat.ice.advance(elapsed, air, cfg.heat_exchange, self.snow.water_mm as f32);
            }
            if thawing && heat.ice.thickness_cm() == [0.; 3] {
                self.tracks.reset_ice();
            }
        } else {
            self.tracks.reset_ice();
            self.water_heat = Some(WaterHeat {
                initial_c: cfg.water_initial_c,
                ice: Ice::new(cfg.water_initial_c),
            });
        }
    }

    fn visible_ice(&self, underground: bool, quality: u8) -> ([f32; 3], u8) {
        match &self.water_heat {
            Some(heat) if !underground && quality > 0 => {
                let cm = if self.settings.is_some_and(|cfg| cfg.ice_snow_load) {
                    heat.ice.bearing_thickness_cm()
                } else {
                    heat.ice.thickness_cm()
                };
                (cm, quality)
            }
            _ => ([0.; 3], 0),
        }
    }

    pub fn summary(&self) -> Option<String> {
        let now = self.calendar.as_ref()?;
        let s = self.thermal.as_ref()?;
        let (npc_contacts, pages, player_marks, gpu_marks) = self.tracks.history_stats();
        let (contacts, marks, uploads) = self.tracks.stats();
        let mut summary = format!("climate: day {} hour {:.4} air {:.3} ground {:.3} rain {:.4} snow {:.4} depth_cm {:.5} seasons {:.3}/{:.3}/{:.3}/{:.3} contacts {contacts} marks {marks} uploads {uploads} npc_contacts {npc_contacts} pages {pages} player_marks {player_marks} gpu_marks {gpu_marks}",
            now.day.floor(),now.hour,s.air,s.ground,self.flux*(1.-s.snow_fraction),self.flux*s.snow_fraction,
            self.snow.water_mm,s.season[0],s.season[1],s.season[2],s.season[3]);
        if let Some(heat) = &self.water_heat {
            use std::fmt::Write;
            let [shallow_c, middle_c, deep_c] = heat.ice.temperature_c();
            let [shallow_cm, middle_cm, deep_cm] = heat.ice.thickness_cm();
            let [near, mid, deep] = heat.ice.reference_cover();
            let hours = now.elapsed / 3600.;
            write!(summary, " water_shallow_c {shallow_c:.5} water_middle_c {middle_c:.5} water_deep_c {deep_c:.5} ice_shallow_cm {shallow_cm:.5} ice_middle_cm {middle_cm:.5} ice_deep_cm {deep_cm:.5} ice_ref_shallow {near:.4} ice_ref_middle {mid:.4} ice_ref_deep {deep:.4} step_hours {hours:.6}").unwrap();
        }
        Some(summary)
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
    fn snow_snapshot_preserves_drift_and_reads_legacy_state() {
        for depth in [0., 3.125, 15.5] {
            let state = encode_snapshot(9., -2., 1200., "", None, "", Some(depth));
            let saved = parse_snapshot(&state).unwrap();
            assert_eq!(saved.drift_cm, Some(depth));
            assert_eq!(saved.water, 9.);
        }
        let heat = WaterHeat { initial_c: 3., ice: Ice::new(3.) };
        let state = encode_snapshot(9., -2., 1200., "", Some(&heat), "", Some(4.));
        let saved = parse_snapshot(&state).unwrap();
        assert_eq!(saved.drift_cm, Some(4.));
        assert_eq!(saved.ice.unwrap().initial_c, 3.);
        assert_eq!(parse_snapshot("v1;9;-2;1200;").unwrap().drift_cm, None);
        for depth in ["-0.1", "15.6", "NaN", "inf"] {
            assert!(parse_snapshot(&format!("v4;{depth};v1;9;-2;1200;")).is_none());
        }
    }

    #[test]
    fn drift_shape_is_opt_in() {
        let cvars = new_registry();
        let mut reg = lock(&cvars);
        assert!(!ClimateSettings::read(&reg).drift_shape);
        reg.set("r_snow_drift_shape", "1").unwrap();
        assert!(ClimateSettings::read(&reg).drift_shape);
    }

    #[test]
    fn drifts_accumulate_and_melt_after_open_snow() {
        let mut cfg = settings();
        assert_eq!(advance_drift(6., cfg, 3600., false, 1., -5., -2.), 0.);
        cfg.drift = 1.;
        let cold = advance_drift(0., cfg, 3600., false, 1., -5., -2.);
        let thaw = advance_drift(cold, cfg, 3600., false, 0., 5., 5.);
        assert!(cold > thaw && thaw > 0.);
        assert_eq!(advance_drift(thaw, cfg, 86400., false, 0., 5., 5.), 0.);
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
            ("r_season_foliage_strength", "-0.01"),
            ("r_season_foliage_strength", "1.01"),
            ("r_leaf_litter", "-0.01"),
            ("r_leaf_litter", "1.01"),
            ("r_leaf_drift", "-0.01"),
            ("r_leaf_drift", "1.01"),
            ("r_snow_canopy", "1.2"),
        ] {
            assert!(reg.set(k, v).is_err(), "{k}");
        }
        assert_eq!(defaults, ClimateSettings::read(&reg));
        reg.set("g_seasons", "1").unwrap();
        reg.set("g_temperature_override", "-5").unwrap();
        let live = crate::weather_app::WeatherRuntimeCvars::from_cvars(&reg).climate;
        assert!(live.enabled && live.seasonal_leaves);
        assert_eq!(live.override_c, Some(-5.));
        assert_eq!(live.seasonal_leaves_strength, 1.);
        assert_eq!(live.winter_branches, 0.);
        assert_eq!(live.leaf_drift, 0.);
    }

    #[test]
    fn leaf_litter_accumulates_and_clears_with_calendar_time() {
        let mut layer = LeafLitter::default();
        let mut time = CalendarSample { day: 285., hour: 12., elapsed: 900., reset: false };
        layer.advance(&time, 1., false, [0.; 2]);
        assert_eq!(layer.visible(1., false), 0.25);
        assert_eq!(layer.visible(0.5, false), 0.125);
        assert_eq!(layer.visible(0., false), 0.);
        layer.advance(&time, 1., true, [0.; 2]);
        assert_eq!(layer.visible(1., false), 0.25);
        assert_eq!(layer.visible(1., true), 0.);

        time.elapsed = 3600.;
        layer.advance(&time, 1., false, [0.; 2]);
        assert_eq!(layer.visible(1., false), 1.);
        time.elapsed = 43_200.;
        layer.advance(&time, 0., false, [0.; 2]);
        assert_eq!(layer.visible(1., false), 0.5);
        time.reset = true;
        layer.advance(&time, 1., false, [0.; 2]);
        assert_eq!(layer.visible(1., false), 0.);
    }

    #[test]
    fn leaf_litter_restore_survives_first_calendar_reset() {
        let mut layer = LeafLitter::default();
        layer.restore(parse_leaf_litter_snapshot("v1:3fd8000000000000"));
        let mut time = CalendarSample {
            day: 285.,
            hour: 12.,
            elapsed: 0.,
            reset: true,
        };
        layer.advance(&time, 1., false, [0.; 2]);
        assert_eq!(layer.visible(1., false), 0.375);
        time.reset = false;
        time.elapsed = 900.;
        layer.advance(&time, 1., false, [0.; 2]);
        assert_eq!(layer.visible(1., false), 0.625);
        time.reset = true;
        layer.advance(&time, 1., false, [0.; 2]);
        assert_eq!(layer.visible(1., false), 0.);
    }

    #[test]
    fn leaf_deposition_moves_gradually_and_survives_reload_in_calm_weather() {
        let mut layer = LeafLitter::default();
        let mut time = CalendarSample { day: 285., hour: 12., elapsed: 240., reset: false };
        let wind = leaf_drift_wind(90., 20.);
        assert!(wind[0].abs() < 1e-12);
        assert_eq!(wind[1], 1.);
        assert_eq!(leaf_drift_wind(0., 0.), [0.; 2]);
        assert_eq!(leaf_drift_wind(f32::NAN, 20.), [0.; 2]);

        layer.advance(&time, 1., false, wind);
        assert!((0.6..0.7).contains(&layer.state.drift[1]));
        let snapshot = layer.snapshot();
        assert!(snapshot.starts_with("v2:"));

        let mut resumed = LeafLitter::default();
        resumed.restore(parse_leaf_litter_snapshot(&snapshot));
        time.reset = true;
        resumed.advance(&time, 1., false, [-1., 0.]);
        assert_eq!(resumed.snapshot(), snapshot);

        time.reset = false;
        resumed.advance(&time, 1., false, [0.; 2]);
        assert_eq!(resumed.state.drift, layer.state.drift);
        resumed.advance(&time, 1., true, [-1., 0.]);
        assert_eq!(resumed.state.drift, layer.state.drift);
        resumed.advance(&time, 1., false, [-1., 0.]);
        assert!((-0.7..-0.6).contains(&resumed.state.drift[0]));
        assert!(resumed.state.drift[1] > 0.);
        assert!(resumed.state.drift[1] < layer.state.drift[1]);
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
    fn ice_and_mesh_budget_cvars_validate_and_archive() {
        let registry = new_registry();
        let mut reg = lock(&registry);
        let defaults = ClimateSettings::read(&reg);
        assert!(!defaults.freeze);
        assert_eq!(defaults.heat_exchange, 1.);
        assert!(!defaults.ice_support);
        assert!(defaults.water_motion.swim.is_none());
        assert_eq!(defaults.ice_snow, 1.);
        assert_eq!(defaults.ice_min_cm, 5.);
        assert_eq!(defaults.ice_load_kg, 80.);
        assert_eq!(defaults.ice_break_radius, 1.15);
        assert_eq!(defaults.water_initial_c, 4.);
        assert_eq!(defaults.ice_quality, 2);
        assert_eq!(defaults.mesh_budget_kib, 192);
        for (name, value) in [
            ("g_water_freeze", "2"),
            ("g_ice_support", "2"),
            ("g_swim_npc", "2"),
            ("g_swim_npc_depth", "0.59"),
            ("g_swim_npc_speed", "5.1"),
            ("g_swim_npc_vertical", "0.2"),
            ("g_ice_npc_exit", "2"),
            ("g_ice_npc_exit_time", "0.1"),
            ("g_ice_npc_exit_reach", "4"),
            ("g_water_current_x", "5"),
            ("g_water_current_z", "5"),
            ("g_swim_sound", "2"),
            ("g_swim_sound_volume", "1.2"),
            ("g_ice_exit", "-1"),
            ("g_ice_exit_time", "0.29"),
            ("g_ice_exit_reach", "1.9"),
            ("g_buoyancy", "2"),
            ("g_buoyancy_density", "0.009"),
            ("g_buoyancy_drag", "-1"),
            ("g_buoyancy_angular_drag", "21"),
            ("g_ice_npc", "3"),
            ("g_ice_npc_kg", "0"),
            ("g_ice_npc_budget", "513"),
            ("g_ice_props", "2"),
            ("g_ice_prop_scale", "0"),
            ("g_swim", "-1"),
            ("g_swim_depth", "0.5"),
            ("g_swim_speed", "5.5"),
            ("g_swim_vertical", "4.5"),
            ("g_ice_min_cm", "0.5"),
            ("g_ice_load_kg", "301"),
            ("g_ice_break_radius", "0.399"),
            ("r_ice_snow", "2.01"),
            ("g_ice_heat_exchange", "-0.01"),
            ("g_ice_heat_exchange", "20.01"),
            ("g_ice_heat_exchange", "NaN"),
            ("g_water_initial_c", "-0.01"),
            ("g_water_initial_c", "30.01"),
            ("g_water_initial_c", "inf"),
            ("r_cold_breath", "2.1"),
            ("r_ice_quality", "3"),
            ("r_ice_quality", "1.5"),
            ("r_snow_mesh_budget_kib", "-1"),
            ("r_snow_mesh_budget_kib", "1025"),
        ] {
            assert!(reg.set(name, value).is_err(), "{name} = {value}");
        }
        assert_eq!(defaults, ClimateSettings::read(&reg));
        for (name, value) in [
            ("g_water_freeze", "1"),
            ("g_ice_heat_exchange", "20"),
            ("g_ice_support", "1"),
            ("g_swim", "1"),
            ("g_swim_depth", "0.8"),
            ("g_swim_speed", "2.6"),
            ("g_swim_vertical", "0.9"),
            ("g_ice_npc_kg", "113"),
            ("g_ice_npc_budget", "12"),
            ("g_ice_prop_scale", "70"),
            ("g_ice_min_cm", "8"),
            ("g_ice_load_kg", "120"),
            ("g_ice_break_radius", "0.8"),
            ("r_ice_snow", "0.5"),
            ("g_water_initial_c", "0"),
            ("r_ice_quality", "1"),
            ("r_snow_mesh_budget_kib", "1"),
        ] {
            reg.set(name, value).unwrap();
        }
        let live = ClimateSettings::read(&reg);
        assert!(live.freeze);
        assert_eq!(live.water_motion.swim, Some([0.8, 2.6, 0.9]));
        assert_eq!(live.water_motion.npc_kg, 113.);
        assert_eq!(live.water_motion.npc_budget, 12);
        assert_eq!(live.water_motion.prop_scale, 70.);
        let runtime = ClimateRuntime::default();
        runtime.configure_motion(live, false);
        assert_eq!(runtime.tracks.swim_settings(), live.water_motion.swim);
        runtime.configure_motion(live, true);
        assert_eq!(runtime.tracks.water_motion(), Default::default());
        assert_eq!(live.heat_exchange, 20.);
        assert_eq!(live.water_initial_c, 0.);
        assert_eq!(live.ice_quality, 1);
        assert_eq!(live.mesh_budget_kib, 32);
        let restored = new_registry();
        let mut restored = lock(&restored);
        assert!(restored.apply_archive(&reg.archive_text()).is_empty());
        assert_eq!(live, ClimateSettings::read(&restored));
        restored.set("r_snow_mesh_budget_kib", "0").unwrap();
        assert_eq!(ClimateSettings::read(&restored).mesh_budget_kib, 0);
    }

    #[test]
    fn water_controls_are_independent_and_pause_underground() {
        let reg = new_registry();
        let rt = ClimateRuntime::default();
        let mut reg = crate::cvars_app::lock(&reg);
        let configure = |reg: &CVars, underground| {
            rt.configure_motion(ClimateSettings::read(reg), underground);
            rt.tracks.water_motion()
        };
        assert_eq!(configure(&reg, false), Default::default());
        reg.set("g_swim_npc", "1").unwrap();
        reg.set("g_ice_npc_budget", "13").unwrap();
        let npc = configure(&reg, false);
        assert!(npc.swim.is_none() && npc.buoyancy.is_none() && npc.ice_exit.is_none());
        assert_eq!(npc.npc_swim, Some([1.2, 1.6, 1.4]));
        assert_eq!((npc.npc_budget, npc.npc_kg), (13, 0.));
        reg.set("g_buoyancy", "1").unwrap();
        reg.set("g_swim", "1").unwrap();
        reg.set("g_water_current_z", "-1").unwrap();
        let warm = configure(&reg, false);
        assert_eq!(warm.buoyancy, Some([1., 3., 2.]));
        assert!(warm.ice_exit.is_none() && warm.npc_exit.is_none());
        assert_eq!(warm.current, [0., -1.]);
        for key in ["g_seasons", "g_water_freeze", "g_ice_support"] {
            reg.set(key, "1").unwrap();
        }
        let cold = configure(&reg, false);
        assert_eq!(cold.ice_exit, Some([0.65, 1.15]));
        assert_eq!(cold.npc_exit, Some([0.8, 1.5]));
        assert_eq!(cold.npc_kg, 80.);
        assert_eq!(configure(&reg, true), Default::default());
        assert_eq!(configure(&reg, false), cold);
        reg.set("g_ice_exit", "0").unwrap();
        reg.set("g_ice_npc", "0").unwrap();
        reg.set("g_ice_props", "0").unwrap();
        let no_load = configure(&reg, false);
        assert!(no_load.ice_exit.is_none());
        assert_eq!((no_load.npc_kg, no_load.prop_scale), (0., 0.));
        assert_eq!(no_load.npc_swim, cold.npc_swim);
        assert_eq!(no_load.buoyancy, warm.buoyancy);
    }

    #[test]
    fn water_heat_live_settings_preserve_or_reset_the_model() {
        let mut cfg = settings();
        cfg.freeze = true;
        let mut rt = ClimateRuntime::default();
        rt.update_water_heat(cfg, 0., -30., 0.);
        rt.update_water_heat(cfg, 86_400., -30., 0.);
        let (thickness, _) = rt.visible_ice(false, cfg.ice_quality);
        assert!(thickness[0] > 0.);
        assert_eq!(rt.visible_ice(true, cfg.ice_quality), ([0.; 3], 0));
        assert_eq!(rt.visible_ice(false, 0), ([0.; 3], 0));
        cfg.ice_quality = 1;
        cfg.heat_exchange = 0.;
        rt.update_water_heat(cfg, 86_400., 20., 0.);
        assert_eq!(rt.visible_ice(false, cfg.ice_quality), (thickness, 1));
        cfg.water_initial_c = 8.;
        rt.update_water_heat(cfg, 86_400., -30., 0.);
        assert_eq!(rt.visible_ice(false, cfg.ice_quality).0, [0.; 3]);
        assert_eq!(rt.water_heat.as_ref().unwrap().ice.temperature_c(), [8.; 3]);
        cfg.freeze = false;
        rt.update_water_heat(cfg, 0., -30., 0.);
        assert!(rt.water_heat.is_none());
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
