//! Local movement has its own fixed clock. Only the player thread writes
//! the controller. Only the world thread writes the authoritative NPC BVH.
//! Exchange the last completed pose and a fresh set of nearby blockers.
use super::*;
use gwe_net_session::player_clock::FIXED_HZ;
use gwe_physics::{CharacterId, CharacterResumeState, PhysicsWorld};
use gwe_physics_rapier::{CharacterScene, RapierPhysicsWorld};

type Jump = (u64, f64, u64, Instant);
const STEP: f64 = 1. / FIXED_HZ as f64;

#[derive(Clone, Copy)]
pub(super) struct Pose {
    pub id: CharacterId,
    pub state: CharacterResumeState,
    pub aim: weapon_app::WeaponAim,
    pub body: body_app::BodyInput,
    listener: gwe_sound::PlayerState,
    swimming: bool,
    motion: crate::camera_motion::MotionSample,
    step_materials: [Option<u16>; 2],
    step_snow: [gwe_render::snow_tracks::SnowFooting; 2],
    water_contact: Option<[f32; 3]>,
    prev: Vec3,
    previous_gait_cycles: f64,
    eye: Vec3,
    at: Instant,
    published: Instant,
    remainder: f64,
    pub tick: u64,
}

impl Pose {
    pub(super) fn new(p: &player::PlayerSystem, state: CharacterResumeState, tick: u64, at: Instant) -> Self {
        Self {
            id: p.character,
            state,
            aim: weapon_app::aim_from_player(p),
            body: body_app::BodyInput {
                feet: p.controller.player.position,
                gait_cycles: p.controller.gait_cycles_at(1.0),
                ..body_app::BodyInput::from_player(p, false)
            },
            listener: audio_app::player_state(p),
            swimming: p.swimming(),
            motion: crate::camera_motion::motion_sample(p),
            step_materials: p.step_materials(),
            step_snow: p.step_snow(),
            water_contact: p.water_contact(),
            prev: p.controller.prev_position,
            previous_gait_cycles: p.controller.gait_cycles_at(0.0),
            eye: p.controller.eye() + p.view_offset(),
            at,
            published: Instant::now(),
            remainder: p.player_clock().accumulator(),
            tick,
        }
    }

    pub fn sync(&self, physics: &mut RapierPhysicsWorld) -> Result<(), String> {
        if physics.character_resume_state(self.id) != Some(self.state) {
            physics
                .set_character_resume_state(self.id, &self.state)
                .map_err(|e| format!("MT6 player mirror: {e:?}"))?;
        }
        Ok(())
    }

    pub(super) fn listener_position(&self) -> [f32; 3] {
        self.listener.listener_pose().position
    }

    fn present(&self, frame: &mut Frame) {
        let age = self.at.elapsed().as_secs_f64();
        let alpha = ((age + self.remainder) / STEP).min(1.) as f32;
        let feet = self.prev.lerp(self.body.feet, alpha);
        let gait_cycles = self.previous_gait_cycles
            + (self.body.gait_cycles - self.previous_gait_cycles) * f64::from(alpha);
        frame.body = Some(body_app::BodyInput { feet, gait_cycles, ..self.body });
        frame.eye = Some(self.eye + (feet - self.body.feet));
        frame.listener = Some(self.listener);
        frame.swimming = self.swimming;
        frame.motion_sample = self.motion;
        frame.step_materials = self.step_materials;
        frame.step_snow = self.step_snow;
        frame.water_contact = self.water_contact;
        gwe_profiler::plot("mt6/player_age_ms", age * 1000.);
    }
}

struct Exchange {
    inputs: Commands,
    pose: Pose,
    scene: Option<CharacterScene>,
    jump: Option<Jump>,
}

#[derive(Clone)]
pub(super) struct Port(Arc<Mutex<Exchange>>);

impl Port {
    pub fn pose(&self) -> Pose {
        self.0.lock().unwrap().pose
    }

    pub fn refresh(&self, physics: &RapierPhysicsWorld, id: CharacterId) -> Result<(), String> {
        let scene = physics
            .character_scene(id)
            .map_err(|e| format!("MT6 scene: {e:?}"))?;
        let old = self.0.lock().unwrap().scene.replace(scene);
        drop(old);
        Ok(())
    }
}

type Movement = JoinHandle<Result<player::PlayerSystem, String>>;

pub(super) struct Driver {
    pub port: Port,
    worker: Option<Movement>,
}

impl Driver {
    pub fn spawn(
        p: player::PlayerSystem,
        physics: &RapierPhysicsWorld,
        input: Input,
        tick: u64,
        time: Instant,
        environment: Option<crate::actor_environment::ActorEnvironment>,
    ) -> Result<Self, String> {
        let state = physics
            .character_resume_state(p.character)
            .ok_or("MT6 missing player capsule")?;
        let port = Port(Arc::new(Mutex::new(Exchange {
            inputs: Commands {
                held: input.held(),
                ..Default::default()
            },
            pose: Pose::new(&p, state, tick, time),
            scene: None,
            jump: None,
        })));
        port.refresh(physics, p.character)?;
        let link = port.clone();
        let worker = thread::Builder::new()
            .name("gwe-player".into())
            .spawn(move || {
                let result = run(p, link, time, environment);
                gwe_profiler::flush_thread();
                result
            })
            .map_err(|e| format!("MT6 player spawn: {e}"))?;
        Ok(Self {
            port,
            worker: Some(worker),
        })
    }

