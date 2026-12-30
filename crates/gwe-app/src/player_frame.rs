//! Both graphical loops share tick-addressed local movement. A network client
//! keeps its prediction clock, independent of any local simulation.
use crate::{
    net_app::NetSession,
    player::{PlayerInput, PlayerSystem},
};
use gwe_physics_rapier::RapierPhysicsWorld;

#[cfg(test)]
pub(crate) fn advance(
    player: &mut PlayerSystem,
    session: Option<&mut NetSession>,
    input: &PlayerInput,
    raw_dt: f32,
    paused: bool,
    shared: Option<&mut RapierPhysicsWorld>,
) -> Result<usize, String> {
    advance_with_environment(player, session, input, raw_dt, paused, shared, None)
}

pub(crate) fn advance_with_environment(
    player: &mut PlayerSystem,
    session: Option<&mut NetSession>,
    input: &PlayerInput,
    raw_dt: f32,
    paused: bool,
    mut shared: Option<&mut RapierPhysicsWorld>,
    environment: Option<&crate::actor_environment::ActorEnvironment>,
) -> Result<usize, String> {
    match session {
        Some(net) => net.step_local_player(input, raw_dt, paused, player, shared),
        // Even a deterministic 1/60 s frame may start with a fractional
        // remainder and a jump latched before a save. A forced single step
        // would clear both and override the interpolation factor.
        None => {
            if let Some(world) = player.physics_world_mut(shared.as_deref_mut()) {
                world.clear_network_character_proxies().map_err(|error| error.to_string())?;
            }
            player.apply_frame_filtered(
                input, raw_dt, paused, shared,
                |player, input| {
                    if let Some(environment) = environment {
                        environment.filter_input(player, input);
                    }
                },
                |player| {
                    if let Some(environment) = environment {
                        environment.step(player);
                    }
                },
            )
        }
    }
}

pub fn receive_props(
    net: Option<&mut NetSession>,
    props: Option<&mut crate::moving_prop::Props>,
    player: Option<&mut PlayerSystem>,
    actor: Option<&gwe_lua_api::SharedActor>,
) -> Result<(), String> {
    let Some(net) = net else { return Ok(()) };
    if let Some((hp, actor)) = net.take_player_health().zip(actor) {
        actor.set_hp(hp);
    }
    let (Some(props), Some(player)) = (props, player) else { return Ok(()) };
    let world = player.physics_world_mut(None).ok_or("missing client prediction world")?;
    if let Some(data) = net.take_props() {
        props.apply_timed_network_state(world, &data, net.prop_audio_window())?;
    }
    Ok(())
}

pub fn render_props(
    props: &mut crate::moving_prop::Props,
    renderer: &mut gwe_render::Renderer,
    player: Option<&mut PlayerSystem>,
    sim: Option<&mut crate::sim_app::SimRuntime>,
    steps: usize,
    predicted: bool,
) -> Result<(), String> {
    if predicted {
        let world = player.and_then(|pl| pl.physics_world(None)).ok_or("missing client prediction world")?;
        props.update_network(renderer, world)
    } else {
        props.update(renderer, player, sim, steps)
    }
}

/// Borrowed only for one schedule. Zero-step frames retain edges. Catch-up
/// frames consume them once, with a different pose for each world step.
pub(crate) struct WorldInput<'a> {
    pub prop: Option<&'a mut crate::moving_prop::Props>,
    pub player: Option<&'a mut PlayerSystem>,
    pub actor: Option<&'a gwe_lua_api::SharedActor>,
    pub host: Option<&'a mut NetSession>,
    pub cull: Option<&'a mut crate::cull::CullContext>,
    pub environment: Option<&'a crate::actor_environment::ActorEnvironment>,
    pub input: PlayerInput,
    pub auto: Option<bool>,
}

