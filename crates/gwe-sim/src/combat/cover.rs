use gwe_configs::cover_profiles::{CoverPose, CoverProfile};
use gwe_configs::zone_tactics::Mode;
use gwe_physics::RaycastResult;

use super::*;

const PROBES_PER_TICK: usize = 4;
const RAYS_PER_PROBE: usize = 16;
const REACH: f32 = 1.8;
const LOW_EXPOSURE_HEIGHT: f32 = 0.82;

#[derive(Clone, Copy, Debug)]
pub(super) struct Probe {
    next_tick: u64,
    door_revision: u64,
    pose: Option<CoverPose>,
    exit: Option<Vec3>,
}

impl WorldSim {
    fn current_cover_probe(&self, slot: usize) -> Option<Probe> {
        self.agents[slot].combat.cover_probe
            .filter(|probe| probe.door_revision == self.tactical_door_revision)
    }

    fn cover_profiles_enabled(&self) -> bool {
        self.combat
            .zone_policy
            .is_some_and(|policy| policy.mode == Mode::Combat && policy.temporary_covers)
    }

    fn held_cover(&self, slot: usize, tick: u64) -> Option<Maneuver> {
        let agent = self.agents.get(slot)?;
        let state = &agent.combat;
        let maneuver = state.maneuver?;
        let threat = self.agents.get(maneuver.threat as usize)?;
        (maneuver.support.is_none()
            && !agent.removed
            && state.alive
            && state.target.is_none_or(|target| target == maneuver.threat)
            && !threat.removed
            && threat.combat.alive
            && tick < state.cover_until_tick)
            .then_some(maneuver)
    }

    /// Cached presentation pose of the slot's current held reservation.
    pub fn agent_cover_pose(&self, slot: usize) -> Option<CoverPose> {
        if !self.cover_profiles_enabled() {
            return None;
        }
        self.held_cover(slot, self.tick)?;
        self.current_cover_probe(slot)?.pose
    }

