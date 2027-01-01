//! Fixed-tick loading of the liquid sheet by live NPC controllers.

use super::{npc_controller, CharacterMoveOutcome, PhysicsWorld, RapierPhysicsWorld, Vec3, WorldSim};
use gwe_physics::{CharacterControllerDesc, CharacterId, CharacterResumeState};
use std::collections::BTreeMap;

pub(super) type IceContact<'a> = dyn FnMut(Vec3, f32, f32) -> bool + Send + 'a;
type WaterSurface<'a> = dyn Fn(f32, f32) -> Option<(f32, bool)> + Sync + 'a;

pub(super) struct Swim<'a> {
    settings: [f32; 3],
    current: Vec3,
    exit: Option<[f32; 2]>,
    surface: &'a WaterSurface<'a>,
}

pub(super) type IceTick<'a> = (usize, &'a mut IceContact<'a>, Option<Swim<'a>>);

const SUPPORT_EPS: f32 = 0.02;
const MAX_SAMPLES: usize = 512;
const EXIT_SCAN_PERIOD: u64 = 12;

#[derive(Clone, Copy)]
struct IceExit {
    start: Vec3,
    lip: Vec3,
    end: Vec3,
    support: f32,
    elapsed: f32,
    duration: f32,
}

impl IceExit {
    fn pose(self, elapsed: f32) -> Vec3 {
        let progress = (elapsed / self.duration).min(1.0);
        let smooth = |t: f32| t * t * (3.0 - 2.0 * t);
        if progress < 0.6 {
            self.start + (self.lip - self.start) * smooth(progress / 0.6)
        } else {
            self.lip + (self.end - self.lip) * smooth((progress - 0.6) / 0.4)
        }
    }
}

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
    swimming: BTreeMap<usize, u32>,
    exiting: BTreeMap<usize, IceExit>,
    samples: Vec<Sample>,
}

impl NpcIce {
    pub(super) fn falling(&self, index: usize) -> bool {
        self.through.contains_key(&index)
    }
}

fn footprint(point: Vec3, radius: f32, water: &WaterSurface<'_>, closed: bool) -> bool {
    let d = radius * std::f32::consts::FRAC_1_SQRT_2;
    [(0., 0.), (radius, 0.), (-radius, 0.), (0., radius), (0., -radius),
        (d, d), (-d, d), (d, -d), (-d, -d)]
        .into_iter().all(|(x, z)| {
            let sample = water(point.x + x, point.z + z);
            if closed {
                sample.is_some_and(|(_, ice)| ice)
            } else {
                !sample.is_some_and(|(_, ice)| ice)
            }
        })
}

fn find_ice_exit(
    physics: &mut RapierPhysicsWorld,
    character: CharacterId,
    body: &CharacterControllerDesc,
    water: &WaterSurface<'_>,
    start: Vec3,
    [duration, reach]: [f32; 2],
) -> Option<IceExit> {
    let radius = body.radius + body.offset;
    if !footprint(start, radius, water, false) {
        return None;
    }
    let rest = body.half_height + radius;
    let samples = ((reach / (radius * 0.25)).ceil() as usize).clamp(1, 64);
    let d = std::f32::consts::FRAC_1_SQRT_2;
    let directions = [(1., 0.), (d, d), (0., 1.), (-d, d), (-1., 0.), (-d, -d), (0., -1.), (d, -d)];
    for i in 1..=samples {
        let distance = reach * i as f32 / samples as f32;
        for (x, z) in directions {
            let mut end = start + Vec3::new(x, 0., z) * distance;
            let Some((support, true)) = water(end.x, end.z) else { continue };
            if !footprint(end, radius, water, true) {
                continue;
            }
            end.y = support + rest + 0.001;
            if !(body.offset..=2. * rest).contains(&(end.y - start.y)) {
                continue;
            }
            let hit = physics.cast_ray_world(end, -Vec3::Y, rest + SUPPORT_EPS);
            if !hit.body.is_some_and(|id| physics.is_liquid_sheet(id))
                || (hit.point.y - support).abs() > SUPPORT_EPS
            {
                continue;
            }
            let lip = Vec3::new(start.x, end.y, start.z);
            let climb = IceExit { start, lip, end, support, elapsed: 0., duration };
            if clear_exit_path(physics, character, body, start, lip, end) {
                return Some(climb);
            }
        }
    }
    None
}

fn clear_exit_path(
    physics: &mut RapierPhysicsWorld,
    character: CharacterId,
    body: &CharacterControllerDesc,
    from: Vec3,
    bend: Vec3,
    to: Vec3,
) -> bool {
    let clear = |physics: &RapierPhysicsWorld, a, b| {
        physics.capsule_sweep(a, b - a, body.half_height, body.radius, Some(character)).is_none()
    };
    (from == bend || physics.with_liquid_passthrough(|p| clear(p, from, bend)))
        && (bend == to || clear(physics, bend, to))
}