impl WorldInput<'_> {
    pub fn prepare(&mut self, plan: &gwe_core::fixed_clock::FrameSchedule) {
        if let Some(player) = self.player.as_mut() {
            player.prepare_world_frame(plan, self.input.jump);
        }
    }

    pub fn before(&mut self, world: &mut gwe_headless::sim::WorldSim, tick: u64) -> Result<(), String> {
        if let Some(pl) = self.player.as_mut() {
            if let Some(host) = self.host.as_ref() {
                host.sync_host_player_collision(pl, &mut world.physics)?;
            } else {
                world.physics.clear_network_character_proxies().map_err(|error| error.to_string())?;
            }
            let _zone = gwe_profiler::zone!("player/fixed_step");
            let input = self.auto.map_or(self.input, |charged| crate::net_auto_input(tick, charged));
            pl.step_world_input_in_environment(input, &mut world.physics, self.host.is_none(), |player, input| {
                if let Some(environment) = self.environment {
                    environment.filter_input(player, input);
                }
            })?;
            self.input.jump = false;
            self.input.jump_release = false;
        }
        if let Some(prop) = &mut self.prop {
            let aim = self.player.as_deref().map(crate::weapon_app::aim_from_player);
            if let Some(host) = self.host.as_mut() {
                if host.take_prop_grab_reset() {
                    prop.clear_remote_grabs();
                }
                while let Some(peer) = host.take_prop_release() {
                    prop.release_remote(peer);
                }
                let peer_aim = |peer| {
                    let (origin, direction) = host.prop_peer_aim(peer)?;
                    Some(crate::weapon_app::WeaponAim { origin, direction })
                };
                prop.carry_remote(&mut world.physics, peer_aim)?;
                while let Some((peer, spawn)) = host.take_prop_interact() {
                    if let Some((origin, direction)) = host.prop_peer_aim(peer) {
                        prop.interact_remote(
                            &world.physics,
                            peer,
                            spawn,
                            crate::weapon_app::WeaponAim { origin, direction },
                        );
                    }
                }
            }
            prop.open_for_npcs(world);
            let world_ms = (u128::from(world.tick) * 1000 / u128::from(world.hz.max(1)))
                .min(u128::from(u64::MAX)) as u64;
            prop.before_timed_tick(&mut world.physics, aim, self.actor, world_ms)?;
            if let Some(host) = self.host.as_mut() {
                let target = host.prop_world_mut().ok_or("missing network player collision world")?;
                prop.sync_server_colliders(&world.physics, target)?;
            }
            prop.sync_passages(world);
            prop.apply_blasts(world, self.host.as_deref_mut());
            if self.host.is_none() {
                if let Some(tracks) = self.player.as_deref().and_then(|pl| pl.climate_tracks()) {
                    prop.load_ice(&mut world.physics, tracks, 1. / world.hz.max(1) as f32);
                }
            }
        }
        if self.host.is_none() && world.has_escorts() {
            let position = self.player.as_deref()
                .filter(|_| self.actor.is_none_or(|actor| actor.snapshot().hp > 0.0))
                .map(|player| player.controller.player.position.to_array());
            world.set_escort_player(0, position);
        }
        if let Some(host) = self.host.as_mut() {
            let picked = host.begin_world_tick(self.player.as_deref(), world);
            let damage = host.take_host_shot_damage();
            if let Some(actor) = self.actor.filter(|_| damage > 0.) {
                actor.apply_damage(damage);
            }
            if world.has_escorts() && self.actor.is_some_and(|actor| actor.snapshot().hp <= 0.0) {
                world.set_escort_player(0, None);
            }
            crate::cull::CullContext::picked(self.cull.as_deref_mut(), &picked);
            if let Some(prop) = &mut self.prop {
                while let Some(peer) = host.take_grenade_throw() {
                    if let Some((origin, direction)) = host.prop_peer_aim(peer) {
                        prop.throw_remote_grenade(
                            &mut world.physics,
                            crate::weapon_app::WeaponAim { origin, direction },
                            host,
                            peer,
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub fn after(&mut self, world: &mut gwe_headless::sim::WorldSim) {
        if let (Some(environment), Some(player)) = (self.environment, self.player.as_deref()) {
            environment.step(player);
        }
        if let Some(prop) = &mut self.prop {
            if self.host.is_none() {
                prop.after_tick(world);
            }
        }
        if let Some(host) = self.host.as_mut() {
            host.commit_world_tick(world);
            // Complete poses at 20 Hz. A later update also repairs a missed frame.
            if let Some(prop) = self.prop.as_deref() {
                if host.joined_count() != 0 && host.travel_target().is_none() && world.tick % world.hz.div_ceil(20).max(1) as u64 == 0 {
                    if let Err(error) = prop.encode_network_state(&world.physics).and_then(|b| host.send_timed_props(&b)) {
                        log::warn!("network props: {error}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::{spawn_player, PlayerConfig};
    use gwe_core::fixed_clock::{FixedClock, PausePolicy};
    use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3};

    const DT: f32 = 1. / 60.;

    fn standing() -> (RapierPhysicsWorld, PlayerSystem) {
        let config = PlayerConfig::default();
        let mut world = RapierPhysicsWorld::with_gravity(Vec3::new(0., config.gravity, 0.));
        let floor = ColliderShape::cuboid(50., 1., 50.);
        world
            .add_body(&BodyDesc::static_body(floor).at(Vec3::new(0., -1., 0.)))
            .unwrap();
        world.step(DT);
        let mut player = spawn_player(
            &mut world,
            &config,
            gwe_render::ViewFocus {
                center: glam::Vec3::new(0., 0.5, 0.),
                radius: 4.,
            },
        )
        .unwrap();
        for _ in 0..60 {
            player
                .apply(&PlayerInput::default(), DT, Some(&mut world))
                .unwrap();
            world.step(DT);
        }
        assert!(player.controller.player.grounded);
        (world, player)
    }

    #[test]
    fn headless_step_consumes_a_restored_jump_without_resetting_the_fraction() {
        let (mut world, mut player) = standing();
        let mut clock = FixedClock::new(60, 4);
        clock.restore(119, 0.005);
        player.player_clock_mut().restore_state(0.005, 0.3);
        player.set_pending_jump(true);
        let plan = clock.schedule(DT, PausePolicy::Run);
        assert_eq!(
            advance(
                &mut player,
                None,
                &PlayerInput::default(),
                DT,
                false,
                Some(&mut world)
            )
            .unwrap(),
            1
        );
        assert!(
            !player.controller.player.grounded,
            "the jump must reach the controller"
        );
        assert!(!player.pending_jump());
        assert_eq!(player.player_clock().accumulator(), plan.remainder);
        assert_eq!(player.alpha(), plan.alpha);
    }

    #[test]
    fn frame_counts_and_losses_follow_the_offline_clock() {
        let (mut world, mut player) = standing();
        let mut clock = FixedClock::new(60, 4);
        for (dt, paused, press, expected) in [
            (0.09, false, false, 4),
            (0.011, false, false, 1),
            (0.001, false, true, 0),
            (0.5, true, false, 0),
            (0.034, false, false, 2),
            (0.5, false, false, 4),
        ] {
            let plan = clock.schedule(dt, PausePolicy::from_paused(paused));
            let input = PlayerInput {
                jump: press,
                ..Default::default()
            };
            let steps = advance(&mut player, None, &input, dt, paused, Some(&mut world)).unwrap();
            assert_eq!(steps, expected);
            assert_eq!(steps as u32, plan.steps);
            assert_eq!(player.pending_jump(), press);
            assert!(
                player.controller.player.grounded,
                "pause must clear the pending jump"
            );
            assert_eq!(player.player_clock().accumulator(), plan.remainder);
            assert_eq!(player.player_clock().dropped_steps(), clock.dropped_steps());
            assert!((player.player_clock().dropped_time() - clock.lost_time()).abs() < 1e-9);
        }
    }

    /// Plan 96b §3: a jump hold opened by a grounded press is dropped by a
    /// paused frame and by a state restore — the held key alone must not
    /// re-arm the preparation after resuming.
    #[test]
    fn paused_frame_drops_the_jump_hold_and_needs_a_fresh_press() {
        let (mut world, mut player) = standing();
        let press = PlayerInput {
            jump: true,
            jump_held: true,
            ..Default::default()
        };
        assert_eq!(
            advance(&mut player, None, &press, DT, false, Some(&mut world)).unwrap(),
            1
        );
        assert!(
            player.controller.jump_hold_armed(),
            "grounded press opens the preparation"
        );
        // Pause: no step runs, the preparation and the pending press drop.
        assert_eq!(
            advance(&mut player, None, &press, DT, true, Some(&mut world)).unwrap(),
            0
        );
        assert!(!player.controller.jump_hold_armed());
        assert_eq!(player.controller.jump_hold_ticks(), 0);
        // Resuming with the key still held never re-arms without a new press.
        let hold = PlayerInput {
            jump_held: true,
            ..Default::default()
        };
        advance(&mut player, None, &hold, DT, false, Some(&mut world)).unwrap();
        assert!(!player.controller.jump_hold_armed());
        // Restore clears an open preparation as well.
        let (mut world2, mut player2) = standing();
        let feet = player2.controller.player.position;
        advance(&mut player2, None, &press, DT, false, Some(&mut world2)).unwrap();
        assert!(player2.controller.jump_hold_armed());
        player2
            .restore_state(feet, gwe_core::Vec3::ZERO, 0.0, true, 0.0, 0.0, Some(&mut world2))
            .unwrap();
        assert!(!player2.controller.jump_hold_armed());
    }
}
