use crate::{level::LevelAssets, weapon_app::WeaponAim, Renderer};
use glam::{Quat, Vec3};
use gwe_net::PeerId;
use gwe_physics::{BodyDesc, BodyId, ColliderShape, PhysicsWorld, Transform, Vec3 as V};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_render::WORLD_VERTEX_FLOATS as STRIDE;
use std::{collections::{BTreeMap, HashSet}, ops::Range};
use gwe_assets::{ltx::LtxDocument, AssetRoot};

#[cfg(test)]
mod route_test;
mod grenades;
mod water;
mod network;
mod persistence;
pub(crate) mod ragdolls;
pub(crate) use persistence::PhysicsState;
use grenades::Grenades;

const MAX_INTERACTIVE_PROPS: usize = 256;
const NPC_DOOR_WAIT_SECONDS: u64 = 3;

/// One opt-in spawn body in the local gameplay world.
#[derive(Clone, Debug)]
pub(crate) struct Prop {
    pub(crate) vertices: Range<usize>,
    batches: Range<usize>,
    visuals: Vec<u32>,
    rest: Vec<f32>,
    frame: Vec<f32>,
    pivot: Vec3,
    door: bool,
    interactive: bool,
    spawn: u64,
    opened: bool,
    npc_openable: bool,
    door_box: Option<[f32; 6]>,
    npc_opening_since: Option<u64>,
    passage: Option<(bool, bool)>,
    passage_pose: Option<Transform>,
    center: Vec3,
    half: Vec3,
    body: Option<BodyId>,
    server_body: Option<BodyId>,
    tick: u64,
    previous: Option<Transform>,
    model_light: bool,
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

pub(crate) fn npc_openable_doors(
    root: &AssetRoot,
    spawn: Option<&gwe_alife::spawn::SpawnFile>,
) -> HashSet<u32> {
    spawn.into_iter().flat_map(|spawn| &spawn.objects).filter_map(|obj| {
        let ini = obj.door_ini.as_deref()?;
        let permitted = npc_can_open_door(ini, |cfg| {
            LtxDocument::load(root, &format!("configs/{cfg}")).ok()
        });
        log::debug!("npc-door: spawn={} name={} npc_openable={permitted}", obj.spawn_id, obj.name);
        permitted.then_some(obj.spawn_id)
    }).collect()
}

fn npc_can_open_door(ini: &str, load: impl FnOnce(&str) -> Option<LtxDocument>) -> bool {
    let mut doc = LtxDocument::parse(ini);
    if let Some(cfg) = doc.get("logic", "cfg") {
        let Some(external) = load(&cfg.replace('\\', "/")) else { return false; };
        doc = external;
    }
    let Some(active) = doc.get("logic", "active") else { return false; };
    let scheme = active.split('@').next();
    scheme == Some("ph_door") && doc.section(active).is_some()
        && ["locked", "not_for_npc", "slider"].iter().all(|key| {
            doc.get(active, key).is_none_or(|value| {
                ["false", "off", "no", "0"].iter().any(|v| value.eq_ignore_ascii_case(v))
            })
        })
}

#[derive(Clone, Debug)]
pub(crate) struct Props {
    bodies: Vec<Prop>,
    held: Option<Grab>,
    remote_grabs: BTreeMap<PeerId, Grab>,
    replica_holders: Vec<PeerId>,
    grenades: Option<Grenades>,
    pub(crate) ragdolls: ragdolls::Ragdolls,
}

#[derive(Clone, Copy, Debug)]
struct Grab {
    id: BodyId,
    local_contact: Vec3,
    distance: f32,
}

impl Props {
    /// Only freely moving bodies can leave their baked swept bounds.
    pub(crate) fn mobile_visuals(&self) -> impl Iterator<Item = (u32, Option<(Vec3, f32)>)> + '_ {
        self.bodies.iter().filter(|p| !p.door).flat_map(|p| {
            let pose = p.previous.map(|t| (Vec3::from_array(t.position.to_array()), p.half.length()));
            p.visuals.iter().map(move |&id| (id, pose))
        })
    }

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
        for (index, o) in level.spawn.iter().flat_map(|spawn| &spawn.objects).enumerate() {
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
        let first = match selected.first() {
            Some(&(rank, _)) => rank,
            None if selector == "interactive" => 0,
            None => return None,
        };
        match selector {
            "interactive" => {
                if selected.len() > MAX_INTERACTIVE_PROPS {
                    log::warn!(
                        "moving-prop: truncating {} candidates to {MAX_INTERACTIVE_PROPS}",
                        selected.len()
                    );
                    selected.truncate(MAX_INTERACTIVE_PROPS);
                }
            }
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
        Some(Self {
            bodies,
            held: None,
            remote_grabs: Default::default(),
            replica_holders: Vec::new(),
            ragdolls: Default::default(),
            grenades: (selector == "interactive").then(Grenades::default),
        })
    }

    pub fn release(&mut self) {
        self.held = None;
    }

    pub fn invalidate_render_poses(&mut self) {
        for body in &mut self.bodies {
            body.previous = None;
        }
    }

    pub fn queue_grenade(&mut self, actor: gwe_lua_api::SharedActor) {
        if let Some(grenades) = &mut self.grenades {
            grenades.queue(actor);
        }
    }

    pub fn throw_remote_grenade(
        &mut self,
        world: &mut dyn PhysicsWorld,
        aim: WeaponAim,
        host: &mut crate::net_app::NetSession,
        peer: gwe_net::PeerId,
    ) {
        if let Some(grenades) = &mut self.grenades {
            grenades.launch_remote(world, aim, host, peer);
        }
    }

    pub fn play_blast_audio(
        &mut self,
        audio: &mut crate::audio_app::AudioApp,
        listener: Option<(&dyn PhysicsWorld, [f32; 3])>,
        alive: bool,
        paused: bool,
    ) {
        let Some(grenades) = self.grenades.as_mut() else { return };
        for (center, exposure) in grenades.drain_audio() {
            if paused {
                continue;
            }
            let (strength, blocked) = exposure.or_else(|| listener.map(|(world, eye)| {
                grenades::blast_exposure(world, glam::Vec3::from_array(center), glam::Vec3::from_array(eye))
            })).unwrap_or((0., false));
            audio.play_blast(center, if alive { strength } else { 0. }, blocked);
        }
    }

    pub fn apply_blasts(
        &mut self,
        world: &mut gwe_headless::sim::WorldSim,
        host: Option<&mut crate::net_app::NetSession>,
    ) {
        if let Some(grenades) = &mut self.grenades {
            grenades.apply_blasts(world, host);
        }
    }

    pub fn after_tick(&mut self, world: &mut gwe_headless::sim::WorldSim) {
        if self.grenades.is_some() {
            self.ragdolls.after_tick(world);
        }
    }

    pub fn interact(&mut self, world: &dyn PhysicsWorld, aim: WeaponAim) -> bool {
        if self.held.take().is_some() {
            return true;
        }
        let Some((index, hit)) = self.interaction_target(world, aim) else {
            return false;
        };
        if self.bodies[index].door {
            self.bodies[index].toggle_door();
            return true;
        }
        self.held = self.try_grab(world, hit, index);
        self.held.is_some()
    }

    fn interaction_target(
        &self,
        world: &dyn PhysicsWorld,
        aim: WeaponAim,
    ) -> Option<(usize, gwe_physics::RaycastResult)> {
        let hit = world.cast_ray_world(V::from_array(aim.origin), V::from_array(aim.direction), 2.);
        let id = hit.body.filter(|_| hit.hit)?;
        let index = self.bodies.iter().position(|prop| {
            prop.interactive
                && prop.body == Some(id)
                && (prop.door || prop.half.max_element() <= 0.65)
        })?;
        Some((index, hit))
    }

    fn try_grab(
        &self,
        world: &dyn PhysicsWorld,
        hit: gwe_physics::RaycastResult,
        index: usize,
    ) -> Option<Grab> {
        let id = self.bodies[index].body?;
        if self.held.is_some_and(|grab| grab.id == id)
            || self.remote_grabs.values().any(|grab| grab.id == id)
        {
            return None;
        }
        let pose = world.body_transform(id)?;
        let local_contact = Quat::from_array(pose.rotation.to_array()).inverse()
            * Vec3::from_array((hit.point - pose.position).to_array());
        Some(Grab {
            id,
            local_contact,
            distance: hit.distance.clamp(1.05, 1.6),
        })
    }

    fn carry(
        &mut self,
        world: &mut RapierPhysicsWorld,
        aim: Option<WeaponAim>,
    ) -> Result<(), String> {
        if let Some((grab, aim)) = self.held.take().zip(aim) {
            if Self::carry_grab(&self.bodies, world, grab, aim)? {
                self.held = Some(grab);
            }
        }
        Ok(())
    }

    fn carry_grab(
        bodies: &[Prop],
        world: &mut RapierPhysicsWorld,
        grab: Grab,
        aim: WeaponAim,
    ) -> Result<bool, String> {
        let origin = Vec3::from_array(aim.origin);
        let dir = Vec3::from_array(aim.direction);
        let Some(pose) = world.body_transform(grab.id) else {
            return Ok(false);
        };
        let Some(velocity) = world.body_velocity(grab.id) else {
            return Ok(false);
        };
        let Some(prop) = bodies.iter().find(|p| p.body == Some(grab.id)) else {
            return Ok(false);
        };
        let offset = Quat::from_array(pose.rotation.to_array()) * grab.local_contact;
        let center = Vec3::from_array(pose.position.to_array());
        let delta = center - origin;
        let distance = delta.length();
        if !(0.25..=2.75).contains(&distance) {
            return Ok(false);
        }
        let ray = world.cast_ray_world(
            V::from_array(origin.to_array()),
            V::from_array((delta / distance).to_array()),
            distance,
        );
        if ray.hit && ray.body != Some(grab.id) {
            return Ok(false);
        }
        let target = origin + dir * grab.distance - offset;
        let current = Vec3::from_array(velocity.linear.to_array());
        // All interactive crates currently have a mass of one kilogram.
        let wanted = ((target - center) * 8. + Vec3::Y * 0.2).clamp_length_max(3.);
        let impulse = (wanted - current).clamp_length_max(0.65);
        let next = (current + impulse) / 60.;
        let half = (prop.half - Vec3::splat(0.015)).max(Vec3::splat(0.005));
        if world.prop_box_blocked(
            grab.id,
            pose,
            V::from_array(half.to_array()),
            V::from_array(next.to_array()),
        ) {
            return Ok(false);
        }
        world
            .apply_impulse(grab.id, V::from_array(impulse.to_array()))
            .map_err(|e| e.to_string())?;
        Ok(true)
    }

    pub fn open_for_npcs(&mut self, world: &gwe_headless::sim::WorldSim) {
        for (spawn, agent) in world.npc_door_requests() {
            let Some(prop) = self.bodies.iter_mut().find(|p| p.spawn == spawn) else { continue; };
            if prop.request_npc_open(world.tick) {
                log::info!("npc-door: request spawn={spawn} agent_slot={agent} tick={}", world.tick);
            }
        }
    }

    pub fn sync_passages(&mut self, world: &mut gwe_headless::sim::WorldSim) {
        for p in &mut self.bodies {
            if !p.interactive || !p.door {
                continue;
            }
            let pose = p.body.and_then(|id| world.physics.body_transform(id));
            if p.passage_pose != pose {
                world.tactical_door_geometry_changed();
                p.passage_pose = pose;
            }
            let clear = p.passage_clear_at(pose);
            let max_wait = (NPC_DOOR_WAIT_SECONDS * u64::from(world.hz)).max(120);
            let expired = p.npc_opening_since.is_some_and(|start| {
                world.tick.saturating_sub(start) >= max_wait
            });
            let npc_openable = p.npc_openable && !expired;
            if p.passage != Some((clear, npc_openable)) {
                world.set_interactive_door_passage(
                    p.spawn,
                    (p.center - p.half).to_array(),
                    (p.center + p.half).to_array(),
                    clear,
                    npc_openable,
                );
                if clear && p.npc_opening_since.take().is_some() {
                    log::info!("npc-door: passage clear spawn={} tick={}", p.spawn, world.tick);
                } else if expired && !clear {
                    log::info!("npc-door: passage blocked spawn={} tick={}", p.spawn, world.tick);
                }
                p.passage = Some((clear, npc_openable));
            }
        }
    }

    pub fn before_tick(
        &mut self,
        world: &mut RapierPhysicsWorld,
        aim: Option<WeaponAim>,
        local_actor: Option<&gwe_lua_api::SharedActor>,
    ) -> Result<(), String> {
        self.before_timed_tick(world, aim, local_actor, 0)
    }

    pub fn before_timed_tick(
        &mut self,
        world: &mut RapierPhysicsWorld,
        aim: Option<WeaponAim>,
        local_actor: Option<&gwe_lua_api::SharedActor>,
        world_ms: u64,
    ) -> Result<(), String> {
        self.carry(world, aim)?;
        for p in &mut self.bodies {
            p.before_tick(world)?;
        }
        if let Some(grenades) = &mut self.grenades {
            grenades.tick_at(world, aim, local_actor, world_ms);
        }
        Ok(())
    }

    fn advance_local(
        &mut self,
        world: &mut RapierPhysicsWorld,
        steps: usize,
        aim: Option<WeaponAim>,
    ) -> Result<(), String> {
        self.advance_local_water(world, steps, aim, None)
    }

    fn advance_local_water(
        &mut self,
        world: &mut RapierPhysicsWorld,
        steps: usize,
        aim: Option<WeaponAim>,
        tracks: Option<&gwe_render::snow_tracks::SnowTracks>,
    ) -> Result<(), String> {
        for _ in 0..steps {
            self.before_tick(world, aim, None)?;
            if let Some(tracks) = tracks {
                self.load_ice(world, tracks, 1. / 60.);
            }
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
            let aim = player.as_deref().map(crate::weapon_app::aim_from_player);
            let tracks = player.as_deref().and_then(|pl| pl.climate_tracks()).cloned();
            let world = player
                .and_then(|pl| pl.physics_world_mut(None))
                .ok_or("missing physics world")?;
            // Standalone player movement does not advance rigid bodies.
            self.advance_local_water(world, steps, aim, tracks.as_ref())?;
            world
        };
        if let Some(grenades) = &mut self.grenades {
            grenades.render(renderer);
        }
        self.render_poses(renderer, world, self.bodies.len() == 1)
    }

    pub fn update_network(
        &mut self,
        renderer: &mut Renderer,
        world: &dyn PhysicsWorld,
    ) -> Result<(), String> {
        if let Some(grenades) = &mut self.grenades {
            grenades.render(renderer);
        }
        self.render_poses(renderer, world, false)
    }

    fn render_poses(
        &mut self,
        renderer: &mut Renderer,
        world: &dyn PhysicsWorld,
        log_pose: bool,
    ) -> Result<(), String> {
        for body in &mut self.bodies {
            body.sync(renderer, world, log_pose)?;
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
        let mut visuals = Vec::new();
        let mut vertices = usize::MAX..0;
        let mut batches = usize::MAX..0;
        // statics.rs emits contiguous, private vertices per spawn, even
        // when its material parts share batches with other objects.
        for &(id, visual) in &level.static_visuals {
            if id != obj.spawn_id {
                continue;
            }
            visuals.push(visual);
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
            visuals,
            spawn: obj.spawn_id as u64,
            opened: false,
            npc_openable: level.npc_openable_doors.contains(&obj.spawn_id),
            door_box: level.door_boxes.get(&obj.spawn_id).copied(),
            npc_opening_since: None,
            passage: None,
            passage_pose: None,
            center: (lo + hi) * 0.5,
            half: ((hi - lo) * 0.5).max(Vec3::splat(0.01)),
            tick: 0,
            previous: None,
            model_light: false,
            body: None,
            server_body: None,
            vertices,
            batches,
            frame: rest.clone(),
            rest,
            pivot,
            door,
        })
    }

    fn toggle_door(&mut self) {
        self.opened = !self.opened;
        self.npc_opening_since = None;
    }

    fn request_npc_open(&mut self, tick: u64) -> bool {
        if !self.interactive || !self.door || !self.npc_openable || self.opened {
            return false;
        }
        self.opened = true;
        self.npc_opening_since = Some(tick);
        true
    }

    #[cfg(test)]
    fn passage_clear(&self, world: &dyn PhysicsWorld) -> bool {
        self.passage_clear_at(self.body.and_then(|id| world.body_transform(id)))
    }

    fn passage_clear_at(&self, pose: Option<Transform>) -> bool {
        // Publish only a completed physical rotation, never the requested
        // target. Closing immediately reserves the passage again.
        self.opened
            && self.tick == 60
            && pose.is_some_and(|t| {
                    let rotation = Quat::from_array(t.rotation.to_array());
                    rotation
                        .dot(Quat::from_rotation_y(std::f32::consts::FRAC_PI_2))
                        .abs()
                        > 0.9999999
                })
    }

    fn hinge_pose(&self, tick: f32) -> Transform {
        let phase = 0.5 - 0.5 * (tick * std::f32::consts::TAU / 120.).cos();
        let rotation = Quat::from_rotation_y(phase * std::f32::consts::FRAC_PI_2);
        let center = self.pivot + rotation * (self.center - self.pivot);
        Transform::new(
            V::from_array(center.to_array()),
            gwe_physics::Quat::from_array(rotation.to_array()),
        )
    }

    fn swing_blocked(&self, world: &RapierPhysicsWorld, id: BodyId, target: u64) -> bool {
        // Sample the arc in bounded subdivisions. The horizontal padding covers
        // motion between samples, and the inset allows shallow frame and floor contact.
        const SAMPLES: usize = 8;
        let radius = (self.half + (self.center - self.pivot).abs()).length();
        let padding = radius * std::f32::consts::PI.powi(2) / (480. * SAMPLES as f32);
        let half = (self.half - Vec3::splat(0.015)).max(Vec3::splat(0.005))
            + Vec3::new(padding, 0., padding);
        // A visual can include trim outside the authored leaf collider.
        // Keep the visual bounds for props, characters and the physical body.
        let panel = (self.npc_openable && self.half.y >= 0.9
            && self.half.x.max(self.half.z) >= 0.35).then(|| {
            let inset = Vec3::splat(0.09);
            let fallback = (self.half - inset).max(Vec3::splat(0.005)).min(half);
            self.door_box.and_then(|bounds| {
                let min = (Vec3::from_slice(&bounds[..3]) - self.center).max(-half);
                let max = (Vec3::from_slice(&bounds[3..]) - self.center).min(half);
                let extent = (max - min) * 0.5;
                (extent.is_finite() && extent.min_element() >= 0.01).then(|| {
                    // Allow one extra centimetre for the visual pivot offset
                    // from the authored hinge (Cordon trader frame).
                    ((min + max) * 0.5, (extent - Vec3::splat(0.10)).max(Vec3::splat(0.005)))
                })
            }).unwrap_or((Vec3::ZERO, fallback))
        });
        (1..=SAMPLES).any(|sample| {
            let time = self.tick as f32
                + (target as f32 - self.tick as f32) * sample as f32 / SAMPLES as f32;
            let pose = self.hinge_pose(time);
            let outer = V::from_array(half.to_array());
            if let Some((offset, inner)) = panel {
                world.door_panel_pose_blocked(
                    id, pose, outer, V::from_array(offset.to_array()), V::from_array(inner.to_array()),
                )
            } else {
                world.prop_box_blocked(id, pose, outer, V::ZERO)
            }
        })
    }

    fn descriptor(&self) -> BodyDesc {
        let shape = ColliderShape::box_shape(V::from_array(self.half.to_array()));
        let desc = if self.door {
            BodyDesc::kinematic(shape)
        } else {
            BodyDesc::dynamic(shape)
                .with_mass(1.)
                .with_ccd()
                .with_damping(0.3, 1.)
        };
        desc.at(V::from_array(self.center.to_array()))
    }

    pub fn before_tick(&mut self, world: &mut RapierPhysicsWorld) -> Result<(), String> {
        let id = match self.body {
            Some(id) => id,
            None => {
                let id = world.add_body(&self.descriptor()).map_err(|e| e.to_string())?;
                self.body = Some(id);
                id
            }
        };
        if self.door {
            let target = if !self.interactive {
                self.tick
            } else if self.opened {
                (self.tick + 1).min(60)
            } else {
                self.tick.saturating_sub(1)
            };
            if !self.interactive || (target != self.tick && !self.swing_blocked(world, id, target))
            {
                world
                    .set_body_next_kinematic_transform(id, self.hinge_pose(target as f32))
                    .map_err(|e| e.to_string())?;
                self.tick = target;
            }
        } else if !self.interactive && self.tick == 1 {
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
        let model_light = renderer.dynamic_model_light();
        if self.model_light == model_light && self.previous
            .is_some_and(|p| p.position == pose.position && p.rotation == pose.rotation)
        {
            return Ok(());
        }
        self.pose(pose);
        if model_light || self.model_light {
            let center = Vec3::from_array(pose.position.to_array());
            let rotation = Quat::from_array(pose.rotation.to_array());
            let vertical_extent = (rotation.conjugate() * Vec3::Y).abs().dot(self.half);
            let probe = renderer.moving_model_light(center - Vec3::Y * vertical_extent);
            for (src, dst) in self.rest.chunks_exact(STRIDE).zip(self.frame.chunks_exact_mut(STRIDE)) {
                if src[9] == -65536. {
                    dst[8..10].copy_from_slice(&probe.unwrap_or([src[8], src[9]]));
                }
            }
        }
        renderer
            .update_world_vertices(&self.frame, self.vertices.clone(), self.batches.clone())
            .map_err(|e| e.to_string())?;
        self.previous = Some(pose);
        self.model_light = model_light;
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
            visuals: vec![0],
            vertices: 3..4,
            batches: 1..2,
            frame: rest.clone(),
            rest,
            pivot: Vec3::X,
            door: true,
            interactive: false,
            spawn: 42,
            opened: false,
            npc_openable: false,
            door_box: None,
            npc_opening_since: None,
            passage: None,
            passage_pose: None,
            body: None,
            server_body: None,
            center: Vec3::new(1.5, 0., 0.),
            half: Vec3::new(0.5, 0.2, 0.05),
            tick: 0,
            previous: None,
            model_light: false,
        }
    }

    #[test]
    fn p115_dynamic_obstacle_in_door_trim_still_blocks_motion() {
        let mut world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let mut door = sample_door();
        door.half = Vec3::new(0.5, 1.1, 0.12);
        door.interactive = true;
        door.npc_openable = true;
        door.before_tick(&mut world).unwrap();
        world.step(1. / 60.);
        let block = world.add_body(
            &BodyDesc::dynamic(ColliderShape::cuboid(0.01, 0.01, 0.01))
                .at(V::new(1.5, 1.05, 0.))
        ).unwrap();
        world.step(1. / 60.);
        assert!(door.request_npc_open(1));
        door.before_tick(&mut world).unwrap();
        assert_eq!(door.tick, 0);
        world.remove_body(block).unwrap();
        world.step(1. / 60.);
        door.before_tick(&mut world).unwrap();
        assert_eq!(door.tick, 1);
    }

    #[test]
    fn p115_npc_door_uses_spawn_lock_and_opens_physical_passage() {
        let inline = "[logic]\nactive = ph_door@closed\n[ph_door@closed]\nlocked = false";
        let external = "[logic]\ncfg = scripts\\door.ltx";
        assert!(npc_can_open_door(external, |path| {
            assert_eq!(path, "scripts/door.ltx");
            Some(LtxDocument::parse(inline))
        }));
        assert!(!npc_can_open_door(external, |_| None));
        assert!(!npc_can_open_door(&inline.replace("locked = false", "locked = true"), |_| None));
        assert!(!npc_can_open_door(&format!("{inline}\nnot_for_npc = true"), |_| None));

        let mut door = sample_door();
        door.interactive = true;
        let mut world = RapierPhysicsWorld::new();
        door.before_tick(&mut world).unwrap();
        assert!(!door.request_npc_open(0));
        assert!(!door.passage_clear(&world));
        door.npc_openable = true;
        assert!(door.request_npc_open(1));
        assert!(!door.request_npc_open(2));
        for _ in 0..59 {
            door.before_tick(&mut world).unwrap();
            world.step(1. / 60.);
            assert!(!door.passage_clear(&world));
        }
        door.before_tick(&mut world).unwrap();
        assert!(!door.passage_clear(&world));
        world.step(1. / 60.);
        assert!(door.passage_clear(&world));
    }

    #[test]
    fn network_door_archive_restores_the_host_pose_and_rejects_foreign_spawns() {
        let mut host_world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let mut door = sample_door();
        door.interactive = true;
        door.opened = true;
        let mut host = Props {
            bodies: vec![door],
            held: None,
            remote_grabs: Default::default(),
            replica_holders: Vec::new(),
            ragdolls: Default::default(),
            grenades: Some(Grenades::default()),
        };
        host.advance_local(&mut host_world, 60, None).unwrap();
        let archive = host.encode_state(&host_world).unwrap();
        let wire = PhysicsState::encode_travel_doors(Some(&archive)).unwrap();
        let mut client_world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let mut client = Props {
            bodies: vec![sample_door()],
            held: None,
            remote_grabs: Default::default(),
            replica_holders: Vec::new(),
            ragdolls: Default::default(),
            grenades: Some(Grenades::default()),
        };
        let state = PhysicsState::decode_travel_doors(&wire, &client).unwrap();
        client.restore_state(&mut client_world, state, None).unwrap();
        assert_eq!(client.encode_state(&client_world).unwrap(), archive);
        assert_eq!(client_world.body_count(), 1);
        client.bodies[0].spawn += 1;
        assert!(PhysicsState::decode_travel_doors(&wire, &client).is_err());
        client.bodies[0].door = false;
        let dynamic_archive = client.encode_state(&client_world).unwrap();
        assert!(PhysicsState::encode_travel_doors(Some(&dynamic_archive)).is_err());
    }

    #[test]
    fn network_props_publish_changed_poses_without_replacing_colliders() {
        let mut door = sample_door();
        door.interactive = true;
        let mut crate_prop = door.clone();
        crate_prop.door = false;
        crate_prop.spawn += 1;
        crate_prop.center = Vec3::new(1.5, 0., 5.);
        let template = Props {
            bodies: vec![door, crate_prop],
            held: None,
            remote_grabs: Default::default(),
            replica_holders: Vec::new(),
            ragdolls: Default::default(),
            grenades: None,
        };
        let mut host = template.clone();
        let mut client = template;
        let mut host_world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let mut server_world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let mut client_world = RapierPhysicsWorld::with_gravity(V::ZERO);
        host.advance_local(&mut host_world, 1, None).unwrap();

        // A restored crate transitions to a kinematic replica once.
        client.advance_local(&mut client_world, 1, None).unwrap();
        let old_crate = client.bodies[1].body.unwrap();
        client.install_network_colliders(&mut client_world).unwrap();
        assert_eq!(client_world.body_kind(old_crate), None);
        host.sync_server_colliders(&host_world, &mut server_world)
            .unwrap();
        let client_ids: Vec<_> = client.bodies.iter().map(|prop| prop.body).collect();
        let server_ids: Vec<_> = host.bodies.iter().map(|prop| prop.server_body).collect();
        let door_aim = WeaponAim {
            origin: [1.5, 0., -1.],
            direction: [0., 0., 1.],
        };
        let crate_aim = WeaponAim {
            origin: [1.5, 0., 4.],
            ..door_aim
        };
        let hit = |world: &dyn PhysicsWorld, aim: WeaponAim| {
            world
                .cast_ray_world(V::from_array(aim.origin), V::from_array(aim.direction), 2.)
                .body
        };
        let walk = |world: &mut RapierPhysicsWorld, z| {
            let desc = gwe_physics::CharacterControllerDesc::human(V::new(1.6, 0., z));
            let id = world.create_character(&desc).unwrap();
            let dz = world.move_character(id, V::Z * 12., 0.1).unwrap().translation.z;
            world.remove_character(id).unwrap();
            dz
        };
        for world in [&mut client_world, &mut server_world] {
            assert!(walk(world, -1.) < 0.99);
            assert!(walk(world, 4.) < 0.99);
        }
        assert_eq!(hit(&server_world, door_aim), server_ids[0]);
        assert_eq!(hit(&client_world, door_aim), client_ids[0]);
        let door_spawn = client.network_interaction_target(&client_world, door_aim).unwrap();
        let peer = PeerId::FIRST_CLIENT;
        assert!(!host.interact_remote(&host_world, peer, door_spawn, crate_aim));
        assert!(host.interact_remote(&host_world, peer, door_spawn, door_aim));

        host.advance_local(&mut host_world, 60, None).unwrap();
        let crate_id = host.bodies[1].body.unwrap();
        let mut crate_pose = host_world.body_transform(crate_id).unwrap();
        crate_pose.position.x += 2.;
        crate_pose.rotation = gwe_physics::Quat::from_array(Quat::from_rotation_y(0.7).to_array());
        host_world.set_body_transform(crate_id, crate_pose).unwrap();
        host_world.step(1. / 60.);
        let snapshot = host.encode_network_state(&host_world).unwrap();
        // PRP4 ends with active grenade and recent blast counts.
        assert_eq!(snapshot.len(), 6 + 6 + 33 + 2 + 2);

        // A bad spawn or truncated record cannot move the valid door earlier in the payload.
        let mut foreign = snapshot.clone();
        foreign[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(client
            .apply_network_state(&mut client_world, &foreign)
            .is_err());
        assert!(client
            .apply_network_state(&mut client_world, &snapshot[..snapshot.len() - 1])
            .is_err());
        assert_eq!(hit(&client_world, door_aim), client_ids[0]);

        for _ in 0..2 {
            client
                .apply_network_state(&mut client_world, &snapshot)
                .unwrap();
            host.sync_server_colliders(&host_world, &mut server_world)
                .unwrap();
            for (world, ids) in [(&client_world, &client_ids), (&server_world, &server_ids)] {
                assert_eq!(world.body_count(), 2);
                assert_eq!(hit(world, door_aim), None);
                assert_eq!(hit(world, crate_aim), None);
                let moved_aim = WeaponAim {
                    origin: [3.5, 0., 4.],
                    ..crate_aim
                };
                assert_eq!(hit(world, moved_aim), ids[1]);
                let rotation = world.body_transform(ids[1].unwrap()).unwrap().rotation;
                assert!(
                    (Quat::from_array(rotation.to_array()).dot(Quat::from_rotation_y(0.7)) - 1.)
                        .abs()
                        < 1e-5
                );
            }
            for world in [&mut client_world, &mut server_world] {
                assert!(walk(world, -1.) > 1.15);
                assert!(walk(world, 4.) > 1.15);
            }
            assert!(client.bodies[0].passage_clear(&client_world));
        }
    }

    #[test]
    fn interact_obeys_reach_and_cover_and_changes_physical_passage() {
        let mut world = gwe_physics_rapier::RapierPhysicsWorld::new();
        let mut door = sample_door();
        door.interactive = true;
        let mut props = Props {
            bodies: vec![door],
            held: None,
            remote_grabs: Default::default(),
            replica_holders: Vec::new(),
            ragdolls: Default::default(),
            grenades: None,
        };
        let aim = |z| crate::weapon_app::WeaponAim {
            origin: [1.5, 0., z],
            direction: [0., 0., 1.],
        };
        props.advance_local(&mut world, 90, None).unwrap();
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
        props.advance_local(&mut world, 60, None).unwrap();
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
        props.advance_local(&mut world, 60, None).unwrap();
        assert_eq!(
            world.cast_ray_world(V::new(1.5, 0., -1.), V::Z, 2.).body,
            props.bodies[0].body
        );
    }

    #[test]
    fn interactive_physics_restores_mid_swing_crate_motion_and_live_fuse() {
        let mut world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let mut door = sample_door();
        door.interactive = true;
        door.opened = true;
        let mut crate_prop = sample_door();
        crate_prop.door = false;
        crate_prop.interactive = true;
        crate_prop.spawn += 1;
        crate_prop.center = Vec3::new(0., 0., 8.);
        let mut props = Props {
            bodies: vec![door, crate_prop],
            held: None,
            remote_grabs: Default::default(),
            replica_holders: Vec::new(),
            ragdolls: Default::default(),
            grenades: Some(Grenades::default()),
        };
        let inventory = gwe_lua_api::SharedInventory::empty();
        inventory.add("grenade_rgd5", 1);
        let actor = gwe_lua_api::SharedActor::new(Default::default(), inventory.clone());
        let release = WeaponAim {
            origin: [0., 0., -10.],
            direction: [-1., 0., 0.],
        };
        props.queue_grenade(actor.clone());
        props.advance_local(&mut world, 20, Some(release)).unwrap();
        assert_eq!(inventory.count("grenade_rgd5"), 0);
        let crate_id = props.bodies[1].body.unwrap();
        world.apply_impulse(crate_id, V::new(0., 0., 2.)).unwrap();
        let crate_pose = world.body_transform(crate_id).unwrap();
        let crate_speed = world.body_velocity(crate_id).unwrap();
        let saved = props.encode_state(&world).unwrap();

        // Missing recipients and malformed bytes are refused before restoration.
        assert!(PhysicsState::decode(&saved, &props, false).is_err());
        assert!(PhysicsState::decode(&saved[..saved.len() - 1], &props, true).is_err());
        let mut invalid = saved.clone();
        invalid[2..10].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(PhysicsState::decode(&invalid, &props, true).is_err());
        assert_eq!(props.encode_state(&world).unwrap(), saved);

        for _ in 0..2 {
            props.advance_local(&mut world, 5, None).unwrap();
            let state = PhysicsState::decode(&saved, &props, true).unwrap();
            props.restore_state(&mut world, state, Some(&actor)).unwrap();
            assert_eq!(world.body_count(), 3);
            assert_eq!(props.bodies[0].tick, 20);
            assert!(props.bodies[0].opened);
            let restored = props.bodies[1].body.unwrap();
            assert_eq!(world.body_transform(restored).unwrap().position, crate_pose.position);
            assert_eq!(world.body_velocity(restored).unwrap().linear, crate_speed.linear);
            assert_eq!(inventory.count("grenade_rgd5"), 0);
        }
        // The throw tick leaves the full 150-tick fuse, then 19 ticks elapsed.
        props.advance_local(&mut world, 130, None).unwrap();
        assert_eq!(world.body_count(), 3);
        props.advance_local(&mut world, 1, None).unwrap();
        assert_eq!(world.body_count(), 2);
        props.advance_local(&mut world, 1, None).unwrap();
        assert_eq!(world.body_count(), 2);
        assert!(props.bodies[0].passage_clear(&world));

        props.restore_state(&mut world, PhysicsState::default(), Some(&actor)).unwrap();
        assert_eq!(world.body_count(), 2);
        assert_eq!(props.bodies[0].tick, 0);
        assert_eq!(props.bodies[1].center.to_array(), world.body_transform(props.bodies[1].body.unwrap()).unwrap().position.to_array());
    }

    #[test]
    fn closing_door_stops_for_an_obstacle_and_resumes_after_clearance() {
        let mut world = RapierPhysicsWorld::new();
        let mut door = sample_door();
        door.interactive = true;
        door.opened = true;
        let mut props = Props {
            bodies: vec![door],
            held: None,
            remote_grabs: Default::default(),
            replica_holders: Vec::new(),
            ragdolls: Default::default(),
            grenades: None,
        };
        props.advance_local(&mut world, 60, None).unwrap();
        let block = world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.1, 0.2, 0.1))
                    .at(V::new(1.4, 0., -0.4)),
            )
            .unwrap();
        world.step(1. / 60.);
        props.bodies[0].opened = false;
        props.advance_local(&mut world, 60, None).unwrap();
        let stalled = props.bodies[0].tick;
        assert!(stalled > 0 && stalled < 60);
        props.advance_local(&mut world, 10, None).unwrap();
        assert_eq!(props.bodies[0].tick, stalled);
        world.remove_body(block).unwrap();
        props.advance_local(&mut world, 60, None).unwrap();
        assert_eq!(props.bodies[0].tick, 0);
    }

    #[test]
    fn grab_moves_one_body_and_releases_without_recreating_it() {
        let mut world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let mut body = sample_door();
        body.door = false;
        body.interactive = true;
        let mut props = Props {
            bodies: vec![body],
            held: None,
            remote_grabs: Default::default(),
            replica_holders: Vec::new(),
            ragdolls: Default::default(),
            grenades: None,
        };
        props.advance_local(&mut world, 2, None).unwrap();
        let id = props.bodies[0].body.unwrap();
        let aim = WeaponAim {
            origin: [1.5, 0., -1.],
            direction: [0., 0., 1.],
        };
        assert!(props.interact(&world, aim));
        assert_eq!(props.held.unwrap().id, id);
        let moved_aim = WeaponAim {
            origin: [1.8, 0., -1.],
            ..aim
        };
        props
            .advance_local(&mut world, 15, Some(moved_aim))
            .unwrap();
        assert!(world.body_transform(id).unwrap().position.x > 1.6);
        assert!(props.interact(&world, moved_aim));
        assert!(props.held.is_none());
        assert_eq!(world.body_count(), 1);
    }

    #[test]
    fn remote_grabs_validate_target_and_exclude_other_players() {
        let mut world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let mut body = sample_door();
        body.door = false;
        body.interactive = true;
        let spawn = body.spawn as u32;
        let mut props = Props {
            bodies: vec![body],
            held: None,
            remote_grabs: Default::default(),
            replica_holders: Vec::new(),
            ragdolls: Default::default(),
            grenades: None,
        };
        let mut replica = props.clone();
        let mut replica_world = RapierPhysicsWorld::with_gravity(V::ZERO);
        props.advance_local(&mut world, 2, None).unwrap();
        let id = props.bodies[0].body.unwrap();
        let first = PeerId::FIRST_CLIENT;
        let second = PeerId::new(2);
        let aim = WeaponAim {
            origin: [1.5, 0., -1.],
            direction: [0., 0., 1.],
        };
        assert!(!props.interact_remote(&world, first, spawn + 1, aim));
        assert!(!props.interact_remote(&world, first, spawn, WeaponAim {
            origin: [1.5, 0., -3.],
            ..aim
        }));
        let wall = world.add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.5, 0.5, 0.05))
                .at(V::new(1.5, 0., -0.5)),
        ).unwrap();
        world.step(1. / 60.);
        assert!(!props.interact_remote(&world, first, spawn, aim));
        world.remove_body(wall).unwrap();
        world.step(1. / 60.);
        assert!(props.interact_remote(&world, first, spawn, aim));
        assert!(!props.interact_remote(&world, second, spawn, aim));
        assert!(!props.interact(&world, aim));
        props.release_remote(second);
        let snapshot = props.encode_network_state(&world).unwrap();
        replica.apply_network_state(&mut replica_world, &snapshot).unwrap();
        assert!(replica.replica_is_holding(first));
        assert!(!replica.replica_is_holding(second));

        let moved = WeaponAim { origin: [1.8, 0., -1.], ..aim };
        for _ in 0..15 {
            props.carry_remote(&mut world, |peer| (peer == first).then_some(moved)).unwrap();
            world.step(1. / 60.);
        }
        assert!(world.body_transform(id).unwrap().position.x > 1.6);
        props.release_remote(first);
        let snapshot = props.encode_network_state(&world).unwrap();
        replica.apply_network_state(&mut replica_world, &snapshot).unwrap();
        assert!(!replica.replica_is_holding(first));
        assert!(props.interact_remote(&world, second, spawn, moved));
        props.carry_remote(&mut world, |_| None).unwrap();
        assert!(props.remote_grabs.is_empty());
        assert_eq!(world.body_count(), 1);
    }

    #[test]
    fn occlusion_and_end_of_control_release_the_grab() {
        let mut world = RapierPhysicsWorld::with_gravity(V::ZERO);
        let mut body = sample_door();
        body.door = false;
        body.interactive = true;
        let mut props = Props {
            bodies: vec![body],
            held: None,
            remote_grabs: Default::default(),
            replica_holders: Vec::new(),
            ragdolls: Default::default(),
            grenades: None,
        };
        props.advance_local(&mut world, 2, None).unwrap();
        let id = props.bodies[0].body.unwrap();
        let aim = WeaponAim {
            origin: [1.5, 0., -1.],
            direction: [0., 0., 1.],
        };
        assert!(props.interact(&world, aim));
        let wall = world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.5, 0.5, 0.05))
                    .at(V::new(1.5, 0., -0.5)),
            )
            .unwrap();
        world.step(1. / 60.);
        props.advance_local(&mut world, 1, Some(aim)).unwrap();
        assert!(props.held.is_none());
        assert_eq!(world.body_velocity(id).unwrap().linear, V::ZERO);
        world.remove_body(wall).unwrap();
        world.step(1. / 60.);
        assert!(props.interact(&world, aim));
        props.advance_local(&mut world, 1, None).unwrap();
        assert!(props.held.is_none());
        assert_eq!(world.body_count(), 1);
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
            held: None,
            remote_grabs: Default::default(),
            replica_holders: Vec::new(),
            ragdolls: Default::default(),
            grenades: None,
        };
        group.advance_local(&mut world, 1, None).unwrap();
        assert_eq!(world.body_count(), 2);
        assert_ne!(group.bodies[0].body, group.bodies[1].body);
        group.advance_local(&mut world, 60, None).unwrap();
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
    let root = std::env::var("GWE_TEST_ROOT").unwrap();
    for level in ["labx8", "l01_escape", "l02_garbage"] {
        let mut scene = crate::level::load_cancelable(
            &root,
            Some(level),
            crate::level::LoadOptions {
                statics: true,
                prop_doors: true,
                ..Default::default()
            },
            &crate::startup::Cancel::default(),
        )
        .unwrap();
        if let Some(props) = Props::prepare(&mut scene, "interactive") {
            let count = props.bodies.iter().filter(|b| b.door).count();
            eprintln!(
                "{level}: {count} interactive doors of {} bodies",
                props.bodies.len()
            );
            if count > 0 {
                return;
            }
        }
    }
    panic!("no real interactive door");
}
