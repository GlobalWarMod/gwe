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

fn crosses(shape: &TriggerShape, start: Vec3, end: Vec3) -> bool {
    match shape {
        TriggerShape::Sphere(c, r) => {
            let d = end - start;
            let t = ((Vec3::from(*c) - start).dot(d) / d.length_squared()).clamp(0., 1.);
            *r > 0. && r.is_finite() && (start + d * t).distance(Vec3::from(*c)) <= *r
        }
        TriggerShape::Box(m) => {
            let b = Mat3::from_cols(m[0].into(), m[1].into(), m[2].into());
            if !b.determinant().is_finite() || b.determinant().abs() < 1e-12 {
                return false;
            }
            let inv = b.inverse();
            let a = inv * (start - Vec3::from(m[3]));
            let d = inv * (end - start);
            if !a.is_finite() || !d.is_finite() {
                return false;
            }
            let (mut near, mut far) = (0f32, 1f32);
            for axis in 0..3 {
                if d[axis] == 0. {
                    if a[axis].abs() > 0.5 {
                        return false;
                    }
                    continue;
                }
                let l = (-0.5 - a[axis]) / d[axis];
                let h = (0.5 - a[axis]) / d[axis];
                near = near.max(l.min(h));
                far = far.min(l.max(h));
            }
            near <= far
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Destination {
    pub level: String,
    pub position: [f32; 3],
    pub angle: [f32; 3],
}

#[derive(Clone)]
struct Zone {
    destination: Option<Destination>,
    id: u32,
    origin: Vec3,
    inverse: Mat3,
    shapes: Vec<TriggerShape>,
    inside: bool,
}

#[derive(Clone)]
pub(super) struct Tracker(
    Vec<Zone>,
    Option<Vec3>,
    Option<usize>,
    pub(super) super::offline_routes::Routes,
    pub(super) std::sync::Arc<super::territory::Sites>,
);

impl Tracker {
    pub(super) fn new(root: &str, level: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let path = std::path::Path::new(root).join("gamedata/spawns/all.spawn");
        let (graph, _) = GameGraph::load_from_spawn_file(&path)?;
        let spawn = SpawnFile::load_all_spawn_file(&path)?;
        Self::from_spawn(&graph, &spawn, level)
    }

    pub(super) fn from_spawn(
        graph: &GameGraph,
        spawn: &SpawnFile,
        level: &str,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let source = graph.level_by_name(level).ok_or("unknown level")?.id;
        let objects: HashMap<_, _> = spawn.objects.iter().map(|o| (o.spawn_id, o)).collect();
        let mut zones = Vec::new();
        for t in &spawn.transitions {
            let Ok((from, to)) = t.validate_graph(graph) else {
                log::warn!("transition-probe invalid edge spawn={}", t.spawn_id);
                continue;
            };
            if from != source {
                continue;
            }

            let o = objects.get(&t.spawn_id).ok_or("missing object")?;
            let [x, y, z] = o.angle;
            let rotation = Mat3::from_euler(glam::EulerRot::YXZ, -y, -x, -z);
            zones.push(Zone {
                destination: (from != to
                    && Vec3::from(t.position).is_finite()
                    && Vec3::from(t.angles).is_finite()
                    && std::path::Path::new(&t.level)
                        .file_name()
                        .and_then(|n| n.to_str())
                        == Some(t.level.as_str())
                    && !t.level.contains(['/', '\\', ':']))
                .then(|| Destination {
                    level: t.level.clone(),
                    position: t.position,
                    angle: t.angles,
                }),
                id: t.spawn_id,
                origin: Vec3::from(o.position),
                inverse: rotation.transpose(),
                shapes: t.shapes.clone(),
                inside: false,
            });
        }
        Ok(Self(
            zones,
            None,
            None,
            super::offline_routes::Routes::from_spawn(graph, spawn),
            std::sync::Arc::new(super::territory::Sites::from_spawn(graph, spawn)),
        ))
    }
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    /// Consumed once per sample. The caller still owns gameplay authorization.
    pub(super) fn link(&self, level: &str) -> Option<&Destination> {
        self.0
            .iter()
            .filter_map(|z| z.destination.as_ref())
            .find(|d| d.level == level)
    }

    pub(super) fn npc_crossing(&self, from: Vec3, to: Vec3) -> Option<&Destination> {
        if !from.is_finite() || !to.is_finite() || from.distance_squared(to) > 64. {
            return None;
        }
        self.0.iter().find_map(|z| {
            let d = z.destination.as_ref()?;
            let a = z.inverse * (from - z.origin);
            let b = z.inverse * (to - z.origin);
            if z.shapes.iter().any(|s| contains(s, a)) {
                return None;
            }
            z.shapes
                .iter()
                .any(|s| contains(s, b) || crosses(s, a, b))
                .then_some(d)
        })
    }

    pub(super) fn select_link(&mut self, level: &str) -> Result<(), String> {
        self.2 = Some(
            self.0
                .iter()
                .position(|z| z.destination.as_ref().is_some_and(|d| d.level == level))
                .ok_or_else(|| format!("no linked destination {level}"))?,
        );
        Ok(())
    }

    pub(super) fn take_gate(&mut self) -> Option<(u32, Destination)> {
        let z = self.0.get(self.2.take()?)?;
        Some((z.id, z.destination.clone()?))
    }
    pub(super) fn remote_gate(&self, id: u32, name: &str) -> Option<Destination> {
        self.0
            .iter()
            .find(|z| z.id == id)?
            .destination
            .as_ref()
            .filter(|d| d.level == name)
            .cloned()
    }
    #[cfg(test)]
    pub(super) fn take_destination(&mut self) -> Option<Destination> {
        self.0.get(self.2.take()?)?.destination.clone()
    }

    pub(super) fn sample(&mut self, pos: [f32; 3]) -> Vec<u32> {
        self.2 = None;
        let mut entries = Vec::new();
        let position = Vec3::from(pos);
        if !position.is_finite() {
            self.1 = None;
            return entries;
        }
        // Long discontinuities are teleports, not traversals.
        let previous = self.1.replace(position).filter(|p| {
            let d = p.distance_squared(position);
            d > 0. && d <= 64.
        });
        // The first sample on arrival seeds all overlapping zones without
        // bouncing straight back. A discontinuity must also exit before re-entry.
        for (index, z) in self.0.iter_mut().enumerate() {
            let before = entries.len();
            let local = z.inverse * (position - z.origin);
            let hit = z.shapes.iter().any(|s| contains(s, local));
            if !hit
                && !z.inside
                && previous.is_some_and(|p| {
                    let start = z.inverse * (p - z.origin);
                    z.shapes.iter().any(|s| crosses(s, start, local))
                })
            {
                entries.push(z.id);
                log::info!("transition-probe spawn={} crossed", z.id);
            }
            if hit != z.inside {
                z.inside = hit;
                if hit {
                    entries.push(z.id);
                }
                log::info!("transition-probe spawn={} inside={hit}", z.id);
            }
            if entries.len() != before && previous.is_some() && z.destination.is_some() {
                self.2.get_or_insert(index);
            }
        }
        entries
    }
}

#[test]
fn transition_probe_rearms_only_after_exit() {
    let mut t = Tracker(
        vec![Zone {
            destination: Some(Destination {
                level: "target".into(),
                position: [1., 2., 3.],
                angle: [0.; 3],
            }),
            id: 17,
            origin: Vec3::X,
            inverse: Mat3::IDENTITY,
            shapes: vec![TriggerShape::Sphere([0.; 3], 0.5)],
            inside: false,
        }],
        None,
        None,
        Default::default(),
        Default::default(),
    );
    assert_eq!(t.sample([1., 0., 0.]), [17]);
    assert!(t.take_destination().is_none());
    assert!(t.sample([f32::NAN; 3]).is_empty());
    assert!(t.sample([1., 0., 0.]).is_empty());
    assert!(t.sample([0.; 3]).is_empty());
    assert_eq!(t.sample([1., 0., 0.]), [17]);
    let dest = t.take_destination().unwrap();
    assert_eq!(dest.level, "target");
    assert_eq!(dest.position, [1., 2., 3.]);
    assert!(t.take_destination().is_none());
    t.sample([21., 0., 0.]);
    assert_eq!(t.sample([1., 0., 0.]), [17]);
    assert!(t.take_destination().is_none());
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

#[test]
fn transition_probe_sweeps_thin_shapes_and_skips_teleports() {
    let b = TriggerShape::Box([[0., 0., 4.], [0., 2., 0.], [0.1, 0., 0.], [0.; 3]]);
    for shape in [b, TriggerShape::Sphere([0.; 3], 0.05)] {
        let mut t = Tracker(
            vec![Zone {
                destination: Some(Destination {
                    level: "test".into(),
                    position: [0.; 3],
                    angle: [0.; 3],
                }),
                id: 2,
                origin: Vec3::ZERO,
                inverse: Mat3::IDENTITY,
                shapes: vec![shape],
                inside: false,
            }],
            None,
            None,
            Default::default(),
            Default::default(),
        );
        assert!(t.sample([-1., 0., 0.]).is_empty());
        assert_eq!(t.sample([1., 0., 0.]), [2]);
        assert!(t.take_destination().is_some());
        assert!(t.sample([-20., 0., 0.]).is_empty());
        assert!(t.sample([-1., 2., 0.]).is_empty());
        assert!(t.sample([1., 2., 0.]).is_empty());
    }
}