    pub(in crate::sim) fn combat_cover_profiles(&mut self, tick: u64, counters: &mut TickCounters) {
        if !self.cover_profiles_enabled() {
            return;
        }
        let policy = self.combat.zone_policy.unwrap();
        let _zone = gwe_profiler::zone!("combat/cover_profiles");
        // Prioritize lease refreshes, then oldest deferred candidates, with a
        // stable slot tiebreaker. The bounded prefix needs no per-tick allocation.
        let mut requests = [(true, u64::MAX, usize::MAX); PROBES_PER_TICK];
        let mut occupied = 0;
        for &slot in self.combat.tactical_slots.iter().flatten() {
            if self.held_cover(slot, tick).is_none() {
                continue;
            }
            let state = &self.agents[slot].combat;
            let probe = state.cover_probe;
            let current = self.current_cover_probe(slot);
            let occupied_here = current.is_some_and(|probe| probe.pose.is_some());
            occupied += usize::from(occupied_here);
            let due = probe.map_or(
                state
                    .cover_until_tick
                    .saturating_sub(self.combat.timing.cover_ticks),
                |probe| probe.next_tick,
            );
            if due <= tick || (probe.is_some() && current.is_none()) {
                let request = (!occupied_here, due, slot);
                if request < requests[PROBES_PER_TICK - 1] {
                    requests[PROBES_PER_TICK - 1] = request;
                    requests.sort_unstable();
                }
            }
        }

        for (new, _, slot) in requests.into_iter().take_while(|r| r.2 != usize::MAX) {
            if new && occupied >= policy.cover_limit {
                break;
            }
            let maneuver = self.held_cover(slot, tick).unwrap();
            let enemy = self.combat_ecs_pos(maneuver.threat as usize);
            let position = self.combat_ecs_pos(slot);
            let mut geometry = Geometry {
                physics: &self.physics,
                counters,
                left: RAYS_PER_PROBE,
            };
            let mut search = std::mem::take(&mut self.combat.search);
            let nav_step = |step: Vec3| {
                if !self.tactical_door_passage_clear(position, step) {
                    return false;
                }
                let floor = position.y - self.nav_y_offset;
                let filter = NodeFilter::floor(floor, NAV_ARRIVAL_HEIGHT.min(0.35));
                let clearance = crate::spawn_layout::SPAWN_MIN_SEPARATION;
                let occupied = |point: Vec3| {
                    let delta = point - step;
                    delta.y.abs() <= policy.floor
                        && delta.x * delta.x + delta.z * delta.z < clearance * clearance
                };
                let extent = Vec3::new(clearance, policy.floor, clearance);
                let mut blocked = false;
                search.visit_box_until(
                    &self.combat.pos,
                    &self.combat.scan_alive,
                    step - extent,
                    step + extent,
                    |other| {
                        blocked = other != slot && !self.agents[other].removed
                            && self.agents[other].combat.alive && occupied(self.combat.pos[other]);
                        blocked
                    },
                );
                if blocked {
                    return false;
                }
                self.nav.as_ref().is_some_and(|graph| {
                    graph
                        .nearest_node_filtered([step.x, floor, step.z], 0.45, &filter)
                        .is_some_and(|node| {
                            graph.can_reach_with_options(maneuver.node, node, &self.nav_options)
                                == Some(true)
                                && !self.combat.tactical_slots.iter().flatten().any(|&other| {
                                    let state = &self.agents[other].combat;
                                    other != slot && (state.maneuver.is_some_and(|maneuver| {
                                        maneuver.node == node || occupied(maneuver.destination)
                                    }) || (self.held_cover(other, tick).is_some()
                                        && self.current_cover_probe(other).and_then(|probe| probe.exit)
                                            .is_some_and(occupied)))
                                })
                        })
                })
            };
            let result = classify(&mut geometry, position, enemy, nav_step);
            self.combat.search = search;
            // The new geometry has now passed all checks. Reuse only the
            // animation clock if the same profile survived a moving door.
            // Never reuse a stale exit or visibility result.
            let previous = self.agents[slot].combat.cover_probe.and_then(|probe| probe.pose);
            let pose = result.map(|(profile, yaw, _)| CoverPose {
                profile,
                yaw,
                since_tick: previous
                    .filter(|pose| pose.profile == profile)
                    .map_or(tick, |pose| pose.since_tick),
            });
            occupied -= usize::from(!new);
            occupied += usize::from(pose.is_some());
            self.agents[slot].combat.cover_probe = Some(Probe {
                next_tick: tick.saturating_add(policy.cover_interval.max(1)),
                door_revision: self.tactical_door_revision,
                pose,
                exit: result.map(|(_, _, exit)| exit),
            });
        }
    }
}

struct Geometry<'a, P> {
    physics: &'a P,
    counters: &'a mut TickCounters,
    left: usize,
}

impl<P: PhysicsWorld> Geometry<'_, P> {
    fn ray(&mut self, origin: Vec3, direction: Vec3, length: f32) -> Option<RaycastResult> {
        self.left = self.left.checked_sub(1)?;
        let hit = self.physics.cast_ray_world(origin, direction, length);
        self.counters.raycasts += 1;
        self.counters.ray_hits += u64::from(hit.hit);
        Some(hit)
    }

    fn clear(&mut self, from: Vec3, to: Vec3) -> bool {
        let delta = to - from;
        self.ray(from, delta, delta.length())
            .is_some_and(|hit| !hit.hit)
    }
}

