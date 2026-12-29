use crate::{level::LevelAssets, Renderer};
use glam::{Quat, Vec3};
use gwe_physics::{BodyDesc, BodyId, ColliderShape, PhysicsWorld, Transform, Vec3 as V};
use gwe_render::WORLD_VERTEX_FLOATS as STRIDE;
use std::ops::Range;

/// One opt-in spawn body in the local gameplay world.
#[derive(Clone, Debug)]
pub(crate) struct Prop {
    pub(crate) vertices: Range<usize>,
    batches: Range<usize>,
    rest: Vec<f32>,
    frame: Vec<f32>,
    pivot: Vec3,
    door: bool,
    center: Vec3,
    half: Vec3,
    body: Option<BodyId>,
    tick: u64,
    previous: Option<Transform>,
}

// Prefer actual doors and physics classes. Factory only has inventory
// boxes with usable spawn meshes, so allow that specific test fallback.
pub(crate) fn priority(section: &str, name: &str, class: Option<&str>) -> Option<u8> {
    if name.contains("door") || section.contains("door") {
        Some(0)
    } else if matches!(class, Some("O_PHYS_S" | "O_DSTR_S"))
        || matches!(section, "physic_object" | "physic_destroyable_object")
    {
        Some(1)
    } else if section == "inventory_box" {
        Some(2)
    } else {
        None
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Props {
    bodies: Vec<Prop>,
}

impl Props {
    pub fn vertex_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.bodies.iter().map(|p| p.vertices.clone())
    }

    pub fn prepare(level: &mut LevelAssets, selector: &str) -> Option<Self> {
        let configs = level.registry.as_ref().and_then(|r| r.configs());
        let probe = selector.strip_prefix("box@");
        let target = probe.unwrap_or(selector).parse::<u32>().ok();
        let visible: std::collections::HashSet<_> =
            level.static_visuals.iter().map(|p| p.0).collect();
        let mut selected = Vec::new();
        for (index, o) in level.spawn.as_ref()?.objects.iter().enumerate() {
            if !visible.contains(&o.spawn_id) {
                continue;
            }
            let class = configs.and_then(|db| db.value(&o.section, "class"));
            let rank = priority(&o.section, &o.name, class);
            let accepted = match selector {
                "auto" | "all" => rank.is_some(),
                "door" => rank == Some(0),
                "body" => matches!(rank, Some(1 | 2)),
                "boxes" => o.section == "inventory_box",
                _ => {
                    target == Some(o.spawn_id) && (probe.is_none() || o.section == "inventory_box")
                }
            };
            if accepted {
                selected.push((rank.unwrap_or(3), index));
            }
        }
        selected.sort_by_key(|v| v.0);
        let first = selected.first()?.0;
        match selector {
            "all" if first < 2 => selected.retain(|v| v.0 < 2),
            "all" | "boxes" => {
                println!("moving-prop: using inventory_box as a visual test fallback")
            }
            _ => selected.truncate(1),
        }
        let mut bodies = Vec::with_capacity(selected.len());
        for (_, index) in selected {
            bodies.push(Prop::prepare(level, index)?);
        }
        bodies.sort_by_key(|p| p.vertices.start);
        let doors = bodies.iter().filter(|p| p.door).count();
        println!(
            "moving-prop: bodies={} doors={doors} dynamic={}",
            bodies.len(),
            bodies.len() - doors
        );
        Some(Self { bodies })
    }

    pub fn before_tick(&mut self, world: &mut dyn PhysicsWorld) -> Result<(), String> {
        for p in &mut self.bodies {
            p.before_tick(world)?;
        }
        Ok(())
    }

    fn advance_local(&mut self, world: &mut dyn PhysicsWorld, steps: usize) -> Result<(), String> {
        for _ in 0..steps {
            self.before_tick(world)?;
            world.step(1. / 60.);
        }
        Ok(())
    }

    pub fn update(
        &mut self,
        renderer: &mut Renderer,
        player: Option<&mut crate::player::PlayerSystem>,
        sim: Option<&mut crate::sim_app::SimRuntime>,
        steps: usize,
    ) -> Result<(), String> {
        let world = if let Some(rt) = sim {
            &mut rt.sim.physics
        } else {
            let world = player
                .and_then(|pl| pl.physics_world_mut(None))
                .ok_or("missing physics world")?;
            // Standalone player movement does not advance rigid bodies.
            self.advance_local(world, steps)?;
            world
        };
        let single = self.bodies.len() == 1;
        for body in &mut self.bodies {
            body.sync(renderer, world, single)?;
        }
        renderer.set_rain_colliders(self.bodies.iter().filter_map(|body| {
            let pose = body.previous?;
            Some((
                Vec3::from_array(pose.position.to_array()),
                body.half,
                Quat::from_array(pose.rotation.to_array()),
            ))
        }));
        Ok(())
    }
}

impl Prop {
    fn prepare(level: &mut LevelAssets, index: usize) -> Option<Self> {
        let obj = level.spawn.as_ref()?.objects.get(index)?;
        let pivot = Vec3::from_array(obj.position);
        let door = obj.name.contains("door") || obj.section.contains("door");
        let mut vertices = usize::MAX..0;
        let mut batches = usize::MAX..0;
        // statics.rs emits contiguous, private vertices per spawn, even
        // when its material parts share batches with other objects.
        for &(id, visual) in &level.static_visuals {
            if id != obj.spawn_id {
                continue;
            }
            let draw = level.visuals.iter().find(|d| d.visual == visual)?;
            batches.start = batches.start.min(draw.batch as usize);
            batches.end = batches.end.max(draw.batch as usize + 1);
            for &i in level
                .mesh
                .indices
                .get(draw.index_start as usize..draw.index_end() as usize)?
            {
                vertices.start = vertices.start.min(i as usize);
                vertices.end = vertices.end.max(i as usize + 1);
            }
            // Conservative swept bounds for the CPU visual culler.
            let bounds = level.bounds.visuals.get_mut(visual as usize)?;
            let r = bounds.radius + Vec3::from_array(bounds.center).distance(pivot) + 1.0;
            bounds.center = pivot.to_array();
            bounds.radius = r;
            bounds.min = (pivot - Vec3::splat(r)).to_array();
            bounds.max = (pivot + Vec3::splat(r)).to_array();
        }
        if vertices.is_empty() {
            return None;
        }
        let rest = level
            .mesh
            .vertices
            .get(vertices.start * STRIDE..vertices.end * STRIDE)?
            .to_vec();
        println!(
            "moving-prop: spawn={} name={} pivot={pivot:?} door={door}",
            obj.spawn_id, obj.name
        );
        let mut lo = Vec3::splat(f32::INFINITY);
        let mut hi = -lo;
        for v in rest.chunks_exact(STRIDE) {
            let p = Vec3::from_slice(v);
            lo = lo.min(p);
            hi = hi.max(p);
        }
        Some(Self {
            center: (lo + hi) * 0.5,
            half: ((hi - lo) * 0.5).max(Vec3::splat(0.01)),
            tick: 0,
            previous: None,
            body: None,
            vertices,
            batches,
            frame: rest.clone(),
            rest,
            pivot,
            door,
        })
    }

    pub fn before_tick(&mut self, world: &mut dyn PhysicsWorld) -> Result<(), String> {
        let id = match self.body {
            Some(id) => id,
            None => {
                let shape = ColliderShape::box_shape(V::from_array(self.half.to_array()));
                let desc = if self.door {
                    BodyDesc::kinematic(shape)
                } else {
                    BodyDesc::dynamic(shape)
                        .with_mass(1.)
                        .with_ccd()
                        .with_damping(0.3, 1.)
                };
                let id = world
                    .add_body(&desc.at(V::from_array(self.center.to_array())))
                    .map_err(|e| e.to_string())?;
                self.body = Some(id);
                id
            }
        };
        if self.door {
            // One full hinge cycle per 120 simulation ticks.
            let phase = 0.5 - 0.5 * (self.tick as f32 * std::f32::consts::TAU / 120.).cos();
            let q = Quat::from_rotation_y(phase * std::f32::consts::FRAC_PI_2);
            let center = self.pivot + q * (self.center - self.pivot);
            world
                .set_body_next_kinematic_transform(
                    id,
                    Transform::new(
                        V::from_array(center.to_array()),
                        gwe_physics::Quat::from_array(q.to_array()),
                    ),
                )
                .map_err(|e| e.to_string())?;
        } else if self.tick == 1 {
            world
                .apply_impulse(id, V::Y * 4.)
                .map_err(|e| e.to_string())?;
        }
        self.tick = (self.tick + 1) % 120;
        Ok(())
    }

    fn pose(&mut self, transform: Transform) {
        let rotation = Quat::from_array(transform.rotation.to_array());
        let center = Vec3::from_array(transform.position.to_array());
        for (src, dst) in self
            .rest
            .chunks_exact(STRIDE)
            .zip(self.frame.chunks_exact_mut(STRIDE))
        {
            let p = center + rotation * (Vec3::from_slice(src) - self.center);
            dst[..3].copy_from_slice(&p.to_array());
            dst[5..8].copy_from_slice(&(rotation * Vec3::from_slice(&src[5..])).to_array());
        }
    }

    fn sync(
        &mut self,
        renderer: &mut Renderer,
        world: &dyn PhysicsWorld,
        single: bool,
    ) -> Result<(), String> {
        let Some(id) = self.body else {
            return Ok(());
        };
        let pose = world.body_transform(id).ok_or("missing prop body")?;
        if single && matches!(self.tick, 1 | 23 | 61) {
            println!(
                "moving-prop: tick={} position={:?} rotation={:?}",
                self.tick, pose.position, pose.rotation
            );
        }
        if self
            .previous
            .is_some_and(|p| p.position == pose.position && p.rotation == pose.rotation)
        {
            return Ok(());
        }
        self.previous = Some(pose);
        self.pose(pose);
        renderer
            .update_world_vertices(&self.frame, self.vertices.clone(), self.batches.clone())
            .map_err(|e| e.to_string())?;
        renderer.set_world_rigid_pose(
            self.vertices.clone(),
            self.center,
            self.half,
            || glam::Mat4::from_rotation_translation(
                Quat::from_array(pose.rotation.to_array()),
                Vec3::from_array(pose.position.to_array()),
            ),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_prefers_inherited_physics_classes_to_the_test_fallback() {
        assert_eq!(
            priority("inventory_box", "cache", Some("S_INVBOX")),
            Some(2)
        );
        assert_eq!(priority("box_paper", "box", Some("O_DSTR_S")), Some(1));
        assert_eq!(priority("physic_object", "lab_door", None), Some(0));
        assert_eq!(priority("campfire", "fire", None), None);
    }

    #[test]
    fn swing_rotates_normals_preserves_uv_and_rewinds_without_drift() {
        let rest = vec![2., 0., 0., 0.3, 0.7, 1., 0., 0., 0., 0.];
        let mut p = Prop {
            vertices: 3..4,
            batches: 1..2,
            frame: rest.clone(),
            rest,
            pivot: Vec3::X,
            door: true,
            body: None,
            center: Vec3::new(1.5, 0., 0.),
            half: Vec3::new(0.5, 0.2, 0.05),
            tick: 0,
            previous: None,
        };
        let mut world = gwe_physics_rapier::RapierPhysicsWorld::new();
        let mut other = p.clone();
        other.center += Vec3::X * 5.;
        other.pivot += Vec3::X * 5.;
        let mut group = Props {
            bodies: vec![p.clone(), other],
        };
        group.advance_local(&mut world, 1).unwrap();
        assert_eq!(world.body_count(), 2);
        assert_ne!(group.bodies[0].body, group.bodies[1].body);
        group.advance_local(&mut world, 60).unwrap();
        for body in &group.bodies {
            assert_eq!(body.tick, 61);
            let transform = world.body_transform(body.body.unwrap()).unwrap();
            assert!((transform.position.z + 0.5).abs() < 1e-5);
        }
        let mut world = gwe_physics_rapier::RapierPhysicsWorld::new();
        for _ in 0..61 {
            p.before_tick(&mut world).unwrap();
            world.step(1. / 60.);
        }
        p.pose(world.body_transform(p.body.unwrap()).unwrap());
        assert!(Vec3::from_slice(&p.frame).abs_diff_eq(Vec3::X - Vec3::Z, 1e-5));
        assert!(Vec3::from_slice(&p.frame[5..]).abs_diff_eq(Vec3::NEG_Z, 1e-5));
        assert_eq!(p.frame[3..5], p.rest[3..5]);
        let ray = |w: &dyn PhysicsWorld| w.cast_ray_world(V::new(1.5, 0., -1.), V::Z, 2.).body;
        assert_eq!(ray(&world), None);
        for _ in 0..60 {
            p.before_tick(&mut world).unwrap();
            world.step(1. / 60.);
        }
        p.pose(world.body_transform(p.body.unwrap()).unwrap());
        assert_eq!(p.frame, p.rest);
        assert_eq!(ray(&world), p.body);
        world.remove_body(p.body.take().unwrap()).unwrap();
        p.door = false;
        p.tick = 0;
        for _ in 0..2 {
            p.before_tick(&mut world).unwrap();
            world.step(1. / 60.);
        }
        let pose = world.body_transform(p.body.unwrap()).unwrap();
        p.pose(pose);
        assert!(p.frame[1] > 0.);
        assert_eq!(p.frame[1], pose.position.y);
    }
}
