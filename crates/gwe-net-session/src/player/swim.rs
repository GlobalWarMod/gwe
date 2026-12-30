use super::{
    accelerate_toward, forward_xz, from_p, horizontal_part, right_xz, to_p, MoveOutcome,
    IceSurface, MovementEffort, PhysicsWorld, PlayerConfig, PlayerController, PlayerInput, PlayerPhysics,
    RapierPlayerPhysics, Vec3, WaterField, PLAYER_CONTROLLER_OFFSET,
};

const ENTRY_SUBMERGENCE: f32 = 0.45;
const EXIT_HYSTERESIS: f32 = 0.08;
const FLOOR_CLEARANCE: f32 = 0.07;
const EYE_ABOVE_WATER: f32 = 0.12;
const ICE_EXIT_CLEARANCE: f32 = 0.001;
const ICE_EXIT_MIN_DIRECTION: f32 = 0.1;

fn nominal_rest_depth(eye_height: f32) -> f32 {
    (eye_height - EYE_ABOVE_WATER).max(ENTRY_SUBMERGENCE)
}

#[derive(Clone, Debug, Default)]
pub(super) struct SwimState {
    pub active: bool,
    pub eye_drop: [f32; 2],
    pub ice_exit: Option<IceExit>,
    pub exit_consumed: bool,
}

