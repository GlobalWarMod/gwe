//! Ordered input commands of the local world owner boundary (plan 96b §3,
//! wave 96bM1).
//!
//! The window thread offers one input snapshot per render frame; the owner
//! (world thread) and the local movement thread take one input per fixed tick.
//! A tick can be shorter than a frame and a frame can contain more than one
//! transition, so the boundary no longer keeps a single "edge" flag:
//!
//! * every transition (jump press, jump release, fire, reload) is queued as an
//!   ordered command with its own action number and arrival time;
//! * `take` combines compatible edges into one tick. Further weapon commands
//!   and repeated jump fronts wait in FIFO order. For the selected
//!   ordered input: the latest presentation state wins, the one-shot fronts
//!   are OR-ed, so a press and its release inside one tick are both delivered
//!   in physical order and resolve into at most one take-off;
//! * the held baseline carried between edges clears the one-shot fronts
//!   (`jump`, `jump_release`, `weapon`) but keeps `jump_held`, so holding Jump
//!   never refills the queue and a held key never re-triggers a jump;
//! * a full queue refuses new commands explicitly (never silently drops a
//!   release or a press).

use std::collections::VecDeque;
use std::time::Instant;

use glam::Vec3;

use crate::cutaway_app;
use crate::player;
use crate::weapon_app::WeaponInput;

/// Capacity of the pending ordered command queue.
pub(crate) const MAX_EDGES: usize = 64;

/// One input snapshot crossing the window / owner boundary.
#[derive(Clone, Copy, Default)]
pub(crate) struct Input {
    pub jump_mark: Option<(u64, f64)>,
    pub movement: player::PlayerInput,
    pub step_length: f32,
    /// Deterministic tape is sampled at the world boundary, even during catch-up.
    pub tape: bool,
    pub camera_motion: bool,
    pub auto: Option<bool>,
    pub weapon: WeaponInput,
    pub camera: Vec3,
    pub muzzle: Option<[f32; 3]>,
    pub ray: Option<crate::viewmodel_app::laser::Request>,
    /// Model-specific boot offsets, absent when the body rig is disabled.
    pub npc_ground: crate::sim_view::stance::Requests,
    pub foot_probes: Option<crate::body_app::FootProbes>,
    /// Near-wall ray of the camera for the cutaway path (added on master).
    pub wall_ray: Option<crate::viewmodel_app::near_wall::Ray>,
    pub cuts: cutaway_app::CutawayOptions,
    /// Agents the window renders as models this frame (plan 97 T2).
    pub rendered: cutaway_app::RenderedAgents,
    pub cut_revision: u64,
    pub time_ms: f32,
    /// Action number of the latest transition merged into this input (`0` when
    /// the input carries no transition).
    pub action_seq: u64,
    pub(super) yaw_pitch: Option<(f32, f32)>,
}

impl Input {
    /// Whether the snapshot carries a one-shot transition that must be queued:
    /// jump press, jump release, fire or reload. Held state (`jump_held`,
    /// axes, modifiers) is not an edge and never fills the queue.
    pub(crate) fn has_edge(&self) -> bool {
        self.movement.jump
            || self.movement.jump_release
            || self.weapon.fire
            || self.weapon.reload
    }

    /// Baseline carried between ticks: the one-shot fronts are cleared, the
    /// held state (including `jump_held` for the hold duration) is kept.
    pub(crate) fn held(mut self) -> Self {
        self.jump_mark = None;
        self.movement.jump = false;
        self.movement.jump_release = false;
        self.weapon.fire = false;
        self.weapon.reload = false;
        self.action_seq = 0;
        self
    }