    pub fn send(&self, mut input: Input) -> Result<(), String> {
        input.weapon = crate::weapon_app::WeaponInput::default();
        self.port.0.lock().unwrap().inputs.offer(input)
    }

    pub fn read(&self, frame: &mut Frame) -> Result<(u64, Instant, Option<Jump>), String> {
        if self.worker.as_ref().unwrap().is_finished() {
            return Err("MT6 movement ended during play".into());
        }
        let (pose, jump) = {
            let mut mailbox = self.port.0.lock().unwrap();
            (mailbox.pose, mailbox.jump.take())
        };
        pose.present(frame);
        Ok((pose.tick, pose.published, jump))
    }

    pub(super) fn revoke(&self) -> usize {
        self.port.0.lock().unwrap_or_else(|e| e.into_inner()).inputs.revoke()
    }

    pub fn stop(&self) {
        self.port
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .inputs
            .stop = true;
        self.worker.as_ref().unwrap().thread().unpark();
    }

    pub fn finish(mut self, world: &mut World) -> Result<(), String> {
        self.stop();
        let mut p = self
            .worker
            .take()
            .unwrap()
            .join()
            .map_err(|_| "MT6 movement panic")??;
        self.port.pose().sync(&mut world.rt.sim.physics)?;
        // The synchronous save / interaction frame continues from the world
        // fraction. Never turn a presentation offset into physical movement.
        let remainder = world.rt.accumulator();
        let alpha = (remainder / STEP) as f32;
        p.player_clock_mut().restore_state(remainder, alpha);
        p.set_alpha(alpha);
        world.player = Some(p);
        Ok(())
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.stop();
            let _ = self.worker.take().unwrap().join();
        }
    }
}

