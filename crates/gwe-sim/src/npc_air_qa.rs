//! Opt-in movement and death fixture for the two-window NPC presentation check.

use super::{BodyDesc, PhysicsWorld, SimConfig, Vec3, WorldSim, CAPSULE_CENTER};
use gwe_configs::cover_profiles::CoverProfile;
use gwe_physics::ColliderShape;

const JUMP_TICK: u64 = 45;
const WALK_START: u64 = 135;
const WALK_END: u64 = 190;
const DEATH_TICK: u64 = 240;

impl WorldSim {
    /// Builds the LowWall capture arena with two actors and a fixed 60 Hz script.
    #[doc(hidden)]
    pub fn new_npc_air_qa(config: &SimConfig) -> Result<Self, String> {
        let config = SimConfig {
            root: config.root.clone(),
            level: "labx8".into(),
            agents: 2,
            combat: true,
            no_nav: true,
            hz: 60,
            ..Default::default()
        };
        let mut sim = Self::new_with_cform(&config, Some((&Self::cover_capture_floor(), 0)))?;
        let (shape, center) = Self::cover_capture_obstacle(CoverProfile::LowWall);
        let ColliderShape::Box { half_extents } = shape else {
            return Err("NPC air QA requires a box for the LowWall obstacle".into());
        };
        sim.physics
            .add_body(&BodyDesc::static_body(shape).at(center))
            .map_err(|e| format!("NPC air QA collider: {e:?}"))?;
        // The usual NPC guard prevents leaving unsupported terrain. Let the
        // same controller integrate a real walk-off in this fixture.
        sim.physics.guard_npc_walks(false);
        let positions = [
            Vec3::new(
                center.x,
                center.y + half_extents.y + CAPSULE_CENTER + 0.02,
                center.z,
            ),
            Vec3::new(-2.5, CAPSULE_CENTER + 0.02, 0.0),
        ];
        for (slot, position) in positions.into_iter().enumerate() {
            if !sim.remove_agent(slot) || !sim.respawn_agent(slot, Some(position)) {
                return Err(format!("NPC air QA spawn failed for slot {slot}"));
            }
        }
        sim.physics.step(sim.dt);
        sim.npc_air_qa = true;
        Ok(sim)
    }

    pub(super) fn drive_npc_air_qa(&mut self) {
        let walking = (WALK_START..WALK_END).contains(&self.tick);
        let velocity = if walking {
            Vec3::new(3.0, 0.0, 0.0)
        } else {
            Vec3::ZERO
        };
        self.requests[0].desired_velocity = velocity;
        self.requests[1].desired_velocity = Vec3::ZERO;
        self.agents[0].motion.intent = walking;
        self.agents[1].motion.intent = false;

        if self.tick == JUMP_TICK {
            let _ = self.physics.jump_character(self.agents[0].character);
        }
        if self.tick == DEATH_TICK {
            self.apply_physics_damage(0, 1_000.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires GWE_TEST_ROOT for the simulation asset root"]
    fn npc_air_qa_jumps_walks_off_and_leaves_a_corpse() {
        let config = SimConfig {
            root: std::env::var("GWE_TEST_ROOT").unwrap(),
            ..Default::default()
        };
        let mut sim = WorldSim::new_npc_air_qa(&config).unwrap();
        let character = sim.agents[0].character;
        let epoch = sim.agent_motion_epoch(0);
        let mut rose = false;
        let mut descended = false;
        let mut landed_on_wall = false;
        let mut walked_off = false;
        let mut landed_on_floor = false;
        let mut corpse = None;
        let mut last_position = sim.agent_snapshot_pair(0).unwrap().curr.position;
        for tick in 0..DEATH_TICK + 90 {
            sim.tick();
            let snapshot = sim.agent_snapshot_pair(0).unwrap();
            let position = snapshot.curr.position;
            let state = sim.physics.character_state(character).unwrap();
            assert_eq!(sim.agent_motion_epoch(0), epoch, "teleport at tick {tick}");
            assert!(sim.agent_alive(1), "second actor died at tick {tick}");
            if (JUMP_TICK..WALK_START).contains(&tick) {
                rose |= !state.grounded && position.y > last_position.y + 0.01;
                descended |= rose && !state.grounded && position.y < last_position.y - 0.01;
                landed_on_wall |= descended && state.grounded && position.y > 2.5;
            }
            if (WALK_START..DEATH_TICK).contains(&tick) {
                walked_off |= !state.grounded && position.y < last_position.y - 0.01;
                landed_on_floor |= walked_off && state.grounded && position.y < 1.0;
            }
            assert_eq!(sim.agent_alive(0), tick < DEATH_TICK, "life at tick {tick}");
            if tick >= DEATH_TICK {
                let at_death = *corpse.get_or_insert(position);
                assert!(
                    (position - at_death).length() < 0.001,
                    "corpse moved at tick {tick}"
                );
            }
            last_position = position;
        }
        assert!(
            rose && descended && landed_on_wall,
            "jump: {rose}, {descended}, {landed_on_wall}"
        );
        assert!(
            walked_off && landed_on_floor,
            "ledge: {walked_off}, {landed_on_floor}"
        );
    }
}