    /// Merges a later command of the same tick into this input.
    ///
    /// Presentation state and held flags follow the later snapshot; the
    /// one-shot fronts keep any edge of the tick (OR) so a press and a release
    /// inside the same tick stay both visible in order. `jump_held` is the
    /// final held state, which is what orders the two jump edges.
    pub(crate) fn merge(&mut self, later: Input) {
        let jump_mark = self.jump_mark.or(later.jump_mark);
        let movement = player::PlayerInput {
            forward: later.movement.forward,
            strafe: later.movement.strafe,
            run: later.movement.run,
            sprint: later.movement.sprint,
            jump: self.movement.jump || later.movement.jump,
            jump_held: later.movement.jump_held,
            jump_release: self.movement.jump_release || later.movement.jump_release,
        };
        let weapon = WeaponInput {
            fire: self.weapon.fire || later.weapon.fire,
            reload: self.weapon.reload || later.weapon.reload,
            aiming: later.weapon.aiming,
        };
        *self = Input {
            step_length: later.step_length,
            tape: later.tape,
            auto: later.auto,
            jump_mark,
            movement,
            weapon,
            camera: later.camera,
            muzzle: later.muzzle,
            ray: later.ray,
            wall_ray: later.wall_ray,
            camera_motion: later.camera_motion,
            npc_ground: later.npc_ground,
            foot_probes: later.foot_probes,
            cuts: later.cuts,
            rendered: later.rendered,
            cut_revision: later.cut_revision,
            time_ms: later.time_ms,
            action_seq: later.action_seq.max(self.action_seq),
            yaw_pitch: later.yaw_pitch,
        };
    }
}

/// One queued transition: the full snapshot, its monotonic action number and
/// the moment it arrived.
#[derive(Clone, Copy)]
pub(crate) struct Command {
    pub seq: u64,
    pub at: Instant,
    pub input: Input,
}

/// Ordered transition queue shared by the window and the owner thread.
#[derive(Default)]
pub(crate) struct Commands {
    pub stop: bool,
    pub(super) companion: Option<crate::live_dialog::CompanionRequest>,
    /// Latest held baseline: returned on ticks with no queued transition.
    pub held: Input,
    pub edges: VecDeque<Command>,
    /// Next action number (monotonic for the lifetime of the queue; exposed
    /// to the owner subtree so `Commands { held, ..Default::default() }` stays
    /// constructible from the sibling movement module).
    pub(super) next_seq: u64,
}

impl Commands {
    /// Offers a window snapshot: queue it when it carries a transition, then
    /// replace the held baseline. A stopped queue or a full queue refuses with
    /// an error and changes nothing. Only queued transitions consume an action
    /// number; held frames do not.
    pub(crate) fn offer(&mut self, input: Input) -> Result<(), String> {
        if self.stop {
            return Err("MT6 owner closed".into());
        }
        let mut input = input;
        if input.has_edge() {
            if self.edges.len() >= MAX_EDGES {
                return Err("MT6 input queue full".into());
            }
            let seq = self.next_seq;
            self.next_seq += 1;
            input.action_seq = seq;
            self.edges.push_back(Command {
                seq,
                at: Instant::now(),
                input,
            });
        } else {
            input.action_seq = 0;
        }
        self.held = input.held();
        Ok(())
    }

    /// Called only on input ownership loss. Ordinary autosaves and window
    /// close drain their accepted commands instead.
    pub(super) fn revoke(&mut self) -> usize {
        let cancelled = self.edges.len();
        self.edges.clear();
        self.held = Input::default();
        self.stop = true;
        cancelled
    }

    /// Never collapse two shots, or reorder a reload and a fire. The two
    /// opposite jump fronts of a tap may still share one step.
    pub(crate) fn take(&mut self) -> Input {
        let Some(first) = self.edges.pop_front() else {
            return self.held;
        };
        gwe_profiler::plot("mt6/input_age_ms", first.at.elapsed().as_secs_f64() * 1000.);
        let mut merged = first.input;
        while let Some(next) = self.edges.front() {
            let input = &next.input;
            if ((merged.weapon.fire || merged.weapon.reload)
                && (input.weapon.fire || input.weapon.reload))
                || (merged.movement.jump && input.movement.jump)
                || (merged.movement.jump_release && input.movement.jump_release)
                || (merged.movement.jump_release && input.movement.jump)
            {
                break;
            }
            merged.merge(self.edges.pop_front().unwrap().input);
        }
        merged
    }