fn run(
    mut p: player::PlayerSystem,
    port: Port,
    mut time: Instant,
    environment: Option<crate::actor_environment::ActorEnvironment>,
) -> Result<player::PlayerSystem, String> {
    #[cfg(feature = "tracy")]
    if let Some(c) = gwe_profiler::tracy_client::Client::running() {
        c.set_thread_name("gwe-player");
    }
    let start = time;
    let initial = port.pose();
    let mut state = initial.state;
    let mut steps = 0u64;
    let mut stalls = 0u64;
    let mut queries = None;
    let mut foot_cache = body_app::ProbeCache::default();
    let mut pending = None;
    let mut travelled = 0.;
    let dropped = p.player_clock().dropped_steps();
    loop {
        let due = time + Duration::from_secs_f64((STEP - p.player_clock().accumulator()).max(0.));
        let now = Instant::now();
        let (scene, input) = {
            let mut exchange = port.0.lock().unwrap();
            if exchange.inputs.stop && exchange.inputs.edges.is_empty() && pending.is_none() {
                break;
            }
            if now < due {
                drop(exchange);
                let _wait = gwe_profiler::tracy_zone!("mt6/player/wait");
                thread::park_timeout(due - now);
                continue;
            }
            (exchange.scene.take(), exchange.inputs.take())
        };
        let _step = gwe_profiler::zone!("mt6/player/step");
        if let Some(scene) = scene {
            queries = Some(
                scene
                    .into_queries(&state)
                    .map_err(|e| format!("MT6 player queries: {e:?}"))?,
            );
        }
        let (physics, local, center) = queries.as_mut().ok_or("MT6 missing query scene")?;
        let raw = (now - time).as_secs_f32();
        time = now;
        if let Some((yaw, pitch)) = input.yaw_pitch {
            p.controller.player.yaw = yaw;
            p.controller.player.pitch = pitch;
        }
        if !CharacterScene::covers(*center, state.position) {
            // A stalled world must never allow walking beyond known geometry.
            // Retain a jump in the normal controller latch across this pause.
            stalls += 1;
            p.set_pending_jump(p.pending_jump() || input.movement.jump);
            // No new blocker set can arrive after shutdown.
            pending = if port.0.lock().unwrap().inputs.stop {
                None
            } else {
                pending.or(input.jump_mark)
            };
            continue;
        }
        pending = pending.or(input.jump_mark);
        let before = p.controller.player.position;
        p.character = *local;
        p.controller.set_step_length(input.step_length);
        let count = p.apply_frame_filtered(
            &input.movement, raw, false, Some(physics),
            |player, input| {
                if let Some(environment) = &environment {
                    environment.filter_input(player, input);
                }
            },
            |player| {
                if let Some(environment) = &environment {
                    environment.step(player);
                }
            },
        )?;
        p.character = initial.id;
        if count == 0 {
            continue;
        }
        state = physics
            .character_resume_state(*local)
            .ok_or("MT6 lost local capsule")?;
        travelled += (p.controller.player.position - before).length();
        let jump = pending
            .take()
            .map(|(id, at)| (id, at, initial.tick + steps + 1, Instant::now()));
        steps += count as u64;
        let mut pose = Pose::new(&p, state, initial.tick + steps, time);
        if input.camera_motion {
            pose.motion = pose.motion.checked(&p, physics);
        }
        if let Some(probes) = input.foot_probes {
            foot_cache.sample(physics, probes, &mut pose.body, raw);
        }
        let mut exchange = port.0.lock().unwrap();
        exchange.pose = pose;
        if exchange.jump.is_none() {
            exchange.jump = jump;
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    println!("mt6 player: steps={steps} elapsed_s={elapsed:.4} hz={:.3} dropped_steps={} scene_stalls={stalls} distance_m={travelled:.3}",
        steps as f64 / elapsed.max(1e-9), p.player_clock().dropped_steps() - dropped);
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_physics::{BodyDesc, ColliderShape, Vec3 as V};

    fn standing() -> (RapierPhysicsWorld, player::PlayerSystem) {
        let cfg = player::PlayerConfig::default();
        let mut world = RapierPhysicsWorld::with_gravity(V::new(0., cfg.gravity, 0.));
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(40., 1., 40.)).at(V::new(0., -1., 0.)),
            )
            .unwrap();
        world.step(STEP as f32);
        let mut p = player::spawn_player(
            &mut world,
            &cfg,
            gwe_render::ViewFocus {
                center: Vec3::new(0., 0.5, 0.),
                radius: 4.,
            },
        )
        .unwrap();
        for _ in 0..60 {
            p.apply(
                &player::PlayerInput::default(),
                STEP as f32,
                Some(&mut world),
            )
            .unwrap();
            world.step(STEP as f32);
        }
        assert!(p.controller.player.grounded);
        (world, p)
    }

    #[test]
    fn body_stride_uses_confirmed_motor_progress_instead_of_capsule_drift() {
        let (mut world, mut p) = standing();
        p.controller.player.horizontal_velocity = Vec3::X * 0.16;
        let idle = body_app::BodyInput::from_player(&p, false);
        assert!(idle.speed > 0.15 && !idle.advancing);

        let walk = player::PlayerInput { forward: 1.0, ..Default::default() };
        for _ in 0..10 {
            p.apply(&walk, STEP as f32, Some(&mut world)).unwrap();
            world.step(STEP as f32);
        }
        // Render alpha can hold at either endpoint across multiple frames.
        for alpha in [0.0, 0.5, 1.0, 1.0] {
            p.set_alpha(alpha);
            assert!(body_app::BodyInput::from_player(&p, false).advancing);
        }
    }

    #[test]
    fn player_moves_and_jumps_while_the_world_is_stopped() {
        let (world, p) = standing();
        let before = world.character_resume_state(p.character).unwrap();
        let driver = Driver::spawn(p, &world, Input::default(), 11, Instant::now(), None).unwrap();
        let mut input = Input::default();
        input.movement.forward = 1.;
        input.movement.jump = true;
        input.jump_mark = Some((7, 0.));
        driver.send(input).unwrap();
        let start = Instant::now();
        while driver.port.pose().tick < 21 {
            assert!(start.elapsed() < Duration::from_secs(3));
            thread::sleep(Duration::from_millis(1));
        }
        let pose = driver.port.pose();
        driver.stop();
        assert_eq!(world.character_resume_state(pose.id), Some(before));
        assert!(pose.state.position.y > before.position.y + 0.1);
        assert!((pose.state.position - before.position).length() > 0.3);
        assert!(pose.body.speed > 0.);
        let jump = driver.port.0.lock().unwrap().jump.unwrap();
        assert_eq!(jump.0, 7);
        assert!(jump.2 > 11 && jump.2 <= pose.tick);
    }

    #[test]
    fn moving_and_jumping_into_a_wall_matches_the_shared_world() {
        let (mut original, mut a) = standing();
        let (mut source, mut b) = standing();
        for world in [&mut original, &mut source] {
            world
                .add_body(
                    &BodyDesc::static_body(ColliderShape::cuboid(10., 4., 0.25))
                        .at(V::new(0., 2., -2.)),
                )
                .unwrap();
            world.step(STEP as f32);
        }
        a.controller.player.yaw = 0.;
        b.controller.player.yaw = 0.;
        let id = b.character;
        let mut state = source.character_resume_state(id).unwrap();
        for tick in 0..90 {
            let input = player::PlayerInput {
                forward: 1.,
                jump: tick == 4,
                ..Default::default()
            };
            a.apply(&input, STEP as f32, Some(&mut original)).unwrap();
            original.step(STEP as f32);
            let (mut local, handle, _) = source
                .character_scene(id)
                .unwrap()
                .into_queries(&state)
                .unwrap();
            b.character = handle;
            b.apply(&input, STEP as f32, Some(&mut local)).unwrap();
            state = local.character_resume_state(handle).unwrap();
            assert_eq!(
                original.character_resume_state(a.character),
                Some(state),
                "tick {tick}"
            );
            assert_eq!(a.controller.player.position, b.controller.player.position);
        }
        assert!(state.grounded);
        assert!(state.position.z > -1.75 && state.position.z < -0.5);
    }
}
