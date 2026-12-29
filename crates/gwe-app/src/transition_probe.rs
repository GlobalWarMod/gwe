//! Optional position query. A geometric hit never overrides quest conditions.
use glam::{Mat3, Vec3};
use gwe_alife::{spawn::TriggerShape, GameGraph, SpawnFile};
use std::collections::HashMap;

fn contains(shape: &TriggerShape, local: Vec3) -> bool {
    if !local.is_finite() {
        return false;
    }
    match shape {
        TriggerShape::Sphere(c, r) => {
            r.is_finite() && *r > 0. && local.distance(Vec3::from(*c)) <= *r
        }
        TriggerShape::Box(m) => {
            let basis = Mat3::from_cols(m[0].into(), m[1].into(), m[2].into());
            let det = basis.determinant();
            if !det.is_finite() || det.abs() < 1e-12 {
                return false;
            }
            let p = basis.inverse() * (local - Vec3::from(m[3]));
            p.is_finite() && p.abs().max_element() <= 0.5
        }
    }
}

struct Zone {
    id: u32,
    origin: Vec3,
    inverse: Mat3,
    shapes: Vec<TriggerShape>,
    inside: bool,
}

pub(super) struct Tracker(Vec<Zone>);

impl Tracker {
    pub(super) fn new(root: &str, level: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let path = std::path::Path::new(root).join("gamedata/spawns/all.spawn");
        let (graph, _) = GameGraph::load_from_spawn_file(&path)?;
        let source = graph.level_by_name(level).ok_or("unknown level")?.id;
        let spawn = SpawnFile::load_all_spawn_file(&path)?;
        let objects: HashMap<_, _> = spawn.objects.iter().map(|o| (o.spawn_id, o)).collect();
        let mut zones = Vec::new();
        for t in &spawn.transitions {
            if t.validate_graph(&graph)?.0 != source {
                continue;
            }

            let o = objects.get(&t.spawn_id).ok_or("missing object")?;
            let [x, y, z] = o.angle;
            let rotation = Mat3::from_euler(glam::EulerRot::YXZ, -y, -x, -z);
            zones.push(Zone {
                id: t.spawn_id,
                origin: Vec3::from(o.position),
                inverse: rotation.transpose(),
                shapes: t.shapes.clone(),
                inside: false,
            });
        }
        Ok(Self(zones))
    }
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn sample(&mut self, pos: [f32; 3]) -> Vec<u32> {
        let mut entries = Vec::new();
        let position = Vec3::from(pos);
        if !position.is_finite() {
            return entries;
        }
        for z in &mut self.0 {
            let local = z.inverse * (position - z.origin);
            let hit = z.shapes.iter().any(|s| contains(s, local));
            if hit != z.inside {
                z.inside = hit;
                if hit {
                    entries.push(z.id);
                }
                log::info!("transition-probe spawn={} inside={hit}", z.id);
            }
        }
        entries
    }
}

#[test]
fn transition_probe_rearms_only_after_exit() {
    let mut t = Tracker(vec![Zone {
        id: 17,
        origin: Vec3::X,
        inverse: Mat3::IDENTITY,
        shapes: vec![TriggerShape::Sphere([0.; 3], 0.5)],
        inside: false,
    }]);
    assert_eq!(t.sample([1., 0., 0.]), [17]);
    assert!(t.sample([f32::NAN; 3]).is_empty());
    assert!(t.sample([1., 0., 0.]).is_empty());
    assert!(t.sample([0.; 3]).is_empty());
    assert_eq!(t.sample([1., 0., 0.]), [17]);
}

#[test]
fn transition_probe_checks_local_bounds_and_invalid_input() {
    let sphere = TriggerShape::Sphere([2., 0., 0.], 1.);
    assert!(contains(&sphere, Vec3::X));
    assert!(!contains(&sphere, Vec3::ZERO));
    let b = TriggerShape::Box([[0., 0., 4.], [0., 2., 0.], [1., 0., 0.], [3., 0., 0.]]);
    assert!(contains(&b, Vec3::new(3., 1., 2.)));
    assert!(!contains(&b, Vec3::new(3.51, 0., 0.)));
    assert!(!contains(&b, Vec3::NAN));
    assert!(!contains(&TriggerShape::Box([[0.; 3]; 4]), Vec3::ZERO));
}
