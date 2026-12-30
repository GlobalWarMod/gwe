//! Snow contacts from completed local NPC motion, before visibility culling.

use crate::world_view::{NpcContact, WorldHeader, WorldView};
use glam::Vec3;
use gwe_render::snow_tracks::SnowTracks;

const MAX_STEPS_PER_FRAME: usize = 32;

#[derive(Clone, Copy)]
struct Step {
    distance_sq: f32,
    feet: [f32; 3],
    yaw: f32,
    right: bool,
    tick: u64,
}

impl Step {
    const EMPTY: Self = Self {
        distance_sq: f32::INFINITY,
        feet: [0.; 3],
        yaw: 0.,
        right: false,
        tick: 0,
    };
}

fn nearest_steps(
    contacts: &[NpcContact],
    after_tick: u64,
    origin: Vec3,
    radius: f32,
    steps: &mut [Step],
) -> usize {
    let radius_sq = radius * radius;
    for contact in contacts {
        let Some(feet) = contact.feet else { continue };
        if contact.tick <= after_tick || !contact.yaw.is_finite() {
            continue;
        }
        let distance_sq = origin.distance_squared(Vec3::from_array(feet));
        if !distance_sq.is_finite() || distance_sq > radius_sq {
            continue;
        }
        // WorldView lists contacts in slot order. Preserve that order for ties.
        let rank = steps.partition_point(|step| step.distance_sq <= distance_sq);
        if rank < steps.len() {
            steps.copy_within(rank..steps.len() - 1, rank + 1);
            steps[rank] = Step {
                distance_sq,
                feet,
                yaw: contact.yaw,
                right: contact.right,
                tick: contact.tick,
            };
        }
    }
    steps.partition_point(|step| step.distance_sq.is_finite())
}

struct Footprint {
    frame: u64,
    epoch: u64,
    tick: u64,
    position: [f32; 3],
}

#[derive(Default)]
pub(crate) struct NpcSnow {
    seen: Option<(u64, u64)>,
    contacts: u64,
    last: Option<Footprint>,
}

impl NpcSnow {
    fn advance(&mut self, header: WorldHeader) -> Option<u64> {
        let stamp = (header.epoch, header.tick);
        if self.seen.is_some_and(|seen| stamp <= seen) {
            return None;
        }
        let previous = self.seen.replace(stamp);
        match previous {
            Some((epoch, tick)) if epoch == header.epoch => Some(tick),
            _ => {
                self.last = None;
                Some(header.tick.saturating_sub(1))
            }
        }
    }

    pub(crate) fn frame(
        &mut self,
        frame: u64,
        world: Option<&WorldView>,
        origin: Option<Vec3>,
        tracks: &SnowTracks,
    ) {
        let Some(world) = world else { return };
        let header = world.header();
        let Some(after_tick) = self.advance(header) else {
            return;
        };
        let Some(origin) = origin else { return };
        let radius = tracks.npc_radius();
        let budget = tracks.npc_budget().min(MAX_STEPS_PER_FRAME);
        if !radius.is_finite() || radius <= 0. || budget == 0 {
            return;
        }
        let mut steps = [Step::EMPTY; MAX_STEPS_PER_FRAME];
        let count = nearest_steps(
            world.npc_contacts(),
            after_tick,
            origin,
            radius,
            &mut steps[..budget],
        );
        for step in &steps[..count] {
            if let Some(position) = tracks.npc_footstep(step.feet, step.yaw, step.right) {
                self.contacts += 1;
                self.last = Some(Footprint {
                    frame,
                    epoch: header.epoch,
                    tick: step.tick,
                    position,
                });
            }
        }
    }

    pub(crate) fn summary(&self) -> String {
        let mut line = format!("snow npc: contacts {}", self.contacts);
        if let Some(last) = &self.last {
            use std::fmt::Write as _;
            let [x, y, z] = last.position;
            let _ = write!(
                line,
                " last_frame {} last_epoch {} last_tick {} last_position {x:.4} {y:.4} {z:.4}",
                last.frame, last.epoch, last.tick,
            );
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_nearest_fresh_supported_contacts_with_stable_ties() {
        let make = |tick, feet| {
            let mut contact = NpcContact::default();
            contact.tick = tick;
            contact.feet = feet;
            contact.yaw = 0.3;
            contact.right = true;
            contact
        };
        let contacts = [
            make(10, Some([1., 0., 0.])),
            make(10, Some([0., 9., 0.])),
            make(11, Some([3., 0., 0.])),
            make(11, Some([2., 0., 0.])),
            make(10, Some([-1., 0., 0.])),
            make(9, Some([0., 0., 0.])),
            make(11, None),
            make(11, Some([0.5, 0., 0.])),
        ];
        let mut steps = [Step::EMPTY; 3];
        assert_eq!(nearest_steps(&contacts, 9, Vec3::ZERO, 2., &mut steps), 3);
        assert_eq!(steps.map(|step| step.feet[0]), [0.5, 1., -1.]);
        assert!(steps.iter().all(|step| step.right && step.yaw == 0.3));
        let mut steps = [Step::EMPTY; 3];
        assert_eq!(nearest_steps(&contacts, 9, Vec3::ZERO, 0.5, &mut steps), 1);
        assert_eq!(steps[0].feet, [0.5, 0., 0.]);
    }

    #[test]
    fn repeated_frames_and_older_world_views_cannot_replay_contacts() {
        let mut snow = NpcSnow::default();
        let stamp = |epoch, tick, seq| WorldHeader {
            epoch,
            tick,
            seq,
            ..Default::default()
        };
        assert_eq!(snow.advance(stamp(1, 10, 1)), Some(9));
        assert_eq!(snow.advance(stamp(1, 10, 2)), None);
        assert_eq!(snow.advance(stamp(1, 14, 3)), Some(10));
        assert_eq!(snow.advance(stamp(1, 13, 4)), None);
        assert_eq!(snow.advance(stamp(2, 2, 5)), Some(1));
        assert_eq!(snow.advance(stamp(1, 15, 6)), None);
    }
}