fn classify(
    geometry: &mut Geometry<'_, impl PhysicsWorld>,
    own: Vec3,
    enemy: Vec3,
    mut nav_step: impl FnMut(Vec3) -> bool,
) -> Option<(CoverProfile, f32, Vec3)> {
    let toward = Vec3::new(enemy.x - own.x, 0., enemy.z - own.z).try_normalize()?;
    let right = Vec3::new(toward.z, 0., -toward.x);
    let point = |side: f32, up: f32| own + right * side + Vec3::Y * up;
    let eye = point(0., COMBAT_EYE_HEIGHT);
    let target = enemy + Vec3::Y * COMBAT_EYE_HEIGHT;
    let front = geometry.ray(own, toward, REACH)?;
    if !front.hit || !(0.35..=REACH).contains(&front.distance) || front.normal.y.abs() > 0.25 {
        return None;
    }

    let standing = point(0., LOW_EXPOSURE_HEIGHT);
    let upper = geometry.ray(standing, toward, REACH)?;
    if !upper.hit && -front.normal.dot(toward) >= 0.85 {
        let broad = [-0.32, 0.32].into_iter().all(|side| {
            geometry
                .ray(point(side, 0.), toward, REACH)
                .is_some_and(|hit| {
                    hit.hit
                        && (hit.distance - front.distance).abs() <= 0.4
                        && hit.normal.dot(front.normal) >= 0.9
                })
        });
        let exit = own - toward * 1.2;
        if broad && nav_step(exit) && geometry.clear(standing, target)
            && geometry.clear(own, exit)
            && geometry.clear(standing, exit + Vec3::Y * LOW_EXPOSURE_HEIGHT)
        {
            // Reservation checks already require protection at combat eye height.
            // Distinguish the two profiles in the remaining band below exposure.
            let divider = (COMBAT_EYE_HEIGHT + LOW_EXPOSURE_HEIGHT) * 0.5;
            if geometry.ray(point(0., divider), toward, REACH)?.hit {
                return Some((CoverProfile::LowWall, yaw(-front.normal), exit));
            }
            return Some((CoverProfile::LowBlock, yaw(-front.normal), exit));
        }
        return None;
    }

    if upper.hit {
        let curved = [-0.16, 0.16].into_iter().all(|side| {
            geometry
                .ray(point(side, LOW_EXPOSURE_HEIGHT), toward, REACH)
                .is_some_and(|hit| {
                    hit.hit
                        && hit.body == upper.body
                        && (hit.distance - upper.distance).abs() <= 0.3
                        && (hit.normal - upper.normal).dot(right) * side.signum() >= 0.20
                })
        });
        if curved {
            // The tree families enter facing away from the trunk. Their
            // authored left is therefore the right side of the fire bearing.
            for (side, profile) in [
                (0.9, CoverProfile::TreeLeft),
                (-0.9, CoverProfile::TreeRight),
            ] {
                let step = point(side, 0.);
                let exposed = point(side, COMBAT_EYE_HEIGHT);
                if nav_step(step) && geometry.clear(own, step)
                    && geometry.clear(eye, exposed) && geometry.clear(exposed, target)
                {
                    return Some((profile, profile.entry_yaw(yaw(toward)), step));
                }
            }
            return None;
        }
    }

    let face = -front.normal;
    let face = Vec3::new(face.x, 0., face.z).try_normalize()?;
    for (side, profile) in [
        (-0.65, CoverProfile::CornerLeft),
        (0.65, CoverProfile::CornerRight),
    ] {
        let fire = yaw(face) + profile.fire_offset();
        let sector = Vec3::new(fire.sin(), 0., fire.cos());
        let step = point(side, 0.);
        let exposed = point(side, COMBAT_EYE_HEIGHT);
        if sector.dot(toward) >= 0.75
            && nav_step(step)
            && geometry.clear(own, step)
            && geometry.clear(eye, exposed)
            && geometry.clear(exposed, target)
        {
            return Some((profile, yaw(face), step));
        }
    }
    None
}

fn yaw(direction: Vec3) -> f32 {
    direction.x.atan2(direction.z)
}


impl WorldSim {
    /// Places a hostile pair for QA on the real Cordon navigation mesh.
    #[doc(hidden)]
    pub fn setup_escape_duel(&mut self) -> Result<(), String> {
        if !self.config_level.eq_ignore_ascii_case("l01_escape")
            || self.tick != 0
            || self.agents.len() != 2
            || self.nav.as_ref().is_none()
            || !self.cover_profiles_enabled()
        {
            return Err("Cordon duel requires a fresh l01_escape combat world with two NPCs, navigation and temporary covers".into());
        }

        let positions = [
            Vec3::new(-189.70001, -18.983978, -163.1),
            Vec3::new(-177.1, -19.08193, -172.20001),
        ];
        for (slot, position) in positions.into_iter().enumerate() {
            if !self.remove_agent(slot) || !self.respawn_agent(slot, Some(position)) {
                return Err(format!("Cordon duel spawn failed for slot {slot}"));
            }
        }
        self.physics.step(self.dt);
        Ok(())
    }