impl SwimState {
    pub fn update_eye(&mut self, drop: f32, dt: f32) {
        let current = self.eye_drop[1];
        self.eye_drop = [
            current,
            current + (drop - current).clamp(-3.0 * dt, 3.0 * dt),
        ];
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct IceExit {
    start: Vec3,
    lip: Vec3,
    end: Vec3,
    direction: Vec3,
    elapsed: f32,
    rise_fraction: f32,
    duration: f32,
}

impl IceExit {
    fn at(&self, elapsed: f32) -> Vec3 {
        let progress = (elapsed / self.duration).min(1.0);
        let smooth = |t: f32| t * t * (3.0 - 2.0 * t);
        if progress < self.rise_fraction {
            self.start.lerp(self.lip, smooth(progress / self.rise_fraction))
        } else {
            self.lip.lerp(self.end, smooth((progress - self.rise_fraction) / (1.0 - self.rise_fraction)))
        }
    }
}

fn footing_closed(feet: Vec3, radius: f32, closed: &impl Fn(f32, f32) -> bool) -> bool {
    footprint(radius).iter().all(|&(dx, dz)| closed(feet.x + dx, feet.z + dz))
}

fn clear_exit_segment(
    physics: &mut RapierPlayerPhysics<'_>,
    water: &WaterField,
    closed: &impl Fn(f32, f32) -> bool,
    cfg: &PlayerConfig,
    from: Vec3,
    to: Vec3,
) -> bool {
    let span = to - from;
    let center = from + Vec3::Y * cfg.capsule_center_offset();
    physics.capsule_clear(center, span, cfg.capsule_half_height, cfg.capsule_radius)
        && ice_path_clear(from, to, cfg, water, closed)
}

fn find_ice_exit(
    physics: &mut RapierPlayerPhysics<'_>,
    water: &WaterField,
    ice: &dyn IceSurface,
    closed: &impl Fn(f32, f32) -> bool,
    cfg: &PlayerConfig,
    start: Vec3,
    direction: Vec3,
    [duration, reach]: [f32; 2],
) -> Option<IceExit> {
    let surface = water.surface_y(start.x, start.z)?;
    if !(PLAYER_CONTROLLER_OFFSET..=2.0 * cfg.capsule_center_offset()).contains(&(surface - start.y))
        || closed(start.x, start.z)
    {
        return None;
    }

    let radius = cfg.capsule_radius;
    let samples = (reach / (radius * 0.25)).ceil() as usize;
    for i in 1..=samples {
        let mut end = start + direction * (reach * i as f32 / samples as f32);
        if !footing_closed(end, radius + PLAYER_CONTROLLER_OFFSET, closed) {
            continue;
        }
        let support = ice.surface(end.x, end.z)?;
        let rise = support - start.y;
        if !(PLAYER_CONTROLLER_OFFSET..=2.0 * cfg.capsule_center_offset()).contains(&rise) {
            return None;
        }
        end.y = support + PLAYER_CONTROLLER_OFFSET + ICE_EXIT_CLEARANCE;
        let lip = Vec3::new(start.x, end.y, start.z);
        if !clear_exit_segment(physics, water, closed, cfg, start, lip)
            || !clear_exit_segment(physics, water, closed, cfg, lip, end)
        {
            return None;
        }
        let rise_fraction = ((lip.y - start.y) / ((lip.y - start.y) + end.distance(lip)))
            .clamp(0.35, 0.7);
        return Some(IceExit { start, lip, end, direction, elapsed: 0.0, rise_fraction, duration });
    }
    None
}

pub(super) fn cancel_ice_exit(
    controller: &mut PlayerController,
    physics: &mut RapierPlayerPhysics<'_>,
) -> Result<(), String> {
    if controller.swim.ice_exit.take().is_none() {
        return Ok(());
    }
    let mut state = physics.world.character_resume_state(physics.character)
        .ok_or("missing climbing capsule")?;
    state.vertical_velocity = 0.0;
    physics.world.set_character_resume_state(physics.character, &state)
        .map_err(|e| format!("cancel ice exit: {e}"))?;
    controller.player.velocity = Vec3::ZERO;
    controller.player.horizontal_velocity = Vec3::ZERO;
    Ok(())
}

pub(super) fn step_ice_exit(
    controller: &mut PlayerController,
    physics: &mut RapierPlayerPhysics<'_>,
    water: &WaterField,
    ice: &dyn IceSurface,
    closed: impl Fn(f32, f32) -> bool,
    input: &PlayerInput,
    dt: f32,
    settings: [f32; 2],
) -> Result<Option<MoveOutcome>, String> {
    if !dt.is_finite() || dt <= 0.0 {
        return Err("invalid ice exit step duration".into());
    }
    let cfg = controller.cfg;
    let feet = controller.player.position;
    let yaw = controller.player.yaw;
    let wish = forward_xz(yaw) * input.forward.clamp(-1.0, 1.0)
        + right_xz(yaw) * input.strafe.clamp(-1.0, 1.0);
    if controller.swim.ice_exit.is_none()
        && (input.jump || input.jump_held)
        && !controller.swim.exit_consumed
        && wish.length_squared() >= ICE_EXIT_MIN_DIRECTION.powi(2)
    {
        controller.swim.ice_exit = find_ice_exit(
            physics, water, ice, &closed, &cfg, feet, wish.normalize(), settings,
        );
    }
    let Some(mut exit) = controller.swim.ice_exit else { return Ok(None) };
    controller.swim.exit_consumed |= input.jump || input.jump_held;
    let previous_elapsed = exit.elapsed;
    exit.elapsed = (exit.elapsed + dt).min(exit.duration);
    let next = exit.at(exit.elapsed);
    let crossed_lip = previous_elapsed / exit.duration < exit.rise_fraction
        && exit.elapsed / exit.duration > exit.rise_fraction;
    let bend = if crossed_lip { exit.lip } else { next };
    let supported = ice.surface(exit.end.x, exit.end.z).is_some_and(|y| {
        (y + PLAYER_CONTROLLER_OFFSET + ICE_EXIT_CLEARANCE - exit.end.y).abs() <= ICE_EXIT_CLEARANCE
    }) && footing_closed(exit.end, cfg.capsule_radius, &closed);
    if wish.dot(exit.direction) < ICE_EXIT_MIN_DIRECTION || !supported
        || !clear_exit_segment(physics, water, &closed, &cfg, feet, bend)
        || (crossed_lip && !clear_exit_segment(physics, water, &closed, &cfg, bend, next))
    {
        cancel_ice_exit(controller, physics)?;
        return Ok(None);
    }

    let grounded = exit.elapsed >= exit.duration;
    if grounded {
        let surface = exit.end.y - PLAYER_CONTROLLER_OFFSET - ICE_EXIT_CLEARANCE;
        if ice.contact([next.x, surface, next.z], 0.0, dt).is_none() {
            cancel_ice_exit(controller, physics)?;
            return Ok(None);
        }
    }
    let center = next + Vec3::Y * cfg.capsule_center_offset();
    let velocity = (next - feet) / dt;
    let mut state = physics.world.character_resume_state(physics.character)
        .ok_or("missing climbing capsule")?;
    state.position = to_p(center);
    state.grounded = grounded;
    state.support_y = None;
    state.vertical_velocity = if grounded { 0.0 } else { velocity.y };
    physics.world.set_character_resume_state(physics.character, &state)
        .map_err(|e| format!("finish ice exit move: {e}"))?;
    let outcome = MoveOutcome { position: center, velocity, grounded };
    finish_water_move(controller, feet, next, outcome);
    controller.swim.active = false;
    controller.swim.ice_exit = (!grounded).then_some(exit);
    controller.swim.update_eye(0.0, dt);
    Ok(Some(outcome))
}

struct WaterColumn {
    surface: f32,
    bottom: Option<f32>,
}

impl WaterColumn {
    fn at(
        physics: &mut RapierPlayerPhysics<'_>,
        water: &WaterField,
        feet: Vec3,
        eye_height: f32,
        min_depth: f32,
        was_swimming: bool,
        under_ice: bool,
    ) -> Option<Self> {
        let surface = water.surface_y(feet.x, feet.z)?;
        let submergence = surface - feet.y;
        if submergence < ENTRY_SUBMERGENCE - if was_swimming { EXIT_HYSTERESIS } else { 0.0 } {
            return None;
        }
        let origin = Vec3::new(feet.x, surface + PLAYER_CONTROLLER_OFFSET, feet.z);
        // Look past the feet and the intended floating pose. A ray that stops
        // at the feet cannot see the bed while the capsule still has clearance.
        let reach = submergence
            .max(min_depth)
            .max(nominal_rest_depth(eye_height))
            + FLOOR_CLEARANCE
            + PLAYER_CONTROLLER_OFFSET;
        let bottom = physics.surface_below(origin, reach);
        if let Some(bottom) = bottom {
            let depth = surface - bottom;
            let required = min_depth - if was_swimming { EXIT_HYSTERESIS } else { 0.0 };
            // A deck or floor above the feet belongs to a different layer.
            if bottom > feet.y + PLAYER_CONTROLLER_OFFSET
                || (depth < required && !(was_swimming && under_ice))
            {
                return None;
            }
        }
        Some(Self { surface, bottom })
    }

    fn rest_depth(&self, eye_height: f32) -> f32 {
        let depth = nominal_rest_depth(eye_height);
        self.bottom
            .map_or(depth, |bed| depth.min(self.surface - bed - FLOOR_CLEARANCE))
    }
}

pub(super) fn step(
    controller: &mut PlayerController,
    physics: &mut RapierPlayerPhysics<'_>,
    water: &WaterField,
    closed: impl Fn(f32, f32) -> bool,
    input: &PlayerInput,
    dt: f32,
    [min_depth, speed, vertical_speed]: [f32; 3],
    flow: [f32; 2],
) -> Result<Option<MoveOutcome>, String> {
    let feet = controller.player.position;
    let Some(column) = WaterColumn::at(
        physics,
        water,
        feet,
        controller.cfg.eye_height,
        min_depth,
        controller.swim.active,
        closed(feet.x, feet.z),
    ) else {
        return Ok(None);
    };
    if !dt.is_finite() || dt <= 0.0 {
        return Err("invalid swim step duration".into());
    }

    let cfg = controller.cfg;
    let yaw = controller.player.yaw;
    let forward = input.forward.clamp(-1.0, 1.0);
    let strafe = input.strafe.clamp(-1.0, 1.0);
    let wish = (forward_xz(yaw) * forward + right_xz(yaw) * strafe).clamp_length_max(1.0) * speed;
    // Accelerate in the frame of the water. Subtract the previous
    // advective velocity before adding it back or drift compounds per tick.
    let drift = if flow[0].is_finite() && flow[1].is_finite() {
        Vec3::new(flow[0], 0., flow[1])
    } else {
        Vec3::ZERO
    };
    let relative = (controller.player.horizontal_velocity - drift).clamp_length_max(speed);
    let horizontal = accelerate_toward(relative, wish, cfg.ground_accel, dt) + drift;

    let rest_depth = column.rest_depth(cfg.eye_height);
    let neutral_y = column.surface - rest_depth;
    let pitch = controller.player.pitch.sin() * forward;
    let steer = if input.jump_held || input.jump {
        1.0
    } else {
        pitch
    };
    let target_y = if steer.abs() <= 0.05 {
        neutral_y
    } else if steer > 0.0 {
        // The ascent action returns the eyes to the air without a takeoff.
        (neutral_y + EYE_ABOVE_WATER).min(column.surface - ENTRY_SUBMERGENCE)
    } else {
        column
            .bottom
            .map_or(f32::NEG_INFINITY, |bed| bed + FLOOR_CLEARANCE)
    };
    let limit = vertical_speed
        * if steer.abs() <= 0.05 {
            1.0
        } else {
            steer.abs()
        };
    let vertical = ((target_y - feet.y) / dt).clamp(-limit, limit);
    let vertical = Vec3::Y * vertical;

    // Let Rapier sweep the normal capsule against bridges, terrain and props.
    // The local water/ice surface is separate from Rapier's solid geometry.
    let mut state = physics
        .world
        .character_resume_state(physics.character)
        .ok_or("missing swimming capsule")?;
    let offset = Vec3::Y * cfg.capsule_center_offset();
    let center = from_p(state.position);
    let mut translation = Vec3::ZERO;
    for desired in [horizontal + vertical, vertical, horizontal] {
        let delta = physics.world.swim_translation(physics.character, to_p(desired), dt)
            .map_err(|e| format!("swim sweep: {e}"))?;
        let next = center + from_p(delta) - offset;
        if ice_path_clear(feet, next, &cfg, water, &closed) {
            translation = from_p(delta);
            break;
        }
    }
    let position = center + translation - offset;
    let velocity = translation / dt;
    state.position = to_p(center + translation);
    state.grounded = false;
    state.support_y = None;
    state.vertical_velocity = velocity.y;
    physics
        .world
        .set_character_resume_state(physics.character, &state)
        .map_err(|e| format!("finish swim move: {e}"))?;
    let outcome = MoveOutcome { position: center + translation, velocity, grounded: false };
    finish_water_move(controller, feet, position, outcome);
    controller.swim.active = true;
    controller
        .swim
        .update_eye((cfg.eye_height - rest_depth - EYE_ABOVE_WATER).max(0.0), dt);
    Ok(Some(outcome))
}

fn finish_water_move(controller: &mut PlayerController, feet: Vec3, position: Vec3, outcome: MoveOutcome) {
    controller.prev_position = feet;
    controller.player.position = position;
    controller.player.velocity = outcome.velocity;
    controller.player.horizontal_velocity = horizontal_part(outcome.velocity);
    controller.player.grounded = outcome.grounded;
    controller.gait_cycles[0] = controller.gait_cycles[1];
    controller.last_effort = MovementEffort::default();
    controller.jump_buffer = 0.0;
    controller.edge_grace = 0.0;
    controller.reset_jump_hold();
    if let Some(state) = controller.charged.as_mut() {
        *state = Default::default();
    }
}

fn footprint(radius: f32) -> [(f32, f32); 9] {
    let diag = radius * std::f32::consts::FRAC_1_SQRT_2;
    [
        (0.0, 0.0),
        (radius, 0.0),
        (-radius, 0.0),
        (0.0, radius),
        (0.0, -radius),
        (diag, diag),
        (-diag, diag),
        (diag, -diag),
        (-diag, -diag),
    ]
}

fn ice_path_clear(
    from: Vec3,
    to: Vec3,
    cfg: &PlayerConfig,
    water: &WaterField,
    closed: &impl Fn(f32, f32) -> bool,
) -> bool {
    let height = 2.0 * cfg.capsule_center_offset();
    let offsets = footprint(cfg.capsule_radius);
    [from.lerp(to, 0.5), to].into_iter().all(|at| {
        offsets.iter().all(|&(dx, dz)| {
            let sample = |p: Vec3| {
                let (x, z) = (p.x + dx, p.z + dz);
                water.surface_y(x, z).filter(|_| closed(x, z))
            };
            let Some(y) = sample(at) else { return true };
            let intersects = |feet_y: f32, plane: f32| {
                feet_y < plane + PLAYER_CONTROLLER_OFFSET
                    && feet_y + height > plane - PLAYER_CONTROLLER_OFFSET
            };
            // A moving capsule must stay entirely below or above solid ice.
            // If ice formed around the capsule, allow it to move out or down.
            if intersects(at.y, y) {
                return sample(from).is_some_and(|plane| intersects(from.y, plane))
                    && at.y <= from.y;
            }
            // Crossing to the opposite side of the plane is also blocked.
            (from.y > y && at.y > y) || (from.y < y && at.y < y)
        })
    })
}