    /// Number of transitions waiting for a tick.
    pub(crate) fn pending(&self) -> usize {
        self.edges.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jump_press(forward: f32, time_ms: f32) -> Input {
        Input {
            movement: player::PlayerInput {
                forward,
                jump: true,
                jump_held: true,
                ..Default::default()
            },
            time_ms,
            ..Default::default()
        }
    }

    fn jump_release(forward: f32, time_ms: f32) -> Input {
        Input {
            movement: player::PlayerInput {
                forward,
                jump_release: true,
                ..Default::default()
            },
            time_ms,
            ..Default::default()
        }
    }

    fn jump_hold(forward: f32, time_ms: f32) -> Input {
        Input {
            movement: player::PlayerInput {
                forward,
                jump_held: true,
                ..Default::default()
            },
            time_ms,
            ..Default::default()
        }
    }

    #[test]
    fn transitions_survive_overwrite_in_order_with_sequence_numbers() {
        let mut q = Commands::default();
        let mut last = Input::default();
        last.movement.strafe = -1.;
        for i in 0..MAX_EDGES {
            let mut input = jump_press(0.0, i as f32);
            input.weapon.fire = i % 2 == 0;
            q.offer(input).unwrap();
            assert_eq!(q.pending() as usize, i as usize + 1);
        }
        // A full queue refuses explicitly and leaves the baseline untouched.
        let before = q.held.time_ms;
        let refused = jump_press(1.0, 999.);
        assert!(q.offer(refused).is_err());
        assert_eq!(q.held.time_ms, before);
        // A held-only update is not queued and replaces the baseline.
        q.offer(jump_hold(0.25, 1000.)).unwrap();
        assert_eq!(q.pending(), MAX_EDGES);
        assert_eq!(q.held.time_ms, 1000.);
        assert!(q.held.movement.jump_held);
        // Commands carry their own number and arrival time.
        {
            let front = q.edges.front().unwrap();
            let back = q.edges.back().unwrap();
            assert_eq!(front.seq, 0);
            assert_eq!(back.seq, MAX_EDGES as u64 - 1);
            assert!(front.at <= back.at);
            assert_eq!(q.held.action_seq, 0, "held baseline carries no transition");
        }
        q.stop = true;
        assert!(q.offer(jump_release(0.0, 1001.)).is_err());
        assert_eq!(q.pending(), MAX_EDGES, "stop never drops queued transitions");
        // The owner can still drain what was already accepted.
        let _ = q.take();
    }

    #[test]
    fn press_and_release_inside_one_tick_merge_in_physical_order() {
        let mut q = Commands::default();
        q.offer(jump_press(1.0, 1.)).unwrap();
        q.offer(jump_release(1.0, 2.)).unwrap();
        assert_eq!(q.pending(), 2);
        let merged = q.take();
        assert!(merged.movement.jump, "press edge kept");
        assert!(merged.movement.jump_release, "release edge kept");
        assert!(
            !merged.movement.jump_held,
            "the final held state orders press then release"
        );
        assert_eq!(merged.movement.forward, 1.0);
        assert_eq!(merged.time_ms, 2.0, "latest snapshot wins for state");
        assert_eq!(merged.action_seq, 1, "latest action number of the tick");
        assert_eq!(q.pending(), 0);
        // Next tick: only the held baseline, no repeated edge or release.
        let idle = q.take();
        assert!(!idle.movement.jump && !idle.movement.jump_release);
        assert!(!idle.movement.jump_held);
        assert_eq!(idle.action_seq, 0);
        assert_eq!(idle.time_ms, 2.0);
    }

    #[test]
    fn fire_and_jump_in_one_tick_deliver_together_with_one_takeoff() {
        let mut q = Commands::default();
        let mut fire = Input::default();
        fire.weapon.fire = true;
        fire.time_ms = 1.;
        q.offer(fire).unwrap();
        q.offer(jump_press(0.0, 2.)).unwrap();
        let merged = q.take();
        assert!(merged.weapon.fire, "fire is not delayed to the next tick");
        assert!(merged.movement.jump, "jump press is on the same tick");
        assert_eq!(merged.action_seq, 1);
        // The front is consumed: a second press queued for the next tick is
        // the only way to another command, so one tick yields one take-off.
        let next = q.take();
        assert!(!next.weapon.fire && !next.movement.jump);
    }

    #[test]
    fn holding_jump_never_fills_the_queue_and_release_is_kept() {
        let mut q = Commands::default();
        q.offer(jump_press(0.0, 0.)).unwrap();
        for t in 1..=200 {
            q.offer(jump_hold(0.5, t as f32)).unwrap();
        }
        assert_eq!(q.pending(), 1, "held ticks are baseline, not commands");
        assert_eq!(q.held.time_ms, 200.);
        q.offer(jump_release(0.5, 201.)).unwrap();
        assert_eq!(q.pending(), 2, "the release is queued, not lost");
        let merged = q.take();
        assert!(merged.movement.jump && merged.movement.jump_release);
        assert!(!merged.movement.jump_held);
        assert_eq!(merged.action_seq, 1);
        // Idle tick after the release carries neither front nor held flag.
        let idle = q.take();
        assert!(!idle.movement.jump && !idle.movement.jump_release);
        assert!(!idle.movement.jump_held);
        assert_eq!(idle.movement.forward, 0.5);
    }

    #[test]
    fn held_baseline_keeps_hold_state_for_the_duration_and_clears_fronts() {
        let mut q = Commands::default();
        q.offer(jump_press(0.0, 0.)).unwrap();
        let press = q.take();
        assert!(press.movement.jump && press.movement.jump_held);
        // Ticks with no new window frame return the held baseline: the jump
        // press is cleared (no repeat), `jump_held` stays (duration ticks).
        let hold = q.take();
        assert!(!hold.movement.jump && !hold.movement.jump_release);
        assert!(hold.movement.jump_held);
        q.offer(jump_release(0.0, 1.)).unwrap();
        let release = q.take();
        assert!(release.movement.jump_release && !release.movement.jump_held);
        let idle = q.take();
        assert!(!idle.movement.jump_release && !idle.movement.jump_held);
    }

    #[test]
    fn weapon_commands_remain_ordered_and_can_be_revoked_on_focus_loss() {
        let mut q = Commands::default();
        for fire in [true, true, false, true] {
            let mut input = Input::default();
            input.weapon.fire = fire;
            input.weapon.reload = !fire;
            q.offer(input).unwrap();
        }
        assert!(q.take().weapon.fire);
        assert!(q.take().weapon.fire);
        assert!(q.take().weapon.reload);
        assert_eq!(q.revoke(), 1);
        assert!(!q.take().has_edge());
        assert!(q.offer(Input::default()).is_err());
    }

    #[test]
    fn merge_keeps_first_jump_mark_and_latest_presentation_state() {
        let mut q = Commands::default();
        let mut first = jump_press(0.0, 1.);
        first.jump_mark = Some((7, 0.5));
        first.camera = Vec3::new(1.0, 2.0, 3.0);
        let mut second = jump_release(1.0, 2.);
        second.jump_mark = None;
        second.camera = Vec3::new(4.0, 5.0, 6.0);
        q.offer(first).unwrap();
        q.offer(second).unwrap();
        let merged = q.take();
        assert_eq!(merged.jump_mark, Some((7, 0.5)));
        assert_eq!(merged.camera, Vec3::new(4.0, 5.0, 6.0));
    }
}