fn store_water_move(out: &mut CharacterMoveOutcome, from: Vec3, to: Vec3, grounded: bool, dt: f32) {
    out.position = to;
    out.translation = to - from;
    out.velocity = out.translation / dt;
    out.grounded = grounded;
    out.sliding_down_slope = false;
}

fn step_ice_exit(
    physics: &mut RapierPhysicsWorld,
    out: &mut CharacterMoveOutcome,
    body: &CharacterControllerDesc,
    water: &WaterSurface<'_>,
    contact: &mut IceContact<'_>,
    from: Vec3,
    mut climb: IceExit,
    dt: f32,
) -> Option<Option<IceExit>> {
    let rising = climb.elapsed < climb.duration * 0.6;
    climb.elapsed = (climb.elapsed + dt).min(climb.duration);
    let to = climb.pose(climb.elapsed);
    let bend = if !rising {
        from
    } else if climb.elapsed < climb.duration * 0.6 {
        to
    } else {
        climb.lip
    };
    let radius = body.radius + body.offset;
    let support_unchanged = water(climb.end.x, climb.end.z)
        .is_some_and(|(y, closed)| closed && (y - climb.support).abs() <= 0.001);
    if !support_unchanged || !footprint(climb.end, radius, water, true)
        || (rising && !footprint(climb.start, radius, water, false))
        || !clear_exit_path(physics, out.character, body, from, bend, to)
    {
        return None;
    }
    let grounded = climb.elapsed >= climb.duration;
    if grounded && !contact(Vec3::new(to.x, climb.support, to.z), 0., dt) {
        return None;
    }
    let next = CharacterResumeState::new(to, 0., grounded, grounded.then_some(climb.support));
    physics.set_character_resume_state(out.character, &next).ok()?;
    store_water_move(out, from, to, grounded, dt);
    Some((!grounded).then_some(climb))
}

impl WorldSim {
    pub(super) fn clear_swimmer_air_history(&mut self) {
        for &index in self.npc_ice.swimming.keys() {
            self.agents[index].motion.air_since_tick = None;
        }
    }
    /// One local fixed step. Treat a closed ice surface and liquid as
    /// separate inputs so open-water swimming also works without seasons.
    pub fn tick_with_npc_water(
        &mut self,
        budget: usize,
        settings: [f32; 3],
        contact: &mut (dyn FnMut(Vec3, f32, f32) -> bool + Send),
        surface: &(dyn Fn(f32, f32) -> Option<(f32, bool)> + Sync),
    ) -> super::TickCounters {
        self.tick_with_npc_water_motion(budget, settings, [0.; 2], None, contact, surface)
    }

    /// One local fixed step with horizontal current (m/s) and optional ice
    /// exit settings (duration in seconds and search reach in metres).
    pub fn tick_with_npc_water_motion(
        &mut self,
        budget: usize,
        settings: [f32; 3],
        [current_x, current_z]: [f32; 2],
        exit: Option<[f32; 2]>,
        contact: &mut (dyn FnMut(Vec3, f32, f32) -> bool + Send),
        surface: &(dyn Fn(f32, f32) -> Option<(f32, bool)> + Sync),
    ) -> super::TickCounters {
        let swim = Swim {
            settings,
            current: Vec3::new(current_x, 0., current_z),
            exit: exit.filter(|[duration, reach]| duration.is_finite() && *duration > 0.
                && reach.is_finite() && *reach > 0.),
            surface,
        };
        self.tick_with_ice(Some((budget, contact, Some(swim))))
    }

    pub fn npc_swimming(&self, index: usize) -> bool {
        !self.npc_ice.swimming.is_empty()
            && self.npc_ice.swimming.get(&index).is_some_and(|generation| {
                self.agents.get(index).is_some_and(|a| {
                    a.generation == *generation && !a.removed && a.combat.alive
                })
            })
    }

    pub fn npc_climbing_ice(&self, index: usize) -> bool {
        self.npc_ice.exiting.contains_key(&index) && self.npc_swimming(index)
    }

