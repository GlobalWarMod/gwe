//! Fixed-tick loading of the liquid sheet by live NPC controllers.

use super::{npc_controller, CharacterMoveOutcome, PhysicsWorld, Vec3, WorldSim};
use gwe_physics::CharacterResumeState;
use std::collections::BTreeMap;

pub(super) type IceContact<'a> = dyn FnMut(Vec3, f32, f32) -> bool + Send + 'a;
pub(super) type IceTick<'a> = (usize, &'a mut IceContact<'a>);

const SUPPORT_EPS: f32 = 0.02;
const MAX_SAMPLES: usize = 512;

struct Sample {
    index: usize,
    before: CharacterResumeState,
    through: bool,
}

#[derive(Default)]
pub(super) struct NpcIce {
    cursor: usize,
    // Keep an NPC descending through a broken sheet in the sample set until
    // its next move can stand on solid ground without hitting the sheet.
    through: BTreeMap<usize, u32>,
    samples: Vec<Sample>,
}

impl NpcIce {
    pub(super) fn falling(&self, index: usize) -> bool {
        self.through.contains_key(&index)
    }
}

impl WorldSim {
    pub(super) fn prepare_npc_ice(&mut self, budget: usize) {
        let ice = &mut self.npc_ice;
        ice.samples.clear();
        if budget == 0 || !self.physics.local_ice_ready() || !self.physics.has_liquid_sheet() {
            ice.through.clear();
            return;
        }
        let state = |index: usize| {
            let agent = self.agents.get(index)?;
            if agent.removed || !agent.combat.alive {
                return None;
            }
            self.physics.character_resume_state(agent.character)
        };
        ice.through.retain(|&index, generation| {
            self.agents.get(index).is_some_and(|agent| agent.generation == *generation)
                && state(index).is_some()
        });
        for &index in ice.through.keys() {
            if let Some(before) = state(index) {
                ice.samples.push(Sample { index, before, through: true });
            }
        }
        // Round-robin bounds the scan itself, including on dry land and when
        // the roster contains vacant slots.
        let count = self.agents.len();
        for _ in 0..budget.min(MAX_SAMPLES).min(count) {
            let index = ice.cursor % count;
            ice.cursor = (index + 1) % count;
            if !ice.through.contains_key(&index) {
                if let Some(before) = state(index) {
                    ice.samples.push(Sample { index, before, through: false });
                }
            }
        }
    }

    pub(super) fn resolve_npc_ice(
        &mut self,
        outcomes: &mut [CharacterMoveOutcome],
        contact: &mut IceContact<'_>,
    ) {
        if self.npc_ice.samples.is_empty() {
            return;
        }
        let _zone = gwe_profiler::zone!("sim/npc_ice");
        let Some((lo, hi)) = self.physics.liquid_bounds() else { return };
        let desc = npc_controller(Vec3::ZERO);
        let rest = desc.half_height + desc.radius + desc.offset;
        let gravity_delta = self.physics.gravity().y * desc.gravity_scale * self.dt;
        for sample in &self.npc_ice.samples {
            let index = sample.index;
            let Some(out) = outcomes.get_mut(index) else { continue };
            if out.error.is_some() || (!out.grounded && !sample.through) {
                continue;
            }
            let Some(state) = self.physics.character_resume_state(out.character) else { continue };
            // A new contact needs a sheet at the actual support height. Never
            // discard an ongoing fall based on the height of the bed below it.
            if !sample.through {
                let Some(y) = state.support_y else { continue };
                if y < lo.y - SUPPORT_EPS || y > hi.y + SUPPORT_EPS
                    || out.position.x < lo.x - SUPPORT_EPS || out.position.x > hi.x + SUPPORT_EPS
                    || out.position.z < lo.z - SUPPORT_EPS || out.position.z > hi.z + SUPPORT_EPS
                {
                    continue;
                }
            }
            let before = sample.before;
            // Confirm the actual support from the corrected capsule centre.
            // For an ongoing fall also probe from the earlier height: the
            // solid bed can still be within reach when the regular controller
            // sees the liquid but refuses to snap back up to its surface.
            let (origin, distance) = if let Some(support) = state.support_y {
                (out.position, (out.position.y - support) + SUPPORT_EPS)
            } else if sample.through {
                let origin = Vec3::new(
                    out.position.x, out.position.y.max(before.position.y), out.position.z,
                );
                (origin, rest + (origin.y - out.position.y) + SUPPORT_EPS)
            } else {
                continue;
            };
            let hit = self.physics.cast_ray_world(origin, -Vec3::Y, distance);
            if !hit.body.is_some_and(|id| self.physics.is_liquid_sheet(id))
                || state.support_y.is_some_and(|support| (hit.point.y - support).abs() > SUPPORT_EPS)
            {
                if out.grounded {
                    self.npc_ice.through.remove(&index);
                }
                continue;
            }
            let contact_margin = if sample.through { 0.001 } else { SUPPORT_EPS };
            let from_above = before.position.y >= hit.point.y + rest - contact_margin;
            let down_speed = if before.grounded {
                0.0
            } else {
                (-(before.vertical_velocity + gravity_delta)).max(0.0)
            };
            if !sample.through && self.npc_ice.through.len() >= MAX_SAMPLES {
                continue;
            }
            if out.grounded && from_above && contact(hit.point, down_speed, self.dt) {
                self.npc_ice.through.remove(&index);
                continue;
            }
            // Retain the horizontally resolved pose. Apply gravity once at the
            // pre-move height while allowing the controller to see solid ground
            // under the opening. The final body and outcome feed the same step
            // and ECS commit as the other NPCs.
            let start = CharacterResumeState::new(
                Vec3::new(out.position.x, before.position.y, out.position.z),
                before.vertical_velocity, false, None,
            );
            let Ok(movement) = self.physics.replay_vertical_through_liquid(
                out.character, start, self.dt,
            ) else {
                continue;
            };
            out.position = start.position + movement.translation;
            out.translation = out.position - before.position;
            out.velocity = out.translation / self.dt;
            out.grounded = movement.grounded;
            out.sliding_down_slope = movement.sliding_down_slope;
            self.npc_ice.through.insert(index, self.agents[index].generation);
        }
    }
}