    /// Collision floor shared by the combat regression and the windowed capture fixture.
    #[doc(hidden)]
    pub fn cover_capture_floor() -> CformMesh {
        use gwe_assets_xray::level::CformFace;

        CformMesh {
            version: 4,
            declared_verts: 4,
            declared_faces: 2,
            aabb: [-30., 0., -30., 30., 0., 30.],
            vertices: vec![[-30., 0., -30.], [30., 0., -30.], [30., 0., 30.], [-30., 0., 30.]],
            faces: vec![
                CformFace { v: [0, 2, 1], ..Default::default() },
                CformFace { v: [0, 3, 2], ..Default::default() },
            ],
            ..Default::default()
        }
    }

    /// The cover fixture's single obstacle, also used to build its visible mesh.
    #[doc(hidden)]
    pub fn cover_capture_obstacle(profile: CoverProfile) -> (ColliderShape, Vec3) {
        // A slab, a shorter chest-high block, two mirrored wall ends,
        // and a trunk. The center is aligned with the arrival point.
        match profile {
            CoverProfile::LowWall => (ColliderShape::cuboid(1.5, 0.85, 0.1), Vec3::new(0.28, 0.85, 1.15)),
            CoverProfile::LowBlock => (ColliderShape::cuboid(1.5, 0.79, 0.1), Vec3::new(0.28, 0.79, 1.15)),
            CoverProfile::CornerLeft => (ColliderShape::cuboid(0.65, 1.15, 0.1), Vec3::new(0.55, 1.15, 1.15)),
            CoverProfile::CornerRight => (ColliderShape::cuboid(0.65, 1.15, 0.1), Vec3::new(-0.22, 1.15, 1.15)),
            CoverProfile::TreeLeft | CoverProfile::TreeRight => (ColliderShape::capsule(1.25, 0.35), Vec3::new(0.28, 1.5, 1.15)),
        }
    }

    /// Runs the same two-NPC encounter used by the cover regression.
    #[doc(hidden)]
    pub fn new_cover_capture(config: &SimConfig, profile: CoverProfile) -> Result<Self, String> {
        let config = SimConfig {
            root: config.root.clone(),
            level: config.level.clone(),
            agents: 2,
            combat: true,
            no_nav: true,
            hz: 60,
            ..Default::default()
        };
        let mut sim = Self::new_with_cform(&config, Some((&Self::cover_capture_floor(), 0)))?;
        sim.setup_cover_capture(profile)?;
        Ok(sim)
    }