    pub(super) fn resolve_swimmers(
        &mut self,
        outcomes: &mut [CharacterMoveOutcome],
        swim: Option<Swim<'_>>,
        contact: &mut IceContact<'_>,
    ) {
        let Some(Swim { settings: [depth, max_speed, vertical], current, exit, surface: water }) = swim else {
            self.npc_ice.swimming.clear();
            self.npc_ice.exiting.clear();
            return;
        };
        if self.npc_ice.samples.is_empty() { return; }
        let Some((lo, hi)) = self.physics.liquid_bounds() else { return };
        let _zone = gwe_profiler::zone!("sim/npc_swim");
        let body = npc_controller(Vec3::ZERO);
        let half = body.radius + body.half_height;
        let dt = self.dt;
        for sample in &self.npc_ice.samples {
            let index = sample.index;
            let Some(out) = outcomes.get_mut(index) else { continue };
            let active = self.npc_ice.swimming.remove(&index).is_some();
            let from = sample.before.position;
            let pending = self.npc_ice.exiting.remove(&index);
            if out.error.is_some() {
                continue;
            }
            if let Some(climb) = pending {
                if exit.is_some() {
                    if let Some(climb) = step_ice_exit(
                        &mut self.physics, out, &body, water, contact, from, climb, dt,
                    ) {
                        if let Some(climb) = climb {
                            self.npc_ice.exiting.insert(index, climb);
                            self.npc_ice.swimming.insert(index, self.agents[index].generation);
                        } else {
                            self.npc_ice.through.remove(&index);
                        }
                        continue;
                    }
                }
                // Abort from the last committed climb pose. Never publish a
                // walking result that may have snapped onto unchecked ice.
                let reset = CharacterResumeState::new(from, 0., false, None);
                if self.physics.set_character_resume_state(out.character, &reset).is_ok() {
                    store_water_move(out, from, from, false, dt);
                }
            }
            if from.y > hi.y + half || from.y < lo.y - half
                || from.x < lo.x || from.x > hi.x || from.z < lo.z || from.z > hi.z
                || !sample.through && self.npc_ice.through.len() >= MAX_SAMPLES
            {
                continue;
            }
            let Some((y, false)) = water(from.x, from.z) else { continue };
            let submersion = y + half - from.y;
            if submersion < if active { 0.32 } else { 0.42 } || submersion > half * 2. {
                continue;
            }
            let bed = self.physics.with_liquid_passthrough(|p| p.cast_ray_world(
                Vec3::new(from.x, y + 0.01, from.z), -Vec3::Y, depth.max(1.7) + 0.02,
            ));
            let column = if bed.hit { y - bed.point.y } else { f32::INFINITY };
            if column < depth - if active { 0.06 } else { 0. } || column < submersion - 0.02 {
                continue;
            }
            if active && pending.is_none() && (self.tick + index as u64) % EXIT_SCAN_PERIOD == 0 {
                if let Some(climb) = exit.and_then(|settings| find_ice_exit(
                    &mut self.physics, out.character, &body, water, from, settings,
                )) {
                    self.npc_ice.exiting.insert(index, climb);
                    self.npc_ice.swimming.insert(index, self.agents[index].generation);
                    let reset = CharacterResumeState::new(from, 0., false, None);
                    if self.physics.set_character_resume_state(out.character, &reset).is_ok() {
                        store_water_move(out, from, from, false, dt);
                        continue;
                    }
                    self.npc_ice.exiting.remove(&index);
                }
            }
            // The walking controller can already be embedded in the liquid
            // sheet. Its clipped movement is then zero even in open water.
            // Re-sweep the steering request with the swimmer's filter.
            let displacement = self.requests.get(index)
                .filter(|r| r.character == out.character)
                .map_or(out.position - from, |r| r.desired_velocity * dt);
            let mut dxz = Vec3::new(displacement.x, 0., displacement.z);
            let limit = max_speed * dt;
            if dxz.length_squared() > limit * limit {
                dxz = dxz.normalize_or_zero() * limit;
            }
            dxz += current * dt;
            let desired = y + half - 1.36_f32.min(column - 0.08);
            let dy = (desired - from.y).clamp(-vertical * dt, vertical * dt);
            // The liquid filter only applies to this capsule. Sweep against the
            // bed, spans and other bodies from the actual pre-step position.
            let reset = CharacterResumeState::new(from, 0., false, None);
            if self.physics.set_character_resume_state(out.character, &reset).is_err() {
                continue;
            }
            let mut step = self.physics.swim_translation(out.character, (dxz + Vec3::Y * dy) / dt, dt)
                .unwrap_or(Vec3::ZERO);
            let end = from + step;
            if [(0.,0.), (body.radius,0.), (-body.radius,0.), (0.,body.radius), (0.,-body.radius)]
                .into_iter().any(|(x,z)| water(end.x+x, end.z+z).is_some_and(|(_,ice)| ice))
            {
                step = self.physics.swim_translation(out.character, Vec3::Y * (dy / dt), dt)
                    .unwrap_or(Vec3::ZERO);
            }
            let next = CharacterResumeState::new(from + step, 0., false, None);
            if self.physics.set_character_resume_state(out.character, &next).is_err() {
                continue;
            }
            store_water_move(out, from, next.position, false, dt);
            let generation = self.agents[index].generation;
            self.npc_ice.through.insert(index, generation);
            self.npc_ice.swimming.insert(index, generation);
        }
    }

    pub(super) fn prepare_npc_ice(&mut self, budget: usize) {
        let ice = &mut self.npc_ice;
        ice.samples.clear();
        if budget == 0 || !self.physics.local_ice_ready() || !self.physics.has_liquid_sheet() {
            ice.through.clear();
            ice.swimming.clear();
            ice.exiting.clear();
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
        ice.swimming.retain(|i, gen_id| ice.through.get(i) == Some(gen_id));
        ice.exiting.retain(|i, _| ice.swimming.contains_key(i));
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
            if self.npc_ice.exiting.contains_key(&index) {
                continue;
            }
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
