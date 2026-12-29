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
    interactive: bool,
    spawn: u64,
    opened: bool,
    passage: Option<bool>,
    push: Option<V>,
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
                "interactive" => matches!(rank, Some(0 | 1)),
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
            "interactive" => {}
            "all" if first < 2 => selected.retain(|v| v.0 < 2),
            "all" | "boxes" => {
                println!("moving-prop: using inventory_box as a visual test fallback")
            }
            _ => selected.truncate(1),
        }
        let mut bodies = Vec::with_capacity(selected.len());
        for (_, index) in selected {
            let mut body = Prop::prepare(level, index)?;
            body.interactive = selector == "interactive";
            if body.interactive && body.door {
                // Spawn origins can be in the middle of the leaf. Anchor
                // the nearest end of the long horizontal side instead.
                let axis = if body.half.x >= body.half.z { 0 } else { 2 };
                let sign = if body.pivot[axis] > body.center[axis] {
                    1.
                } else {
                    -1.
                };
                body.pivot = body.center;
                body.pivot[axis] += sign * body.half[axis];
            }
            bodies.push(body);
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

    pub fn interact(
        &mut self,
        world: &dyn PhysicsWorld,
        aim: crate::weapon_app::WeaponAim,
    ) -> bool {
        if !self.bodies.first().is_some_and(|p| p.interactive) {
            return false;
        }
        let dir = V::from_array(aim.direction);
        let hit = world.cast_ray_world(V::from_array(aim.origin), dir, 2.);
        let Some(id) = hit.body.filter(|_| hit.hit) else {
            return false;
        };
        let Some(p) = self.bodies.iter_mut().find(|p| p.body == Some(id)) else {
            return false;
        };
        if p.door {
            p.opened = !p.opened;
        } else {
            // Consume once on the next physics step, even at high frame rates.
            p.push = Some(dir * 2.5);
        }
        true
    }

    pub fn sync_passages(&mut self, world: &mut gwe_headless::sim::WorldSim) {
        for p in &mut self.bodies {
            if !p.interactive || !p.door {
                continue;
            }
            let clear = p.passage_clear(&world.physics);
            if p.passage != Some(clear) {
                world.set_door_passage(
                    p.spawn,
                    (p.center - p.half).to_array(),
                    (p.center + p.half).to_array(),
                    clear,
                );
                p.passage = Some(clear);
            }
        }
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
            interactive: false,
            spawn: obj.spawn_id as u64,
            opened: false,
            passage: None,
            push: None,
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

    fn passage_clear(&self, world: &dyn PhysicsWorld) -> bool {
        // Publish only a completed physical rotation, never the requested
        // target. Closing immediately reserves the passage again.
        self.opened
            && self.tick == 60
            && self
                .body
                .and_then(|id| world.body_transform(id))
                .is_some_and(|t| {
                    let rotation = Quat::from_array(t.rotation.to_array());
                    rotation
                        .dot(Quat::from_rotation_y(std::f32::consts::FRAC_PI_2))
                        .abs()
                        > 0.9999999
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
            if self.interactive {
                self.tick = if self.opened {
                    (self.tick + 1).min(60)
                } else {
                    self.tick.saturating_sub(1)
                };
            }
            // One full hinge cycle per 120 simulation ticks in demo mode.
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
        } else if self.interactive {
            if let Some(push) = self.push.take() {
                world.apply_impulse(id, push).map_err(|e| e.to_string())?;
            }
        } else if self.tick == 1 {
            world
                .apply_impulse(id, V::Y * 4.)
                .map_err(|e| e.to_string())?;
        }
        if !self.interactive {
            self.tick = (self.tick + 1) % 120;
        }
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
        renderer.set_world_rigid_pose(self.vertices.clone(), self.center, self.half, || {
            glam::Mat4::from_rotation_translation(
                Quat::from_array(pose.rotation.to_array()),
                Vec3::from_array(pose.position.to_array()),
            )
        });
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

    fn sample_door() -> Prop {
        let rest = vec![2., 0., 0., 0.3, 0.7, 1., 0., 0., 0., 0.];
        Prop {
            vertices: 3..4,
            batches: 1..2,
            frame: rest.clone(),
            rest,
            pivot: Vec3::X,
            door: true,
            interactive: false,
            spawn: 42,
            opened: false,
            passage: None,
            push: None,
            body: None,
            center: Vec3::new(1.5, 0., 0.),
            half: Vec3::new(0.5, 0.2, 0.05),
            tick: 0,
            previous: None,
        }
    }

    #[test]
    fn interact_obeys_reach_and_cover_and_changes_physical_passage() {
        let mut world = gwe_physics_rapier::RapierPhysicsWorld::new();
        let mut door = sample_door();
        door.interactive = true;
        let mut props = Props { bodies: vec![door] };
        let aim = |z| crate::weapon_app::WeaponAim {
            origin: [1.5, 0., z],
            direction: [0., 0., 1.],
        };
        props.advance_local(&mut world, 90).unwrap();
        assert!(!props.interact(&world, aim(-3.)));
        let wall = world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.5, 0.5, 0.05))
                    .at(V::new(1.5, 0., -0.5)),
            )
            .unwrap();
        world.step(1. / 60.);
        assert!(!props.interact(&world, aim(-1.)));
        world.remove_body(wall).unwrap();
        world.step(1. / 60.);
        assert!(props.interact(&world, aim(-1.)));
        assert!(!props.bodies[0].passage_clear(&world));
        props.advance_local(&mut world, 60).unwrap();
        assert!(props.bodies[0].passage_clear(&world));
        assert!(!world.cast_ray_world(V::new(1.5, 0., -1.), V::Z, 2.).hit);
        assert!(props.interact(
            &world,
            crate::weapon_app::WeaponAim {
                origin: [1.5, 0., -0.5],
                direction: [-1., 0., 0.],
            }
        ));
        assert!(!props.bodies[0].passage_clear(&world));
        props.advance_local(&mut world, 60).unwrap();
        assert_eq!(
            world.cast_ray_world(V::new(1.5, 0., -1.), V::Z, 2.).body,
            props.bodies[0].body
        );
    }

    #[test]
    fn push_is_consumed_once_and_has_no_demo_launch() {
        let mut world = gwe_physics_rapier::RapierPhysicsWorld::new();
        let mut body = sample_door();
        body.door = false;
        body.interactive = true;
        let mut props = Props { bodies: vec![body] };
        props.advance_local(&mut world, 2).unwrap();
        let id = props.bodies[0].body.unwrap();
        assert!(world.body_transform(id).unwrap().position.y <= 0.);
        assert!(props.interact(
            &world,
            crate::weapon_app::WeaponAim {
                origin: [1.5, 0., -1.],
                direction: [0., 0., 1.],
            }
        ));
        props.advance_local(&mut world, 1).unwrap();
        assert!(props.bodies[0].push.is_none());
        assert!(world.body_transform(id).unwrap().position.z > 0.);
    }

    #[test]
    fn swing_rotates_normals_preserves_uv_and_rewinds_without_drift() {
        let mut p = sample_door();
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

#[test]
#[ignore = "requires installed levels and spawn meshes"]
fn real_interactive_door_spawns() {
    let root=std::env::var("GWE_TEST_ROOT").unwrap();
    for level in ["labx8","l01_escape","l02_garbage"] {
        let mut scene=crate::level::load_cancelable(&root,Some(level),
            crate::level::LoadOptions{statics:true,prop_doors:true,..Default::default()},
            &crate::startup::Cancel::default()).unwrap();
        if let Some(props)=Props::prepare(&mut scene,"interactive") {
            let count=props.bodies.iter().filter(|b|b.door).count();
            eprintln!("{level}: {count} interactive doors of {} bodies",props.bodies.len());
            if count>0 {return;}
        }
    }
    panic!("no real interactive door");
}
