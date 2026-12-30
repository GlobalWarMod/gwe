//! MT5.3 / 73 E0. One delivery per window update, independent of how often
//! the renderer reuses a WorldView. Only the simulation owner clears events.
use glam::Vec3;
use gwe_headless::sim::{FlightSegment, ShotEvent, SHOT_EVENT_CAP};
use gwe_physics::{CharacterId, PhysicsWorld, Vec3 as PhysicsVec};

pub(crate) const FLYBY_RAYS: usize = 4;
const FLYBY_RADIUS: f32 = 2.5;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Flyby {
    pub bullet: u64,
    pub position: [f32; 3],
    pub tick: u64,
    pub distance_sq: f32,
}

impl Flyby {
    pub fn compare(&self, other: &Self) -> std::cmp::Ordering {
        self.distance_sq.total_cmp(&other.distance_sq)
            .then_with(|| other.tick.cmp(&self.tick))
            .then_with(|| self.bullet.cmp(&other.bullet))
    }
}

fn closest_pass(segment: &FlightSegment, eye: Vec3, listener: CharacterId) -> Option<Flyby> {
    if segment.source == Some(listener) || segment.contact == Some(listener) {
        return None;
    }
    let from = Vec3::from_array(segment.from);
    let delta = Vec3::from_array(segment.to) - from;
    let length_sq = delta.length_squared();
    if !length_sq.is_finite() || length_sq < 1e-8 {
        return None;
    }
    let fraction = (eye - from).dot(delta) / length_sq;
    // The following step owns a shared boundary. A clipped path whose
    // closest point would lie beyond the obstruction is still approaching.
    if !(0. ..=1.).contains(&fraction) || (segment.continues && fraction >= 1.) {
        return None;
    }
    let point = from + fraction * delta;
    let distance_sq = point.distance_squared(eye);
    (distance_sq < FLYBY_RADIUS * FLYBY_RADIUS).then_some(Flyby {
        bullet: segment.bullet,
        position: point.to_array(),
        tick: segment.tick,
        distance_sq,
    })
}

pub(crate) fn acoustic_blocked(world: &dyn PhysicsWorld, source: Vec3, eye: Vec3) -> bool {
    let displacement = eye - source;
    let distance = displacement.length();
    const ENDPOINT_GAP: f32 = 0.045;
    if distance <= 2. * ENDPOINT_GAP || !distance.is_finite() {
        return false;
    }
    let direction = displacement / distance;
    let origin = source + ENDPOINT_GAP * direction;
    world.cast_ray_world(
        PhysicsVec::new(origin.x, origin.y, origin.z),
        PhysicsVec::new(direction.x, direction.y, direction.z),
        distance - 2. * ENDPOINT_GAP,
    ).hit
}
use gwe_sound::{PositionalShot, SimSnapshot};

/// Reuse storage between updates. Each tick contributes at most SHOT_EVENT_CAP
/// events, and the world clock limits the number of ticks per update.
#[derive(Default)]
pub(crate) struct ShotFrame {
    shots: Vec<PositionalShot>,
    flybys: Vec<Flyby>,
    sounded: std::collections::VecDeque<(u64, u64)>,
    ray_budget: usize,
    pub(crate) owner_listener: Option<(Vec3, CharacterId)>,
    ready: Option<(u64, SimSnapshot)>,
}

impl ShotFrame {
    pub(super) fn begin(&mut self) {
        self.shots.clear();
        self.flybys.clear();
        self.ray_budget = FLYBY_RAYS;
        self.ready = None;
    }

    pub(super) fn collect(&mut self, events: &[ShotEvent]) {
        debug_assert!(events.len() <= SHOT_EVENT_CAP);
        for event in events {
            if let ShotEvent::ShotFired { origin, .. } = event {
                if origin.iter().all(|v| v.is_finite()) {
                    self.shots.push(PositionalShot {
                        position: *origin,
                        volume: 1.0,
                    });
                }
            }
        }
        debug_assert!(self.shots.len() <= super::MAX_STEPS_PER_FRAME * SHOT_EVENT_CAP);
    }

    pub(super) fn collect_flybys(
        &mut self,
        segments: &[FlightSegment],
        world: &dyn PhysicsWorld,
        eye: Vec3,
        listener: CharacterId,
    ) {
        let Some(last) = segments.last() else { return };
        self.sounded.retain(|(tick, _)| last.tick.saturating_sub(*tick) <= 120);
        let mut nearest = [None; FLYBY_RAYS];
        let mut rejected = 0;
        let mut duplicates = 0;
        let mut candidates = 0;
        for segment in segments {
            let Some(pass) = closest_pass(segment, eye, listener) else {
                rejected += 1;
                continue;
            };
            if self.sounded.iter().any(|&(_, bullet)| bullet == pass.bullet)
                || nearest.iter().flatten().any(|previous: &Flyby| previous.bullet == pass.bullet)
            {
                duplicates += 1;
                continue;
            }
            candidates += 1;
            let rank = nearest.partition_point(|item: &Option<Flyby>| {
                item.is_some_and(|item| item.compare(&pass).is_le())
            });
            if rank < nearest.len() {
                nearest.copy_within(rank..FLYBY_RAYS - 1, rank + 1);
                nearest[rank] = Some(pass);
            }
        }
        let mut blocked = 0;
        let mut rays = 0;
        for pass in nearest.into_iter().flatten() {
            if self.ray_budget == 0 {
                break;
            }
            self.ray_budget -= 1;
            rays += 1;
            if acoustic_blocked(world, Vec3::from_array(pass.position), eye) {
                blocked += 1;
                continue;
            }
            self.sounded.push_back((pass.tick, pass.bullet));
            self.flybys.push(pass);
        }
        gwe_profiler::plot("audio/flyby_segments", segments.len() as f64);
        gwe_profiler::plot("audio/flyby_blocked", blocked as f64);
        gwe_profiler::plot("audio/flyby_rejected", rejected as f64);
        gwe_profiler::plot("audio/flyby_duplicates", duplicates as f64);
        gwe_profiler::plot("audio/flyby_budget_dropped", (candidates - rays) as f64);
    }