    fn setup_cover_capture(&mut self, profile: CoverProfile) -> Result<(), String> {
        use gwe_configs::zone_tactics::Policy;
        use gwe_nav::{NodeDef, INVALID_NODE};

        let mut policy = Policy::parse(
            include_str!("../../../../plans/zone-tactics/zone_tactics.ltx"), 60,
        )?;
        policy.mode = Mode::Combat;

        self.combat.zone_policy = Some(policy);
        self.nav_y_offset = 0.92;
        // The one-way approach from the east gives TreeRight its only
        // available exit. All other profiles may step in either direction.
        let east = if profile == CoverProfile::TreeRight { INVALID_NODE } else { 1 };
        let node = |x, z, links| NodeDef { position: [x, 0., z], links };
        let nodes = [
            node(2., 0., [1, INVALID_NODE, INVALID_NODE, INVALID_NODE]),
            node(1., 0., [0, 2, INVALID_NODE, INVALID_NODE]),
            node(0., 0., [east, 3, 4, INVALID_NODE]),
            node(-0.65, 0., [2, INVALID_NODE, INVALID_NODE, INVALID_NODE]),
            node(0.28, -1.2, [2, INVALID_NODE, INVALID_NODE, INVALID_NODE]),
        ];
        self.nav = sim_snapshot::WorldNav::new(Some(NavGraph::from_nodes(
            0.5, 1., [-30., -1., -30.], [30., 3., 30.], &nodes,
        ).map_err(|e| format!("cover fixture nav: {e:?}"))?));
        let (shape, position) = Self::cover_capture_obstacle(profile);
        self.physics.add_body(&BodyDesc::static_body(shape).at(position))
            .map_err(|e| format!("cover fixture collider: {e:?}"))?;
        for (slot, x, z) in [(0, 2., 0.), (1, 0.28, 18.)] {
            if !self.remove_agent(slot) || !self.respawn_agent(slot, Some(Vec3::new(x, self.nav_y_offset, z))) {
                return Err(format!("cover fixture spawn failed for slot {slot}"));
            }
        }
        self.physics.step(self.dt);
        // Seed pressure from a hostile NPC. Leave reservation, travel,
        // arrival and presentation to the same ticks as ordinary combat.
        self.agents[0].combat.pressure_source = Some(1);
        self.agents[0].combat.suppressed_until = 120;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires GWE_TEST_ROOT for the simulation asset root"]
    fn p2zt_all_cover_profiles_reached_in_combat() {
        let config = SimConfig {
            root: std::env::var("GWE_TEST_ROOT").unwrap(),
            level: "labx8".into(),
            agents: 2,
            combat: true,
            no_nav: true,
            hz: 60,
            ..Default::default()
        };
        for expected in CoverProfile::ALL {
            let mut sim = WorldSim::new_cover_capture(&config, expected).unwrap();
            let mut traveled = false;
            let mut observed = None;
            for _ in 0..100 {
                sim.tick();
                if sim.agents[0].combat.maneuver.is_some() && sim.agents[0].combat.cover_until_tick == 0 {
                    traveled = true;
                    assert!(sim.agent_cover_pose(0).is_none());
                }
                if let Some(pose) = sim.agent_cover_pose(0) {
                    observed = Some(pose);
                    break;
                }
            }
            assert!(traveled, "{expected:?} never reserved cover");
            let pose = observed.unwrap_or_else(|| panic!(
                "{expected:?} never held a profile, position={:?}, enemy={:?}, reserved={:?}, covers={}",
                sim.combat_ecs_pos(0), sim.combat_ecs_pos(1), sim.agents[0].combat.maneuver, sim.combat.covers,
            ));
            assert_eq!(pose.profile, expected);
            assert!(pose.yaw.is_finite() && pose.since_tick < sim.tick);
            assert!(sim.remove_agent(1));
            sim.tick();
            assert!(sim.agent_cover_pose(0).is_none(), "{expected:?} survived threat removal");
        }
    }

    #[test]
    #[ignore = "requires Factory assets and navigation"]
    fn real_factory_held_cover_profiles() {
        use gwe_configs::zone_tactics::Policy;
        let mut sim = WorldSim::new(&SimConfig {
            root: std::env::var("GWE_ROOT").unwrap(),
            level: "factory".into(),
            agents: 1000,
            combat: true,
            hz: 60,
            nav_budget_us: 0,
            plan_budget_us: 0,
            ..Default::default()
        }).unwrap();
        let mut policy = Policy::parse(
            include_str!("../../../../plans/zone-tactics/zone_tactics.ltx"), 60,
        ).unwrap();
        policy.mode = Mode::Combat;
        sim.combat.zone_policy = Some(policy);
        let mut starts = std::collections::BTreeMap::new();
        let mut peak = 0;
        let mut held_ticks = 0;
        for _ in 0..600 {
            sim.tick();
            let mut active = 0;
            for slot in 0..sim.agents.len() {
                if let Some(pose) = sim.agent_cover_pose(slot) {
                    assert!(pose.yaw.is_finite() && pose.since_tick <= sim.tick);
                    if pose.since_tick + 1 == sim.tick {
                        *starts.entry(pose.profile).or_insert(0usize) += 1;
                    }
                    active += 1;
                }
            }
            peak = peak.max(active);
            held_ticks += active;
        }
        println!("factory cover starts={starts:?} peak={peak} held_agent_ticks={held_ticks}");
        assert!(peak <= policy.cover_limit);
        assert!(held_ticks > 0, "no real held pose reached presentation");
    }

    #[test]
    #[ignore = "requires installed levels and an enabled Zone Tactics profile in GWE_ROOT"]
    fn real_combat_cover_windows() {
        let root = std::env::var("GWE_ROOT").expect("GWE_ROOT is required");
        let level_override = std::env::var("GWE_COVER_LEVELS").ok();
        let levels = level_override.as_deref().unwrap_or("factory,labx8");
        let expected = std::env::var("GWE_COVER_EXPECT").ok()
            .or_else(|| level_override.is_none().then(|| "CornerLeft".into()));
        let ticks = std::env::var("GWE_COVER_TICKS")
            .map_or(1200, |value| value.parse::<u64>().expect("invalid GWE_COVER_TICKS"));
        let agents = std::env::var("GWE_COVER_AGENTS")
            .map_or(1000, |value| value.parse::<usize>().expect("invalid GWE_COVER_AGENTS"));
        assert!(ticks > 0 && agents > 0, "the scan needs agents and simulation ticks");
        let mut completed = std::collections::BTreeSet::new();
        for level in levels.split(',') {
            let level = level.trim();
            // Match the fixed-count plan and navigation budgets of the host.
            let mut sim = WorldSim::new(&SimConfig {
                root: root.clone(),
                level: level.into(),
                agents,
                combat: true,
                plan_budget_us: 0,
                nav_budget_us: 0,
                ..Default::default()
            })
            .unwrap_or_else(|err| panic!("level={level}: {err}"));
            assert!(
                sim.cover_profiles_enabled(),
                "enable Zone Tactics combat covers in {root}"
            );
            assert!(sim.nav.as_ref().is_some(), "level={level} has no navigation");
            let mut active = vec![None; sim.agents.len()];
            println!(
                "cover scan level={level} spawned={} requested={agents} ticks={ticks}",
                active.len(),
            );
            for _ in 0..ticks {
                sim.tick();
                for (slot, previous) in active.iter_mut().enumerate() {
                    let pose = sim.agent_cover_pose(slot);
                    let key = pose.map(|pose| {
                        (pose.profile, pose.since_tick, sim.agents[slot].generation)
                    });
                    if *previous == key {
                        continue;
                    }
                    if let Some((profile, since, generation)) = *previous {
                        completed.insert(profile);
                        println!(
                            "cover end level={level} slot={slot} generation={generation} \
                             {profile:?} since={since} tick={} next={:?}",
                            sim.tick, pose.map(|pose| pose.profile),
                        );
                    }
                    if let Some(pose) = pose {
                        assert!(pose.yaw.is_finite() && pose.since_tick < sim.tick);
                        let maneuver = sim.agents[slot].combat.maneuver.unwrap();
                        println!(
                            "cover start level={level} slot={slot} actor={:?} {:?} since={} \
                             tick={} threat={} position={:?} yaw={}",
                            sim.agent_identity(slot).unwrap(), pose.profile, pose.since_tick,
                            sim.tick, maneuver.threat,
                            sim.combat_ecs_pos(slot), pose.yaw,
                        );
                    }
                    *previous = key;
                }
            }
        }
        println!("completed natural cover windows: {completed:?}");
        if let Some(expected) = expected {
            for name in expected.split(',').map(str::trim) {
                let profile = CoverProfile::ALL.into_iter()
                    .find(|profile| format!("{profile:?}") == name)
                    .unwrap_or_else(|| panic!("unknown GWE_COVER_EXPECT profile: {name}"));
                assert!(completed.contains(&profile), "no completed {profile:?} window");
            }
        }
    }


    #[test]
    #[ignore = "requires installed l01_escape and an enabled Zone Tactics profile in GWE_ROOT"]
    fn real_escape_low_wall_duel() {
        let mut sim = WorldSim::new(&SimConfig {
            root: std::env::var("GWE_ROOT").expect("GWE_ROOT is required"),
            level: "l01_escape".into(),
            agents: 2,
            combat: true,
            plan_budget_us: 0,
            nav_budget_us: 0,
            ..Default::default()
        })
        .unwrap();
        sim.setup_escape_duel().unwrap();
        let mut start = None;
        let mut held_ticks = 0;
        let mut shots = 0;
        for _ in 0..400 {
            shots += sim.tick().shots;
            match sim.agent_cover_pose(0) {
                Some(pose) if pose.profile == CoverProfile::LowWall => {
                    if start.is_none() {
                        assert!(shots > 0, "LowWall appeared before the first shot");
                        assert!(pose.yaw.is_finite() && pose.since_tick < sim.tick);
                        start = Some(pose.since_tick);
                    }
                    held_ticks += 1;
                }
                None if start.is_some() => {
                    assert!(held_ticks > 1, "LowWall never held across ticks");
                    assert!(sim.agents[0].combat.alive, "duel ended the pose by killing the NPC");
                    println!(
                        "cover duel level=l01_escape slot=0 LowWall since={} exit={} shots={shots}",
                        start.unwrap(), sim.tick,
                    );
                    return;
                }
                _ => {}
            }
        }
        panic!("duel did not complete a LowWall window, shots={shots}, held={held_ticks}");
    }

    fn scene(shape: ColliderShape, at: Vec3) -> RapierPhysicsWorld {
        let mut world = RapierPhysicsWorld::new();
        world
            .add_body(&BodyDesc::static_body(shape).at(at))
            .unwrap();
        world.step(1.0 / 60.0);
        world
    }

    fn sample(
        world: &RapierPhysicsWorld,
        available: impl Fn(Vec3) -> bool,
    ) -> Option<(CoverProfile, f32)> {
        let mut counts = TickCounters::default();
        let mut geometry = Geometry {
            physics: world,
            counters: &mut counts,
            left: RAYS_PER_PROBE,
        };
        let pose = classify(&mut geometry, Vec3::Y, Vec3::Y + Vec3::Z * 8., available);
        assert!(counts.raycasts <= RAYS_PER_PROBE as u64);
        pose.map(|(profile, yaw, _)| (profile, yaw))
    }

    #[test]
    fn temporary_cover_profiles_distinguish_low_surfaces_and_clearance() {
        for (height, expected) in [(0.88, CoverProfile::LowWall), (0.83, CoverProfile::LowBlock)] {
            let world = scene(
                ColliderShape::cuboid(2., height, 0.1),
                Vec3::new(0., height, 1.),
            );
            assert_eq!(sample(&world, |_| true), Some((expected, 0.)));
            assert_eq!(sample(&world, |_| false), None);
        }
        let wall = scene(ColliderShape::cuboid(2., 1.5, 0.1), Vec3::new(0., 1.5, 1.));
        let distant = scene(
            ColliderShape::cuboid(2., 0.75, 0.1),
            Vec3::new(0., 0.75, 3.),
        );
        let close = scene(
            ColliderShape::cuboid(2., 0.75, 0.1),
            Vec3::new(0., 0.75, 0.2),
        );
        for world in [&wall, &distant, &close] {
            assert_eq!(sample(world, |_| true), None);
        }
    }

    #[test]
    fn temporary_cover_profiles_resolve_mirrored_exposure() {
        for (x, profile) in [
            (0.5, CoverProfile::CornerLeft),
            (-0.5, CoverProfile::CornerRight),
        ] {
            let corner = scene(ColliderShape::cuboid(0.65, 1.5, 0.1), Vec3::new(x, 1.5, 1.));
            assert_eq!(sample(&corner, |_| true), Some((profile, 0.)));
            assert_eq!(sample(&corner, |_| false), None);
        }
        let trunk = scene(ColliderShape::capsule(1.2, 0.35), Vec3::new(0., 1.45, 1.));
        for (side, profile) in [(1., CoverProfile::TreeLeft), (-1., CoverProfile::TreeRight)] {
            let result = sample(&trunk, |step| step.x * side > 0.).unwrap();
            assert_eq!(result, (profile, profile.entry_yaw(0.)));
        }
        assert_eq!(sample(&trunk, |_| false), None);
    }

    #[test]
    fn temporary_cover_probe_stops_when_ray_budget_is_exhausted() {
        let world = scene(
            ColliderShape::cuboid(2., 0.75, 0.1),
            Vec3::new(0., 0.75, 1.),
        );
        let mut counts = TickCounters::default();
        let mut geometry = Geometry {
            physics: &world,
            counters: &mut counts,
            left: 3,
        };
        assert_eq!(
            classify(&mut geometry, Vec3::Y, Vec3::Y + Vec3::Z * 8., |_| true),
            None
        );
        assert_eq!(counts.raycasts, 3);
    }
}
