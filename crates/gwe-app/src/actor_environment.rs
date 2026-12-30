//! Level-local radiation fields built from compiled spawn geometry.
use std::collections::BTreeMap;
use std::sync::Arc;

use glam::{EulerRot, Mat3, Vec3};
use gwe_alife::spawn::{SpawnFile, TriggerShape};
use gwe_configs::ConfigDb;
use gwe_lua_api::{ConditionRates, SharedActor};

const CELL_METRES: f32 = 16.0;
const MAX_CELLS: i64 = 256;
type Cell = (i32, i32);

struct Field {
    origin: Vec3,
    inverse_rotation: Mat3,
    shapes: Vec<TriggerShape>,
    power: f64,
    attenuation: f32,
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
            if zone.hit_type.as_deref() != Some("radiation") {
                continue;
            }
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
            if power <= 0.0 || !origin.is_finite() || !rotation.is_finite() || !(scale > 0.0) {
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

    fn dose_per_second(&self, position: Vec3) -> f64 {
        if !position.is_finite() {
            return 0.0;
        }
        self.cells
            .get(&cell(position))
            .into_iter()
            .flatten()
            .chain(&self.large)
            .map(|&id| self.fields[id].dose_per_second(position))
            .sum()
    }
}

#[derive(Clone)]
pub(crate) struct ActorEnvironment {
    pub(super) fields: Arc<Fields>,
    pub(super) actor: SharedActor,
    pub(super) rates: ConditionRates,
}

impl ActorEnvironment {
    pub(crate) fn step(&self, player: &crate::player::PlayerSystem) {
        let position = player.controller.player.position;
        let eye = player.controller.eye();
        self.step_at(Vec3::from_array(position.lerp(eye, 0.5).to_array()));
    }

    pub(crate) fn step_at(&self, position: Vec3) {
        let dose = self.fields.dose_per_second(position) / 60.0;
        self.actor
            .step_condition_with_rates([0.0, 0.0, dose, 0.0, 0.0], self.rates);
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

    #[test]
    #[ignore = "requires GWE_ROOT with the Factory and Lab X8 campaign assets"]
    fn real_radiation_fields() {
        let root = std::path::PathBuf::from(std::env::var("GWE_ROOT").unwrap());
        let configs = ConfigDb::load(&root);
        for (level, expected) in [("factory", 1), ("labx8", 6)] {
            let bytes = std::fs::read(root.join("gamedata/levels").join(level).join("level.spawn")).unwrap();
            let spawn = SpawnFile::parse_level_spawn(&bytes).unwrap();
            let index = Fields::from_spawn(&configs, &spawn);
            assert_eq!(index.fields.len(), expected, "{level}");
            let mut samples = Vec::new();
            for field in &index.fields {
                for shape in &field.shapes {
                    let center = match shape {
                        TriggerShape::Sphere(c, _) | TriggerShape::Box([_, _, _, c]) => *c,
                    };
                    let pos = field.origin + field.inverse_rotation.transpose() * Vec3::from_array(center);
                    assert!(index.dose_per_second(pos) > 0.0, "{level} {pos:?}");
                    for dx in -32..=32 {
                        let query = pos + Vec3::X * dx as f32;
                        let full: f64 = index.fields.iter().map(|f| f.dose_per_second(query)).sum();
                        assert!((index.dose_per_second(query) - full).abs() < 1e-8);
                        samples.push(query);
                    }
                }
            }
            assert!(!samples.is_empty());
            let start = std::time::Instant::now();
            for i in 0..100_000 {
                std::hint::black_box(index.dose_per_second(samples[i % samples.len()]));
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
            assert_eq!(fields.dose_per_second(p), full_scan, "x={}", p.x);
        }
    }
}
