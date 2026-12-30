//! Fixed-step actor exertion and continuous fields from compiled spawn geometry.
use crate::player::{GroundEffort, MovementEffort, PlayerInput, PlayerSystem};
use std::collections::BTreeMap;
use std::sync::Arc;

use glam::{EulerRot, Mat3, Vec3};
use gwe_alife::spawn::{SpawnFile, TriggerShape};
use gwe_configs::ConfigDb;
use gwe_lua_api::{ConditionRates, SharedActor, SharedItems};
use gwe_net_session::player_clock::FIXED_HZ;

const CELL_METRES: f32 = 16.0;
const MAX_CELLS: i64 = 256;
type Cell = (i32, i32);

struct Field {
    origin: Vec3,
    inverse_rotation: Mat3,
    shapes: Vec<TriggerShape>,
    power: f64,
    attenuation: f32,
    effect: FieldEffect,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldEffect {
    Radiation,
    Physical,
    Psychic,
}

impl FieldEffect {
    fn from_zone(class: &str, hit_type: Option<&str>) -> Option<Self> {
        match (class, hit_type) {
            (_, Some("radiation")) => Some(Self::Radiation),
            ("ZS_RADIO", Some("burn" | "chemical_burn")) => Some(Self::Physical),
            ("ZS_RADIO", Some("telepatic")) => Some(Self::Psychic),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Exposure {
    radiation: f64,
    physical: f64,
    psychic: f64,
}

impl Field {
    fn dose_per_second(&self, position: Vec3) -> f64 {
        let local = self.inverse_rotation * (position - self.origin);
        let strength = self
            .shapes
            .iter()
            .map(|shape| match shape {
                TriggerShape::Sphere(center, radius) => {
                    let fraction = local.distance(Vec3::from_array(*center)) / radius;
                    if fraction <= 1.0 {
                        (1.0 - self.attenuation * fraction * fraction).max(0.0)
                    } else {
                        0.0
                    }
                }
                TriggerShape::Box(_) => {
                    if gwe_headless::travel_volume::contains(shape, local) {
                        1.0
                    } else {
                        0.0
                    }
                }
            })
            .fold(0.0, f32::max);
        self.power * f64::from(strength)
    }
}

#[derive(Default)]
pub(super) struct Fields {
    fields: Vec<Field>,
    cells: BTreeMap<Cell, Vec<usize>>,
    large: Vec<usize>,
}

fn cell(position: Vec3) -> Cell {
    (
        (position.x / CELL_METRES).floor() as i32,
        (position.z / CELL_METRES).floor() as i32,
    )
}

fn number(configs: &ConfigDb, section: &str, key: &str) -> Option<f32> {
    configs
        .value(section, key)?
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
}

impl Fields {
    pub(super) fn from_spawn(configs: &ConfigDb, spawn: &SpawnFile) -> Self {
        let mut index = Self::default();
        for object in &spawn.objects {
            let Some(zone) = configs.zones().get(&object.section) else {
                continue;
            };
            let Some(effect) = FieldEffect::from_zone(&zone.class, zone.hit_type.as_deref()) else {
                continue;
            };
            let Some(geometry) = spawn.zone_geometry.get(&object.spawn_id) else {
                continue;
            };
            // Scheduled fields need the campaign phase and an enable/disable state.
            if geometry.enabled_seconds != 0 && geometry.disabled_seconds != 0 {
                continue;
            }
            let power =
                number(configs, &object.section, "max_start_power").unwrap_or(geometry.max_power);
            let scale = zone.radius.unwrap_or(1.0);
            let origin = Vec3::from_array(object.position);
            let [x, y, z] = object.angle;
            let rotation = Mat3::from_euler(EulerRot::YXZ, -y, -x, -z);
            if !power.is_finite() || power <= 0.0 || !origin.is_finite() || !rotation.is_finite() || !(scale > 0.0) {
                continue;
            }
            let mut min = Vec3::splat(f32::INFINITY);
            let mut max = Vec3::splat(f32::NEG_INFINITY);
            let mut shapes = geometry.shapes.clone();
            for shape in &mut shapes {
                let (center, extent) = match shape {
                    TriggerShape::Sphere(center, radius) => {
                        *radius *= scale;
                        (
                            origin + rotation * Vec3::from_array(*center),
                            Vec3::splat(*radius),
                        )
                    }
                    TriggerShape::Box([x, y, z, center]) => {
                        let extent = [x, y, z]
                            .into_iter()
                            .map(|basis| (rotation * Vec3::from_array(*basis)).abs() * 0.5)
                            .sum();
                        (origin + rotation * Vec3::from_array(*center), extent)
                    }
                };
                min = min.min(center - extent);
                max = max.max(center + extent);
            }
            if !min.is_finite() || !max.is_finite() {
                continue;
            }
            let attenuation = number(configs, &object.section, "attenuation")
                .unwrap_or(1.0)
                .max(0.0);
            index.insert(
                Field {
                    origin,
                    inverse_rotation: rotation.transpose(),
                    shapes,
                    power: f64::from(power),
                    attenuation,
                    effect,
                },
                min,
                max,
            );
        }
        index
    }

    fn insert(&mut self, field: Field, min: Vec3, max: Vec3) {
        let id = self.fields.len();
        self.fields.push(field);
        let (x0, z0) = cell(min);
        let (x1, z1) = cell(max);
        let width = i64::from(x1) - i64::from(x0) + 1;
        let depth = i64::from(z1) - i64::from(z0) + 1;
        if width.saturating_mul(depth) > MAX_CELLS {
            self.large.push(id);
        } else {
            for x in x0..=x1 {
                for z in z0..=z1 {
                    self.cells.entry((x, z)).or_default().push(id);
                }
            }
        }
    }

    fn exposure_per_second(&self, position: Vec3) -> Exposure {
        let mut exposure = Exposure::default();
        if !position.is_finite() {
            return exposure;
        }
        let candidates = self.cells
            .get(&cell(position))
            .into_iter()
            .flatten()
            .chain(&self.large);
        for &id in candidates {
            let field = &self.fields[id];
            let dose = field.dose_per_second(position);
            match field.effect {
                FieldEffect::Radiation => exposure.radiation += dose,
                FieldEffect::Physical => exposure.physical += dose,
                FieldEffect::Psychic => exposure.psychic += dose,
            }
        }
        exposure
    }
}

#[derive(Clone)]
pub(crate) struct ActorEnvironment {
    pub(super) fields: Arc<Fields>,
    pub(super) actor: SharedActor,
    pub(super) rates: ConditionRates,
    pub(super) stamina: StaminaRates,
    pub(super) load_cache: LoadCache,
    pub(super) items: SharedItems,
}

#[derive(Clone, Default)]
pub(super) struct LoadCache(Arc<std::sync::Mutex<Option<(u64, [f64; 6])>>>);

impl LoadCache {
    fn get(&self, revision: u64, read: impl FnOnce() -> [f64; 6]) -> [f64; 6] {
        // Do not hold the cache lock while accessing the inventory.
        if let Some((key, value)) = *self.0.lock().unwrap_or_else(|e| e.into_inner()) {
            if key == revision {
                return value;
            }
        }
        let value = read();
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some((revision, value));
        value
    }
}

fn carried_effects(inventory: &gwe_items::Inventory, registry: &gwe_items::ItemRegistry) -> [f64; 6] {
    let mut values = [0.0; 6];
    values[0] = f64::from(inventory.total_weight(registry) / gwe_items::BASE_MAX_WEIGHT);
    if let Some(configs) = registry.configs() {
        let keys = [
            "health_restore_speed", "power_restore_speed", "radiation_restore_speed",
            "bleeding_restore_speed", "satiety_restore_speed",
        ];
        for item in inventory.instances().filter(|item| item.slot.is_some_and(gwe_items::is_belt_slot)) {
            let condition = f64::from(item.condition) / 10_000.0;
            for (sum, key) in values[1..].iter_mut().zip(keys) {
                *sum += f64::from(number(configs, &item.section, key).unwrap_or(0.0)) * condition;
            }
        }
    }
    values
}

impl ActorEnvironment {
    pub(crate) fn filter_input(&self, player: &mut PlayerSystem, input: &mut PlayerInput) {
        let [walk_blocked, sprint_blocked] = self.actor.movement_exhaustion(self.stamina.thresholds);
        if sprint_blocked {
            input.sprint = false;
        }
        if walk_blocked {
            input.forward = 0.0;
            input.strafe = 0.0;
            input.run = false;
            input.sprint = false;
            input.jump = false;
            input.jump_held = false;
            input.jump_release = false;
            player.controller.reset_jump_hold();
            player.controller.set_jump_buffer(0.0);
        }
    }

    pub(crate) fn step(&self, player: &crate::player::PlayerSystem) {
        let position = player.controller.player.position;
        let eye = player.controller.eye();
        let effort = player.controller.last_effort();
        let inventory = self.actor.inventory();
        let registry = self.items.registry();
        let [weight, health, power, radiation, bleeding, satiety] =
            self.load_cache.get(inventory.revision(), || inventory.with_read(|inventory| {
                carried_effects(inventory, registry)
            }));
        let midpoint = Vec3::from_array(position.lerp(eye, 0.5).to_array());
        let exposure = self.fields.exposure_per_second(midpoint);
        let tick = f64::from(FIXED_HZ);
        self.actor.step_condition_with_exposure(
            [
                (health - exposure.physical) / tick,
                self.stamina.delta(effort, weight) + power / tick,
                (exposure.radiation + radiation) / tick,
                -bleeding / tick,
                satiety / tick,
            ],
            self.rates,
            -exposure.psychic / tick,
        );
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct StaminaRates {
    thresholds: [Option<[f32; 2]>; 2],
    stand: f64,
    walk: f64,
    walk_weight: f64,
    overweight_walk: f64,
    run: f64,
    sprint: f64,
    jump: f64,
    jump_weight: f64,
    overweight_jump: f64,
}

impl StaminaRates {
    pub(super) fn from_configs(configs: &ConfigDb) -> Self {
        let read = |key, fallback| {
            number(configs, "actor_condition", key).map(f64::from).unwrap_or(fallback)
        };
        let threshold = |begin, end| {
            let begin = number(configs, "actor_condition", begin)?;
            let end = number(configs, "actor_condition", end)?;
            (0.0 <= begin && begin <= end && end <= 1.0).then_some([begin, end])
        };
        Self {
            thresholds: [
                threshold("cant_walk_power_begin", "cant_walk_power_end"),
                threshold("cant_sprint_power_begin", "cant_sprint_power_end"),
            ],
            stand: read("stand_power", 0.0),
            walk: read("walk_power", 0.0),
            walk_weight: read("walk_weight_power", 0.0),
            overweight_walk: read("overweight_walk_k", 1.0),
            run: read("accel_k", 1.0),
            sprint: read("sprint_k", 1.0),
            jump: read("jump_power", 0.0),
            jump_weight: read("jump_weight_power", 0.0),
            overweight_jump: read("overweight_jump_k", 1.0),
        }
    }

    fn delta(self, effort: MovementEffort, weight: f64) -> f64 {
        if effort.jumped {
            let multiplier = if weight > 1.0 { self.overweight_jump } else { 1.0 };
            return -(self.jump + self.jump_weight * weight * multiplier);
        }
        let multiplier = match effort.ground {
            None => return 0.0,
            Some(GroundEffort::Stand) => return -self.stand / f64::from(FIXED_HZ),
            Some(GroundEffort::Walk) => 1.0,
            Some(GroundEffort::Run) => self.run,
            Some(GroundEffort::Sprint) => self.sprint,
        };
        let weight_multiplier = if weight > 1.0 { self.overweight_walk } else { 1.0 };
        -(self.walk + self.walk_weight * weight * weight_multiplier) * multiplier / f64::from(FIXED_HZ)
    }
}

pub(super) fn condition_rates(configs: &ConfigDb) -> ConditionRates {
    let read = |key| {
        number(configs, "actor_condition", key)
            .map(f64::from)
            .unwrap_or(0.0)
    };
    ConditionRates {
        health_restore: read("health_restore_v"),
        radiation_damage: read("radiation_health_v"),
        radiation_clearance: read("radiation_v"),
        bleeding_damage: read("bleeding_v"),
        wound_recovery: read("wound_incarnation_v"),
        satiety_loss: read("satiety_v"),
        satiety_power: read("satiety_power_v"),
        satiety_health: read("satiety_health_v"),
        satiety_critical: read("satiety_critical"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::{spawn_player, PlayerConfig, PlayerInput};
    use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3 as PhysicsVec};
    use gwe_physics_rapier::RapierPhysicsWorld;

    #[test]
    fn real_belt_radiation_only_counts_worn_items() {
        let root = std::path::Path::new(r"D:\Games\GlobalWarRust");
        if !root.join("gamedata/configs").is_dir() { return; }
        let registry = gwe_items::ItemRegistry::load(root);
        let db = gwe_items::EquipmentDb::load(root);
        let mut inv = gwe_items::Inventory::new();
        let mut equipment = gwe_items::EquipmentState::new();
        inv.add("af_night_star", 1);
        inv.add("af_cristall", 1);
        assert_eq!(carried_effects(&inv, &registry)[3], 0.);
        equipment.restore_slot(&mut inv, &db, "af_night_star", 11).unwrap();
        assert!((carried_effects(&inv, &registry)[3] - 0.002).abs() < 1e-8);
        equipment.restore_slot(&mut inv, &db, "af_cristall", 15).unwrap();
        assert!((carried_effects(&inv, &registry)[3] + 0.00025).abs() < 1e-8);
        equipment.unequip_slot(&mut inv, 11).unwrap();
        assert!((carried_effects(&inv, &registry)[3] + 0.00225).abs() < 1e-8);
    }

    #[test]
    fn movement_weight_is_shared_until_inventory_changes() {
        let c = LoadCache::default();
        assert_eq!(c.get(0, || [0.25; 6]), [0.25; 6]);
        assert_eq!(c.clone().get(0, || panic!("duplicate scan")), [0.25; 6]);
        assert_eq!(c.get(1, || [0.75; 6]), [0.75; 6]);
    }

    #[test]
    fn movement_stamina_uses_real_steps_and_one_takeoff() {
        fn run(fps: u32) -> [f32; 3] {
            let config = PlayerConfig::default();
            let mut world = RapierPhysicsWorld::with_gravity(PhysicsVec::new(0.0, config.gravity, 0.0));
            world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(50.0, 1.0, 50.0))
                .at(PhysicsVec::new(0.0, -1.0, 0.0))).unwrap();
            world.step(1.0 / 60.0);
            let mut player = spawn_player(
                &mut world,
                &config,
                gwe_render::ViewFocus { center: Vec3::new(0.0, 0.5, 0.0), radius: 4.0 },
            ).unwrap();
            for _ in 0..60 {
                player.apply(&PlayerInput::default(), 1.0 / 60.0, Some(&mut world)).unwrap();
                world.step(1.0 / 60.0);
            }
            assert!(player.controller.player.grounded);

            let environment = ActorEnvironment {
                load_cache: Default::default(),
                fields: Default::default(),
                actor: SharedActor::default(),
                rates: ConditionRates::default(),
                stamina: StaminaRates { stand: -0.02, walk: 0.01, sprint: 12.0, jump: 0.1, ..Default::default() },
                items: SharedItems::new(gwe_items::ItemRegistry::empty()),
            };
            let frame_dt = 1.0 / fps as f32;
            let mut frame = |input, paused| {
                player.apply_frame_observed(&input, frame_dt, paused, Some(&mut world), |player| {
                    environment.step(player);
                }).unwrap()
            };
            let sprint = PlayerInput { forward: 1.0, run: true, sprint: true, ..Default::default() };
            for _ in 0..fps {
                frame(sprint, false);
            }
            let after_sprint = environment.actor.snapshot().stamina;
            assert!(after_sprint < 90.0);
            for _ in 0..fps {
                assert_eq!(frame(PlayerInput::default(), true), 0);
            }
            assert_eq!(environment.actor.snapshot().stamina, after_sprint);
            for _ in 0..fps {
                frame(PlayerInput::default(), false);
            }
            let after_rest = environment.actor.snapshot().stamina;
            assert!((after_rest - after_sprint - 2.0).abs() < 0.005);
            frame(PlayerInput { jump: true, ..Default::default() }, false);
            for _ in 1..fps / 10 {
                frame(PlayerInput::default(), false);
            }
            let after_jump = environment.actor.snapshot().stamina;
            assert!((after_rest - after_jump - 10.0).abs() < 0.005);
            [after_sprint, after_rest, after_jump]
        }

        assert_eq!(run(60), run(120));
    }

    #[test]
    fn stamina_cost_uses_weight_and_movement_tier() {
        let rates = StaminaRates {
            walk: 0.01, walk_weight: 0.02, overweight_walk: 5.0, run: 3.0,
            sprint: 10.0, jump: 0.01, jump_weight: 0.02, overweight_jump: 5.0,
            ..Default::default()
        };
        let walk = MovementEffort { ground: Some(GroundEffort::Walk), jumped: false };
        let run = MovementEffort { ground: Some(GroundEffort::Run), jumped: false };
        let sprint = MovementEffort { ground: Some(GroundEffort::Sprint), jumped: false };
        let jump = MovementEffort { ground: None, jumped: true };
        assert!(rates.delta(walk, 1.0) > rates.delta(run, 1.0));
        assert!(rates.delta(run, 1.0) > rates.delta(sprint, 1.0));
        assert!(rates.delta(sprint, 1.0) > rates.delta(sprint, 2.0));
        assert!(rates.delta(jump, 1.0) > rates.delta(jump, 2.0));
        assert_eq!(rates.delta(MovementEffort::default(), 2.0), 0.0);
    }

    #[test]
    fn exhausted_player_drops_latched_jump_and_recovers_movement() {
        let config = PlayerConfig::default();
        let mut world = RapierPhysicsWorld::with_gravity(PhysicsVec::new(0.0, config.gravity, 0.0));
        world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(50.0, 1.0, 50.0))
            .at(PhysicsVec::new(0.0, -1.0, 0.0))).unwrap();
        world.step(1.0 / 60.0);
        let mut player = spawn_player(
            &mut world,
            &config,
            gwe_render::ViewFocus { center: Vec3::new(0.0, 0.5, 0.0), radius: 4.0 },
        ).unwrap();
        for _ in 0..60 {
            player.apply(&PlayerInput::default(), 1.0 / 60.0, Some(&mut world)).unwrap();
            world.step(1.0 / 60.0);
        }
        assert!(player.controller.player.grounded);
        let environment = ActorEnvironment {
            load_cache: Default::default(),
            fields: Default::default(),
            actor: SharedActor::default(),
            rates: ConditionRates::default(),
            stamina: StaminaRates {
                thresholds: [Some([0.01, 0.10]), Some([0.10, 0.30])],
                ..Default::default()
            },
            items: SharedItems::new(gwe_items::ItemRegistry::empty()),
        };
        let input = PlayerInput { forward: 1.0, run: true, sprint: true, ..Default::default() };
        environment.actor.set_stamina(0.0);
        player.set_pending_jump(true);
        let mut effort = |input| {
            player.apply_frame_filtered(
                &input, 1.0 / 60.0, false, Some(&mut world),
                |player, input| environment.filter_input(player, input),
                |player| environment.step(player),
            ).unwrap();
            player.controller.last_effort()
        };
        for stamina in [0.0, 8.0] {
            environment.actor.set_stamina(stamina);
            assert_eq!(effort(input).ground, Some(GroundEffort::Stand));
        }
        environment.actor.set_stamina(20.0);
        let recovered = effort(input);
        assert_eq!(recovered.ground, Some(GroundEffort::Run));
        assert!(!recovered.jumped);
        environment.actor.set_stamina(40.0);
        assert_eq!(effort(input).ground, Some(GroundEffort::Sprint));
    }

    #[test]
    fn overlapping_continuous_fields_keep_effects_separate() {
        let mut fields = Fields::default();
        for (hit, power) in [
            ("radiation", 0.25), ("burn", 0.125), ("chemical_burn", 0.25), ("telepatic", 0.5),
        ] {
            fields.insert(
                Field {
                    origin: Vec3::ZERO,
                    inverse_rotation: Mat3::IDENTITY,
                    shapes: vec![
                        TriggerShape::Sphere([0.0; 3], 8.0),
                        TriggerShape::Sphere([0.0; 3], 8.0),
                    ],
                    power,
                    attenuation: 1.0,
                    effect: FieldEffect::from_zone("ZS_RADIO", Some(hit)).unwrap(),
                },
                Vec3::splat(-8.0), Vec3::splat(8.0),
            );
        }
        assert!(FieldEffect::from_zone("ZS_MBALD", Some("strike")).is_none());
        assert!(FieldEffect::from_zone("ZS_MBALD", Some("burn")).is_none());
        let exposure = fields.exposure_per_second(Vec3::ZERO);
        assert_eq!(exposure.radiation, 0.25);
        assert_eq!(exposure.physical, 0.375);
        assert_eq!(exposure.psychic, 0.5);
        let outside = fields.exposure_per_second(Vec3::X * 8.01);
        assert_eq!([outside.radiation, outside.physical, outside.psychic], [0.0; 3]);
    }

    #[test]
    #[ignore = "requires GWE_ROOT with the Factory and Lab X8 campaign assets"]
    fn real_radiation_fields() {
        let root = std::path::PathBuf::from(std::env::var("GWE_ROOT").unwrap());
        let configs = ConfigDb::load(&root);
        for (level, expected) in [("factory", 1), ("labx8", 6)] {
            let bytes = std::fs::read(root.join("gamedata/levels").join(level).join("level.spawn")).unwrap();
            let spawn = SpawnFile::parse_level_spawn(&bytes).unwrap();
            let index = Fields::from_spawn(&configs, &spawn);
            let radiation: Vec<_> = index.fields.iter()
                .filter(|field| field.effect == FieldEffect::Radiation)
                .collect();
            assert_eq!(radiation.len(), expected, "{level}");
            let mut samples = Vec::new();
            for field in &radiation {
                for shape in &field.shapes {
                    let center = match shape {
                        TriggerShape::Sphere(c, _) | TriggerShape::Box([_, _, _, c]) => *c,
                    };
                    let pos = field.origin + field.inverse_rotation.transpose() * Vec3::from_array(center);
                    assert!(index.exposure_per_second(pos).radiation > 0.0, "{level} {pos:?}");
                    for dx in -32..=32 {
                        let query = pos + Vec3::X * dx as f32;
                        let full: f64 = radiation.iter().map(|f| f.dose_per_second(query)).sum();
                        assert!((index.exposure_per_second(query).radiation - full).abs() < 1e-8);
                        samples.push(query);
                    }
                }
            }
            assert!(!samples.is_empty());
            let start = std::time::Instant::now();
            for i in 0..100_000 {
                std::hint::black_box(index.exposure_per_second(samples[i % samples.len()]));
            }
            println!("radiation {level} fields={expected} samples={} ns/query={:.1}",
                samples.len(), start.elapsed().as_nanos() as f64 / 100_000.);
        }
    }

    #[test]
    fn index_matches_full_scan_at_cell_boundaries() {
        let mut fields = Fields::default();
        for x in [-48.0, -16.0, 0.0, 16.0, 32.0] {
            let origin = Vec3::new(x, 0.0, 0.0);
            let field = Field {
                origin,
                inverse_rotation: Mat3::IDENTITY,
                shapes: vec![TriggerShape::Sphere([0.0; 3], 12.0)],
                power: 0.1,
                attenuation: 1.0,
                effect: FieldEffect::Radiation,
            };
            fields.insert(
                field,
                origin - Vec3::splat(12.0),
                origin + Vec3::splat(12.0),
            );
        }
        let field = Field {
            origin: Vec3::ZERO,
            inverse_rotation: Mat3::IDENTITY,
            shapes: vec![TriggerShape::Sphere([0.0; 3], 1000.0)],
            power: 0.2,
            attenuation: 1.0,
            effect: FieldEffect::Radiation,
        };
        fields.insert(field, Vec3::splat(-1000.0), Vec3::splat(1000.0));
        assert_eq!(fields.large.len(), 1);
        for x in -330..330 {
            let p = Vec3::new(x as f32 * 0.25, 0.0, 0.0);
            let full_scan = fields
                .fields
                .iter()
                .map(|f| f.dose_per_second(p))
                .sum::<f64>();
            assert_eq!(fields.exposure_per_second(p).radiation, full_scan, "x={}", p.x);
        }
    }
}