    pub(crate) fn take_flybys(&mut self, epoch: u64) -> Vec<Flyby> {
        if self.ready.is_none_or(|(source, _)| source != epoch) {
            return Vec::new();
        }
        self.flybys.sort_by(Flyby::compare);
        std::mem::take(&mut self.flybys)
    }

    pub(super) fn publish(&mut self, epoch: u64, shots: u64) {
        self.ready = Some((epoch, SimSnapshot { shots }));
        gwe_profiler::plot("sim/positional_shots", self.shots.len() as f64);
    }

    /// The listener can consume a publication once, including a zero-step
    /// update. A previous world's pending sounds cannot be played after load.
    pub(crate) fn take(&mut self, epoch: u64) -> Option<(SimSnapshot, &[PositionalShot])> {
        let (source, snapshot) = self.ready.take()?;
        (source == epoch).then_some((snapshot, self.shots.as_slice()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim_app::SimRuntime;
    use std::path::Path;

    #[test]
    fn approach_waits_until_the_boundary_is_confirmed_and_rejects_contacts() {
        let listener = CharacterId(3);
        let mut segment = FlightSegment {
            bullet: 1, tick: 2, from: [-1., 0., -4.], to: [-1., 0., 0.],
            source: None, contact: None, continues: true,
        };
        assert!(closest_pass(&segment, Vec3::ZERO, listener).is_none());
        segment.from = segment.to;
        segment.to[2] = 4.;
        assert_eq!(closest_pass(&segment, Vec3::ZERO, listener).unwrap().position, [-1., 0., 0.]);
        segment.contact = Some(listener);
        assert!(closest_pass(&segment, Vec3::ZERO, listener).is_none());
        segment.contact = None;
        segment.source = Some(listener);
        assert!(closest_pass(&segment, Vec3::ZERO, listener).is_none());
        segment.source = None;
        segment.to = segment.from;
        assert!(closest_pass(&segment, Vec3::ZERO, listener).is_none());
    }

    #[test]
    fn clipped_and_out_of_range_paths_do_not_pass() {
        let mut segment = FlightSegment {
            bullet: 1, tick: 2, from: [1., 0., -4.], to: [1., 0., -1.],
            source: None, contact: None, continues: false,
        };
        assert!(closest_pass(&segment, Vec3::ZERO, CharacterId(3)).is_none());
        segment.to = [1., 0., 4.];
        assert!(closest_pass(&segment, Vec3::new(4., 0., 0.), CharacterId(3)).is_none());
        assert_eq!(closest_pass(&segment, Vec3::ZERO, CharacterId(3)).unwrap().position, [1., 0., 0.]);
    }

    #[test]
    fn occlusion_and_duplicate_candidates_respect_the_ray_budget() {
        use gwe_physics::{BodyDesc, ColliderShape};
        let mut world = gwe_physics_rapier::RapierPhysicsWorld::new();
        world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(0.1, 0.5, 0.5))
            .at(PhysicsVec::new(0.5, 0., 0.))).unwrap();
        world.step(1. / 60.);
        let segment = |bullet, x| FlightSegment {
            bullet, tick: 2, from: [x, 0., -4.], to: [x, 0., 4.],
            source: None, contact: None, continues: false,
        };
        let mut frame = ShotFrame::default();
        frame.begin();
        frame.collect_flybys(
            &[segment(1, 1.), segment(1, 1.), segment(2, -1.),
              segment(3, -1.1), segment(4, -1.2), segment(5, -1.3)],
            &world, Vec3::ZERO, CharacterId(3),
        );
        assert_eq!(frame.ray_budget, 0);
        frame.publish(1, 0);
        let passes = frame.take_flybys(1);
        assert_eq!(passes.iter().map(|pass| pass.bullet).collect::<Vec<_>>(), [2, 3, 4]);
        frame.begin();
        frame.collect_flybys(&[segment(2, -1.)], &world, Vec3::ZERO, CharacterId(3));
        assert_eq!(frame.ray_budget, FLYBY_RAYS);
    }

    fn fired(tick: u64, x: f32) -> ShotEvent {
        ShotEvent::ShotFired {
            bullet: 1,
            tick,
            shooter: 7,
            actor: Some(7),
            origin: [x, 1., 2.],
            direction: [1., 0., 0.],
            seed: 1,
            ammo: 0,
        }
    }

    #[test]
    fn commits_keep_order_and_are_consumed_once_in_the_same_epoch() {
        let mut frame = ShotFrame::default();
        frame.begin();
        frame.collect(&[fired(42, 3.), fired(42, f32::NAN), fired(42, 4.)]);
        frame.collect(&[fired(43, 5.)]);
        frame.publish(1, 200);
        let (sim, shots) = frame.take(1).unwrap();
        assert_eq!(sim.shots, 200);
        assert_eq!(
            shots.iter().map(|s| s.position[0]).collect::<Vec<_>>(),
            [3., 4., 5.]
        );
        assert!(frame.take(1).is_none());
        frame.begin();
        frame.collect(&[fired(44, 7.)]);
        frame.publish(1, 201);
        assert!(frame.take(2).is_none());
        assert!(frame.take(1).is_none());
        frame.begin();
        frame.publish(2, 4);
        assert_eq!(frame.take(2).unwrap().1.len(), 0);
    }

    fn game_root(level: &str) -> Option<String> {
        let root = std::env::var("GWE_ROOT").unwrap_or_else(|_| r"D:\Games\GlobalWarRust".into());
        if Path::new(&root)
            .join("gamedata/levels")
            .join(level)
            .join("level.cform")
            .is_file()
        {
            Some(root)
        } else {
            eprintln!("skip: no {level} under {root}");
            None
        }
    }

    #[test]
    fn a_silent_run_also_retires_events_and_keeps_gameplay_identical() {
        let Some(root) = game_root("labx8") else {
            return;
        };
        let run = |enabled: bool| {
            let mut rt = SimRuntime::new(&root, "labx8", 4).unwrap();
            let shooter = rt.sim.try_add_shooter(7, 0, None, 123).unwrap();
            let mut sink = enabled.then(ShotFrame::default);
            let mut delivered = 0;
            for _ in 0..24 {
                // A mix of fire, impact and rejected commands. More than a
                // queue's worth of events over the run, well under it per tick.
                for _ in 0..200 {
                    assert!(rt.sim.queue_fire(shooter, [1., 2., 3.], [1., 0., 0.]));
                }
                let plan = rt.schedule_frame(1. / 60., false);
                assert_eq!(rt.run_schedule_with_shots(&plan, sink.as_mut(), None), 1);
                assert!(rt.sim.shot_events().is_empty());
                if let Some(frame) = &mut sink {
                    let (_, shots) = frame.take(rt.world_epoch()).unwrap();
                    delivered += shots.len() as u64;
                }
            }
            let mut stats = rt.sim.shot_summary().stats;
            assert!(stats.processed > SHOT_EVENT_CAP as u64);
            assert!(stats.shots > 0);
            assert_eq!(stats.events_dropped, 0);
            assert_eq!(delivered, if enabled { stats.shots } else { 0 });
            // Plan 98 E1: the drain accounting is identical with and without a
            // sound consumer — every ShotFired and BulletImpact fact is drained
            // exactly once, none lost or duplicated.
            let drained = rt.shot_drain_counts();
            assert_eq!(drained.1, stats.shots, "one ShotFired per shot");
            assert_eq!(drained.2, stats.shots, "one BulletImpact per shot");
            assert!(drained.0 >= drained.1 + drained.2);
            stats.phase_ns_sum = 0;
            (stats, drained)
        };
        let (sound, sound_drained) = run(true);
        let (silent, silent_drained) = run(false);
        assert_eq!(silent, sound);
        assert_eq!(silent_drained, sound_drained);
        assert_eq!(sound_drained.1, sound.shots);
    }

    #[test]
    #[ignore = "real factory with combat, 10000 NPC"]
    fn factory_delivers_each_npc_shot_across_zero_and_four_step_frames() {
        let Some(root) = game_root("factory") else {
            return;
        };
        let mut rt = SimRuntime::new_with_combat(&root, "factory", 10_000, true).unwrap();
        let mut frame = ShotFrame::default();
        let mut delivered = 0;
        for _ in 0..90 {
            for steps in [0, 4] {
                let plan = rt.schedule_frame(steps as f32 / 60., false);
                let before = rt.sim.counters.shots;
                assert_eq!(rt.run_schedule_with_shots(&plan, Some(&mut frame), None), steps);
                let (sim, shots) = frame.take(rt.world_epoch()).unwrap();
                assert_eq!(sim.shots, rt.sim.counters.shots);
                assert_eq!(
                    shots.len() as u64,
                    sim.shots - before,
                    "tick {}",
                    rt.ticks()
                );
                delivered += shots.len();
            }
        }
        assert!(delivered > SHOT_EVENT_CAP, "delivered={delivered}");
        assert_eq!(rt.sim.shot_summary().stats.events_dropped, 0);
        eprintln!(
            "factory delivered {delivered} NPC shots on {} ticks",
            rt.ticks()
        );
    }
}
