//! Smooth step-up and step-down for the first-person player capsule.
//!
//! ## Why the Rapier autostep is not used for the player
//!
//! Rapier's `handle_stairs` lifts the capsule by `max_step_height`, probes the
//! landing surface `min_step_width` ahead and then advances the capsule
//! horizontally by at most the remaining movement of the tick
//! (`v * dt` = 0.058 m walking at 60 Hz). The landing probe, however, needs
//! `min_step_width` of at least the capsule radius (0.35 m) to clear the ledge
//! edge. So on every ledge within step height the capsule is lifted in front of
//! the ledge and pulled straight back down on the same tick ("stumble" on every
//! curb), and on a staircase the raised forward probe runs into the next riser
//! or tread and rejects the step, so the stairs are treated as a wall.
//!
//! ## What this module does instead
//!
//! The terrain height profile over the capsule's forward footprint (plus a
//! time look-ahead) is sampled with vertical rays. Step tops are the flat
//! treads behind a riser steeper than any walkable slope; walls and smooth
//! slopes are ignored and left to the capsule controller.
//!
//! * [`step_assist`] runs *before* the controller move. It finds the latest
//!   start of a vertical ramp at `max_rise` per tick that still clears every
//!   step top ahead with the capsule bottom sphere (radius `r`, arc
//!   `h + sqrt(r^2 - d^2) - r` plus the controller clearance). The capsule is
//!   lifted onto that ramp *before* the controller move, so the controller
//!   never meets the riser: the horizontal advance and speed are kept while
//!   the capsule rises onto the curb/stair. The same probe reports how far the
//!   capsule may descend this tick without cutting into a step edge behind it
//!   (rolling off a curb on the bottom-sphere arc), which the controller uses
//!   to rate-limit its single-tick ground snap into a smooth step-down.
//! * [`step_translation`] is the fallback when the controller still blocked
//!   the move (a step that appeared too late or a standing start against the
//!   riser): it advances along the corner arc as far as the remaining lift
//!   budget of the tick allows.

use glam::Vec3;

use crate::player::PlayerPhysics;

/// Spacing of the terrain samples over the capsule's contact zone (m).
const ALONG_SPACING: f32 = 0.03;
/// Spacing of the terrain samples in the look-ahead zone (m).
const LOOKAHEAD_SPACING: f32 = 0.08;
/// Lateral sample lines across the movement direction (m): the capsule bottom
/// sphere is `radius` (0.35 m) wide on each side.
const LATERAL: [f32; 5] = [-0.30, -0.15, 0.0, 0.15, 0.30];
/// Bisection steps used to refine a riser edge (0.03 m / 2^4 ~ 2 mm).
const RISER_REFINE: u32 = 4;
/// Smallest obstacle top above the feet that counts as something to step over (m).
const MIN_STEP_RISE: f32 = 0.02;
/// Tolerance of the step-top height test (m).
const STEP_HEIGHT_EPS: f32 = 0.005;
/// Longest look-ahead planned by [`step_assist`] (ticks).
const MAX_LOOKAHEAD_TICKS: usize = 10;
/// Descent allowance under which the capsule counts as supported by the
/// terrain profile below it (m).
const SUPPORT_EPS: f32 = 0.01;

/// Parameters of one step-assist query.
pub struct StepQuery {
    /// Capsule centre at the queried pose, world space.
    pub center: Vec3,
    /// Horizontal unit direction of the requested movement.
    pub dir: Vec3,
    /// Horizontal advance of this tick (m).
    pub advance: f32,
    /// Horizontal stride the look-ahead plans with (m): the larger of this
    /// tick's advance and the wish-speed advance, so a standing start also
    /// starts lifting in time.
    pub plan_advance: f32,
    /// Capsule half height (cylinder half length, m).
    pub half_height: f32,
    /// Capsule radius (m).
    pub radius: f32,
    /// Feet height at `center` (m).
    pub feet_y: f32,
    /// Maximum ledge height that may be climbed (m).
    pub max_step_height: f32,
    /// Maximum vertical move allowed in this tick (m).
    pub max_rise: f32,
    /// Skin gap the capsule controller keeps to surfaces (m): the assist
    /// targets the same clearance around step edges.
    pub clearance: f32,
}

/// Result of [`step_assist`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StepAssist {
    /// Vertical lift to apply before the controller move (`0..=max_rise`, m).
    pub lift: f32,
    /// How far the capsule may descend in this tick from its current feet
    /// height without cutting into a step edge behind it (m, `>= 0`;
    /// `INFINITY` when unconstrained).
    pub max_drop: f32,
    /// Whether the terrain supports the capsule at its current height (it
    /// rests on or is rolling over a step edge): the controller keeps the
    /// capsule grounded while the assist carries it across the edge.
    pub supported: bool,
    /// Whether a climbable step top is ahead within the look-ahead: the
    /// capsule is being lifted over it and its rise stays within the tick's
    /// vertical budget.
    pub step: bool,
}

/// Vertical terrain probe along the movement line.
struct Probe<'a> {
    physics: &'a mut dyn PlayerPhysics,
    center: Vec3,
    dir: Vec3,
    side: Vec3,
    origin_y: f32,
    drop: f32,
}

impl Probe<'_> {
    /// Height of the highest surface under `(center + dir * u + side * v)`,
    /// `None` when the probe finds nothing within its drop.
    fn height_at(&mut self, u: f32, v: f32) -> Option<f32> {
        let p = self.center + self.dir * u + self.side * v;
        let origin = Vec3::new(p.x, self.origin_y, p.z);
        self.physics.surface_below(origin, self.drop)
    }
}

/// Steepness above which the height step between two samples counts as a
/// riser (step face) and not as a walkable slope: tan(54.5 deg).
const RISER_SLOPE: f32 = 1.4;
/// Steepness below which a step top (tread) counts as flat: tan(17 deg).
const PLATEAU_SLOPE: f32 = 0.3;
/// Extra clearance above the controller skin gap that the lift targets, so
/// the capsule controller does not touch the step edge while the assist
/// carries the capsule over it (keeps its own corner slide out of the rise).
const STEP_CLEARANCE_MARGIN: f32 = 0.012;

/// Sampled terrain profile over the capsule footprint.
struct Profile {
    /// Every sampled surface point `(u, v, h)` (riser/drop edges refined).
    all: Vec<(f32, f32, f32)>,
    /// Points on step tops: flat treads (`PLATEAU_SLOPE`) reached through a
    /// riser (`RISER_SLOPE`). Smooth slopes and walls contribute none.
    tops: Vec<(f32, f32, f32)>,
    /// Terrain within the capsule's own footprint rises above the step limit:
    /// an incline or a wall, not a step to climb.
    too_high: bool,
}

/// Samples the terrain height profile over the capsule footprint along `u`
/// in `[u_min, u_max]`: fine (`ALONG_SPACING`) up to `contact_max`, coarse
/// (`LOOKAHEAD_SPACING`) beyond, on the lateral lines. Riser and drop edges
/// are bisected to ~2 mm; a riser followed by a flat tread marks a step top.
fn sample_profile(
    probe: &mut Probe<'_>,
    q: &StepQuery,
    u_min: f32,
    u_max: f32,
    contact_max: f32,
) -> Profile {
    let feet = q.feet_y;
    let step_lo = feet + MIN_STEP_RISE;
    let step_hi = feet + q.max_step_height + STEP_HEIGHT_EPS;
    let r2 = q.radius * q.radius;
    let mut prof = Profile {
        all: Vec::with_capacity(256),
        tops: Vec::with_capacity(64),
        too_high: false,
    };
    // Refined riser corners per lateral line: `(v, [(u, h)])`.
    let mut lane_edges: Vec<(f32, Vec<(f32, f32)>)> = Vec::new();
    for &v in LATERAL.iter() {
        if v * v >= r2 {
            continue;
        }
        let mut edges: Vec<(f32, f32)> = Vec::new();
        let mut us: Vec<f32> = Vec::new();
        let fine_end = contact_max.min(u_max);
        if u_min < fine_end {
            let n = ((fine_end - u_min) / ALONG_SPACING).ceil().max(1.0) as usize;
            for k in 0..=n {
                us.push((u_min + k as f32 * ALONG_SPACING).min(fine_end));
            }
        }
        if u_max > fine_end {
            let n = ((u_max - fine_end) / LOOKAHEAD_SPACING).ceil().max(1.0) as usize;
            for k in 1..=n {
                us.push((fine_end + k as f32 * LOOKAHEAD_SPACING).min(u_max));
            }
        }
        let mut line: Vec<(f32, f32)> = Vec::with_capacity(us.len());
        for u in us {
            if let Some(h) = probe.height_at(u, v) {
                line.push((u, h));
            }
        }
        prof.all.extend(line.iter().map(|&(u, h)| (u, v, h)));
        // ---- risers, drops and step tops --------------------------------------
        let mut i = 0usize;
        while i + 1 < line.len() {
            let (u0, h0) = line[i];
            let (u1, h1) = line[i + 1];
            let du = (u1 - u0).max(1.0e-4);
            let jump = h1 - h0;
            if jump.abs() <= du * RISER_SLOPE {
                i += 1;
                continue;
            }
            let mid_h = 0.5 * (h0 + h1);
            let (mut lo, mut hi) = (u0, u1);
            for _ in 0..RISER_REFINE {
                let mid = 0.5 * (lo + hi);
                match probe.height_at(mid, v) {
                    Some(h) if h > mid_h => hi = mid,
                    _ => lo = mid,
                }
            }
            if jump > 0.0 {
                // Riser: the raised surface starts at the refined edge `lo`.
                prof.all.push((lo, v, h1));
                // A step top is a flat tread behind the riser; a continuing
                // incline (ramp) is not a step and is left to the controller.
                let mut j = i + 1;
                while j + 1 < line.len() {
                    let (ua, ha) = line[j];
                    let (ub, hb) = line[j + 1];
                    if (hb - ha).abs() <= (ub - ua).max(1.0e-4) * PLATEAU_SLOPE {
                        j += 1;
                    } else {
                        break;
                    }
                }
                if j > i + 1 {
                    edges.push((lo, h1));
                    for &(uk, hk) in &line[(i + 1)..=j] {
                        if hk > step_lo && hk <= step_hi {
                            prof.tops.push((uk, v, hk));
                        }
                    }
                    if h1 > step_lo && h1 <= step_hi {
                        prof.tops.push((lo, v, h1));
                    }
                    i = j;
                    continue;
                }
            } else {
                // Drop: the raised surface extends until the refined edge `hi`.
                prof.all.push((hi, v, h0));
            }
            i += 1;
        }
        lane_edges.push((v, edges));
    }
    // ---- densify obliquely crossed step edges --------------------------------
    // The lateral lines are 0.15 m apart: a curb edge that is not aligned with
    // them is only sampled where each line crosses it, which understates how
    // close the step top is to a diagonally moving capsule. Interpolate the
    // refined corner between adjacent lines that found the same riser height.
    for w in lane_edges.windows(2) {
        let (va, ea) = &w[0];
        let (vb, eb) = &w[1];
        for &(ua, ha) in ea {
            let mut best: Option<(f32, f32, f32)> = None;
            for &(ub, hb) in eb {
                let dh = (hb - ha).abs();
                if dh <= 0.08 {
                    let d = dh + 0.25 * (ub - ua).abs();
                    if best.map_or(true, |(bd, _, _)| d < bd) {
                        best = Some((d, ub, hb));
                    }
                }
            }
            if let Some((_, ub, hb)) = best {
                for t in [0.25f32, 0.5, 0.75] {
                    let u = ua + (ub - ua) * t;
                    let h = ha + (hb - ha) * t;
                    let v = va + (vb - va) * t;
                    if h > step_lo && h <= step_hi {
                        prof.tops.push((u, v, h));
                        prof.all.push((u, v, h));
                    }
                }
            }
        }
    }
    prof.too_high = prof
        .all
        .iter()
        .any(|&(u, _, h)| u <= q.radius + 0.02 && h > step_hi);
    prof
}

/// Feet height required at the capsule position `s` further along `dir` for
/// the bottom sphere (radius `r`) not to overlap the sampled terrain points.
/// `NEG_INFINITY` when no sampled point is within the sphere footprint.
fn need_at(points: &[(f32, f32, f32)], s: f32, r: f32) -> f32 {
    let r2 = r * r;
    let mut need = f32::NEG_INFINITY;
    for &(u, v, h) in points {
        let du = u - s;
        let d2 = du * du + v * v;
        if d2 < r2 {
            let c = h + (r2 - d2).sqrt() - r;
            if c > need {
                need = c;
            }
        }
    }
    need
}

/// Plans the step assist of one tick from a terrain profile probe.
///
/// * `lift` is the latest-start vertical ramp that still clears every step
///   top ahead within the look-ahead: the capsule rises at most `max_rise` per
///   tick and reaches the step height (plus clearance) before its bottom
///   sphere would touch the riser, so the controller move is not blocked and
///   the horizontal speed is kept. The ramp starts only when it becomes
///   necessary, so a player slowing down or turning away stops lifting.
/// * `max_drop` is how far the capsule may descend this tick without cutting
///   into a step edge behind it (rolling off a curb on the bottom-sphere arc).
///
/// Obstacles taller than `max_step_height` (walls, crates) and smooth slopes
/// are not step tops: they are left to the capsule controller.
pub fn step_assist(physics: &mut dyn PlayerPhysics, q: &StepQuery) -> Option<StepAssist> {
    let _z = gwe_profiler::zone!("player/step_assist");
    let r = q.radius;
    let rose = q.max_rise;
    if r <= 0.0 || q.dir.length_squared() < 1.0e-8 || q.advance <= 0.0 || rose <= 0.0 {
        return None;
    }
    let plan = q.plan_advance.max(q.advance);
    let ticks = ((q.max_step_height / rose).ceil() as usize + 1).clamp(2, MAX_LOOKAHEAD_TICKS);
    let look = ticks as f32 * plan;
    let reach = look + r;
    let contact = r + q.advance;
    let origin_y = q.center.y + q.half_height + q.max_step_height + 0.05;
    // Probe well below the feet: mid-climb the capsule floats above the floor.
    let drop = (origin_y - q.feet_y).max(0.1) + 1.0;
    let side = Vec3::new(-q.dir.z, 0.0, q.dir.x);
    let mut probe = Probe {
        physics,
        center: q.center,
        dir: q.dir,
        side,
        origin_y,
        drop,
    };
    let prof = sample_profile(&mut probe, q, -r, reach, contact);
    if prof.all.is_empty() {
        return None;
    }
    let feet = q.feet_y;
    let step_hi = feet + q.max_step_height + STEP_HEIGHT_EPS;
    let clearance = q.clearance + STEP_CLEARANCE_MARGIN;
    // ---- latest-start lift ---------------------------------------------------
    let step = !prof.tops.is_empty() && !prof.too_high;
    let mut lift = 0.0f32;
    if step {
        let mut deficit = 0.0f32;
        for k in 0..ticks {
            let s = (k + 1) as f32 * plan;
            let need = need_at(&prof.tops, s, r);
            if need.is_finite() {
                let reachable = feet + k as f32 * rose;
                deficit = deficit.max(need + clearance - reachable);
            }
        }
        lift = deficit.clamp(0.0, rose);
        if lift > 1.0e-3 {
            let head = q.center + Vec3::new(0.0, q.half_height + r, 0.0);
            if probe.physics.obstacle_above(head, lift + 0.03).is_some() {
                lift = 0.0;
            }
        }
    }
    // ---- descent allowance -----------------------------------------------------
    let near: Vec<(f32, f32, f32)> = prof
        .all
        .into_iter()
        .filter(|&(_, _, h)| h <= step_hi)
        .collect();
    let need_next = need_at(&near, q.advance, r);
    let max_drop = if need_next.is_finite() {
        // Descent keeps the same step clearance as the lift, so the capsule
        // rolls off an edge along the corner arc without dipping into it (the
        // remaining gap to the resting skin offset closes when it stops).
        (feet - (need_next + clearance)).max(0.0)
    } else {
        f32::INFINITY
    };
    let supported = max_drop <= SUPPORT_EPS;
    if lift <= 1.0e-3 && !supported && max_drop.is_infinite() && !step {
        return None;
    }
    Some(StepAssist {
        lift,
        max_drop,
        supported,
        step,
    })
}

/// Computes the vertical + horizontal translation that carries the capsule
/// over a low step when the capsule controller blocked the move.
///
/// Returns `None` when the obstacle is higher than `max_step_height` (a wall
/// or crate), when there is no step top to climb, when there is no headroom
/// above the capsule, or when the physics backend has no ray probes.
pub fn step_translation(physics: &mut dyn PlayerPhysics, q: &StepQuery) -> Option<Vec3> {
    let _z = gwe_profiler::zone!("player/step");
    let r = q.radius;
    if r <= 0.0 || q.dir.length_squared() < 1.0e-8 || q.advance <= 0.0 {
        return None;
    }
    let remaining = q.advance;
    let contact = r + remaining;
    let origin_y = q.center.y + q.half_height + q.max_step_height + 0.05;
    let drop = (origin_y - q.feet_y).max(0.1) + 1.0;
    let side = Vec3::new(-q.dir.z, 0.0, q.dir.x);
    let mut probe = Probe {
        physics,
        center: q.center,
        dir: q.dir,
        side,
        origin_y,
        drop,
    };
    let prof = sample_profile(&mut probe, q, 0.0, contact, contact);
    if prof.all.is_empty() || prof.too_high {
        return None;
    }
    let cands: Vec<(f32, f32, f32)> = prof
        .tops
        .into_iter()
        .filter(|&(u, _, _)| u >= -0.01)
        .collect();
    if cands.is_empty() {
        return None;
    }
    let feet = q.feet_y;
    let clearance = q.clearance + STEP_CLEARANCE_MARGIN;
    let lift_for = |a: f32| -> f32 {
        let need = need_at(&cands, a, r);
        if need.is_finite() {
            (need + clearance - feet).max(0.0)
        } else {
            0.0
        }
    };
    let full = lift_for(remaining);
    let (advance, lift) = if full <= q.max_rise {
        (remaining, full)
    } else {
        if q.max_rise <= 1.0e-5 {
            // No lift budget left this tick and the full advance needs lift.
            return None;
        }
        // Cap the lift per tick: the advance shrinks to what the lift budget
        // allows, so the capsule creeps onto the step instead of popping up
        // onto it in a single frame.
        let (mut lo, mut hi) = (0.0f32, remaining);
        for _ in 0..10 {
            let mid = 0.5 * (lo + hi);
            if lift_for(mid) <= q.max_rise {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        (lo, lift_for(lo).min(q.max_rise))
    };
    if lift <= 1.0e-3 && advance <= 1.0e-3 {
        return None;
    }
    let head = q.center + Vec3::new(0.0, q.half_height + r, 0.0);
    if probe.physics.obstacle_above(head, lift + 0.03).is_some() {
        return None;
    }
    Some(q.dir * advance + Vec3::new(0.0, lift, 0.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::{
        player_character_desc, MoveOutcome, PlayerConfig, PlayerController, PlayerInput,
        RapierPlayerPhysics, PLAYER_CONTROLLER_OFFSET,
    };
    use gwe_physics::{BodyDesc, CharacterId, ColliderShape, PhysicsWorld, Vec3 as PVec3};
    use gwe_physics_rapier::RapierPhysicsWorld;

    const DT: f32 = 1.0 / 60.0;

    fn approx(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() <= eps
    }

    /// Flat ground made of 2 m quads (not two 100 m triangles): keeps the
    /// trimesh triangle size comparable to real level `level.cform` geometry so
    /// GJK/shape-cast precision on the tests matches the game.
    fn flat_ground_shape() -> ColliderShape {
        let mut verts = Vec::new();
        let mut idx = Vec::new();
        let nx = 20;
        let nz = 8;
        for ix in 0..=nx {
            for iz in 0..=nz {
                verts.push(PVec3::new(
                    -8.0 + ix as f32 * 2.0,
                    0.0,
                    -8.0 + iz as f32 * 2.0,
                ));
            }
        }
        let at = |ix: usize, iz: usize| (ix * (nz + 1) + iz) as u32;
        for ix in 0..nx {
            for iz in 0..nz {
                let (a, b, c, d) = (
                    at(ix, iz),
                    at(ix + 1, iz),
                    at(ix, iz + 1),
                    at(ix + 1, iz + 1),
                );
                // Winding: counter-clockwise seen from above (+Y normal).
                idx.push([a, c, b]);
                idx.push([b, c, d]);
            }
        }
        ColliderShape::trimesh(verts, idx)
    }

    fn world_with_ground() -> RapierPhysicsWorld {
        let cfg = PlayerConfig::default();
        let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
        world
            .add_body(&BodyDesc::static_body(flat_ground_shape()).with_material(0.9, 0.0))
            .unwrap();
        world.step(DT);
        world
    }

    /// Extrudes a 2D `(x, y)` profile along `z` into a static trimesh strip
    /// (`z` in `[-half_len, half_len]`), the same way `level.cform`
    /// stairs/curbs are just triangles of one static mesh.
    fn profile_shape_half(profile: &[(f32, f32)], half_len: f32) -> ColliderShape {
        let mut verts = Vec::new();
        let mut idx = Vec::new();
        for w in profile.windows(2) {
            let (ax, ay) = w[0];
            let (bx, by) = w[1];
            let base = verts.len() as u32;
            verts.push(PVec3::new(ax, ay, -half_len));
            verts.push(PVec3::new(bx, by, -half_len));
            verts.push(PVec3::new(ax, ay, half_len));
            verts.push(PVec3::new(bx, by, half_len));
            idx.push([base, base + 2, base + 1]);
            idx.push([base + 1, base + 2, base + 3]);
        }
        ColliderShape::trimesh(verts, idx)
    }

    fn add_profile_ex(world: &mut RapierPhysicsWorld, profile: &[(f32, f32)], half_len: f32) {
        world
            .add_body(
                &BodyDesc::static_body(profile_shape_half(profile, half_len))
                    .with_material(0.9, 0.0),
            )
            .unwrap();
        world.step(DT);
    }

    fn add_profile(world: &mut RapierPhysicsWorld, profile: &[(f32, f32)]) {
        add_profile_ex(world, profile, 6.0);
    }

    fn player_at(world: &mut RapierPhysicsWorld, spawn_x: f32) -> (PlayerController, CharacterId) {
        let cfg = PlayerConfig::default();
        player_at_pos(world, &cfg, Vec3::new(spawn_x, 0.0, 0.0), cfg.start_yaw)
    }

    /// Creates the player capsule with feet at `feet` (spawned 3 cm above it)
    /// looking along `yaw`.
    fn player_at_pos(
        world: &mut RapierPhysicsWorld,
        cfg: &PlayerConfig,
        feet: Vec3,
        yaw: f32,
    ) -> (PlayerController, CharacterId) {
        let offset = cfg.capsule_center_offset();
        let spawn_feet = feet + Vec3::new(0.0, 0.03, 0.0);
        let center = spawn_feet + Vec3::new(0.0, offset, 0.0);
        let desc = player_character_desc(cfg, PVec3::new(center.x, center.y, center.z));
        let character = world.create_character(&desc).unwrap();
        world.step(DT);
        let mut ctrl = PlayerController::new(spawn_feet, *cfg);
        ctrl.player.yaw = yaw;
        (ctrl, character)
    }

    /// Tuning for a gait speed: walk uses `walk_speed`, the faster gaits set
    /// `run_speed` (Shift held).
    fn gait_cfg(mm_per_sec: f32) -> PlayerConfig {
        let mut cfg = PlayerConfig::default();
        if (mm_per_sec - cfg.walk_speed).abs() > 1.0e-3 {
            cfg.run_speed = mm_per_sec;
        }
        cfg
    }

    fn tick(
        ctrl: &mut PlayerController,
        world: &mut RapierPhysicsWorld,
        ch: CharacterId,
        input: &PlayerInput,
    ) -> MoveOutcome {
        let outcome = {
            let mut back = RapierPlayerPhysics {
                world: &mut *world,
                character: ch,
            };
            ctrl.apply(input, DT, &mut back).unwrap()
        };
        world.step(DT);
        outcome
    }

    fn settle(ctrl: &mut PlayerController, world: &mut RapierPhysicsWorld, ch: CharacterId) {
        for _ in 0..30 {
            tick(ctrl, world, ch, &PlayerInput::default());
        }
        assert!(ctrl.player.grounded, "capsule must settle on the floor");
    }

    fn right(run: bool) -> PlayerInput {
        PlayerInput {
            strafe: 1.0,
            run,
            ..Default::default()
        }
    }

    fn left(run: bool) -> PlayerInput {
        PlayerInput {
            strafe: -1.0,
            run,
            ..Default::default()
        }
    }

    /// Curb profile: a `height` riser standing on the flat ground at `face_x`
    /// with a long top so the player stays on it for the whole run. It starts
    /// at the face (not on the floor) so it does not duplicate the flat ground
    /// triangles coplanarly.
    fn curb_profile(face_x: f32, height: f32) -> Vec<(f32, f32)> {
        vec![(face_x, 0.0), (face_x, height), (24.0, height)]
    }

    /// Staircase profile: `steps` steps of `height` and `tread` starting at
    /// `x = 0` (climbing toward +X), then a landing. Stands on the flat ground
    /// (no duplicated floor triangles).
    fn stairs_profile(height: f32, tread: f32, steps: usize) -> Vec<(f32, f32)> {
        let mut p = vec![(0.0, 0.0)];
        for k in 0..steps {
            let x = k as f32 * tread;
            p.push((x, (k + 1) as f32 * height));
            p.push(((k + 1) as f32 * tread, (k + 1) as f32 * height));
        }
        p.push((steps as f32 * tread + 12.0, steps as f32 * height));
        p
    }

    /// One run result of [`run_straight`].
    struct RunResult {
        dx: f32,
        end: Vec3,
        max_up: f32,
        max_down: f32,
        reversals: u32,
        grounded: bool,
        trace: Vec<(f32, f32)>,
    }

    /// Runs `ticks` of `input` from `spawn_x`, recording the feet height per
    /// tick (`trace` of `(x, y)`).
    fn run_straight(
        profile: Option<&[(f32, f32)]>,
        spawn_x: f32,
        input: PlayerInput,
        ticks: usize,
    ) -> RunResult {
        let mut world = world_with_ground();
        if let Some(p) = profile {
            add_profile(&mut world, p);
        }
        let (mut ctrl, ch) = player_at(&mut world, spawn_x);
        settle(&mut ctrl, &mut world, ch);
        let start = ctrl.player.position;
        let mut prev_y = start.y;
        let mut max_up = 0.0f32;
        let mut max_down = 0.0f32;
        let mut reversals = 0u32;
        let mut prev_dir = 0i32;
        let mut rose = false;
        let mut trace = Vec::with_capacity(ticks);
        for _ in 0..ticks {
            tick(&mut ctrl, &mut world, ch, &input);
            let y = ctrl.player.position.y;
            let dy = y - prev_y;
            prev_y = y;
            max_up = max_up.max(dy);
            max_down = max_down.max(-dy);
            // A "reversal" is a real vertical direction change (> 5 mm) after
            // the climb has started: the stumble signature of a per-curb
            // up-down bounce.
            if dy > 0.005 {
                rose = true;
                if prev_dir < 0 {
                    reversals += 1;
                }
                prev_dir = 1;
            } else if dy < -0.005 && rose {
                if prev_dir > 0 {
                    reversals += 1;
                }
                prev_dir = -1;
            }
            trace.push((ctrl.player.position.x, y));
        }
        RunResult {
            dx: ctrl.player.position.x - start.x,
            end: ctrl.player.position,
            max_up,
            max_down,
            reversals,
            grounded: ctrl.player.grounded,
            trace,
        }
    }

    #[test]
    fn curbs_up_to_step_height_are_climbed_without_speed_loss_or_bob() {
        for run in [false, true] {
            let speed = if run { 5.5 } else { 3.5 };
            let ticks = 150; // 2.5 s
            let base = run_straight(None, 0.0, right(run), ticks);
            for h in [0.10f32, 0.15, 0.20, 0.25, 0.30, 0.35] {
                let profile = curb_profile(4.0, h);
                let r = run_straight(Some(&profile), 0.0, right(run), ticks);
                let ratio = r.dx / base.dx;
                println!(
                    "curb h={h:.2} run={run} speed={speed} m/s: dx={:.2} m vs {:.2} m ({:.1} %) max_up={:.3} max_down={:.3} reversals={} feet={:.3} grounded={}",
                    r.dx, base.dx, 100.0 * ratio, r.max_up, r.max_down, r.reversals, r.end.y, r.grounded
                );
                assert!(
                    ratio >= 0.98,
                    "curb h={h:.2} run={run}: lost {:.1} % of the distance ({:.2} vs {:.2} m)",
                    100.0 * (1.0 - ratio),
                    r.dx,
                    base.dx
                );
                assert!(
                    approx(r.end.y, h + PLAYER_CONTROLLER_OFFSET, 0.05),
                    "curb h={h:.2} run={run}: feet at {:.3} m, expected on top at {:.3}",
                    r.end.y,
                    h + PLAYER_CONTROLLER_OFFSET
                );
                assert!(
                    r.end.x > 4.5,
                    "curb h={h:.2}: did not get past the curb (x {:.2})",
                    r.end.x
                );
                assert!(r.grounded, "curb h={h:.2}: not grounded on top");
                // No 60 Hz up/down jitter: the per-tick lift stays within the
                // step rise budget and the vertical motion never bounces.
                assert!(
                    r.max_up <= 0.06,
                    "curb h={h:.2} run={run}: per-tick lift {:.3} m is a pop, not a smooth step",
                    r.max_up
                );
                assert!(
                    r.max_down <= 0.032,
                    "curb h={h:.2} run={run}: per-tick drop {:.3} m (snap yank)",
                    r.max_down
                );
                let dips: Vec<(usize, f32, f32)> = r
                    .trace
                    .windows(2)
                    .enumerate()
                    .filter(|(_, w)| w[1].1 < w[0].1 - 0.005)
                    .map(|(i, w)| (i + 1, w[1].0, w[1].1 - w[0].1))
                    .collect();
                assert!(
                    r.reversals <= 1,
                    "curb h={h:.2} run={run}: vertical motion reversed {} times (stumble); dips {:?}",
                    r.reversals,
                    dips
                );
            }
        }
    }

    #[test]
    fn stairs_are_climbed_and_descended_at_walk_and_run() {
        // h = riser height, tread = tread depth, 8 steps then a landing.
        let cases = [
            (0.15f32, 0.30f32),
            (0.18, 0.28),
            (0.20, 0.30), // wide tread
            (0.20, 0.25), // narrow tread
            (0.25, 0.25), // steepest: 45 deg
        ];
        let steps = 8usize;
        for (h, tread) in cases {
            for run in [false, true] {
                let profile = stairs_profile(h, tread, steps);
                let top_h = steps as f32 * h;
                let top_x = steps as f32 * tread;
                // --- climb -----------------------------------------------------
                let mut world = world_with_ground();
                add_profile(&mut world, &profile);
                let (mut ctrl, ch) = player_at(&mut world, -1.5);
                settle(&mut ctrl, &mut world, ch);
                let start = ctrl.player.position;
                let mut prev_y = start.y;
                let mut max_up = 0.0f32;
                let mut max_up_at = Vec3::ZERO;
                let mut max_down = 0.0f32;
                let mut reached_top = None;
                for i in 0..360 {
                    tick(&mut ctrl, &mut world, ch, &right(run));
                    let y = ctrl.player.position.y;
                    if y - prev_y > max_up {
                        max_up = y - prev_y;
                        max_up_at = ctrl.player.position;
                    }
                    max_down = max_down.max(prev_y - y);
                    prev_y = y;
                    if ctrl.player.grounded
                        && approx(y, top_h + 0.02, 0.04)
                        && ctrl.player.position.x > top_x + 0.3
                    {
                        reached_top = Some(i);
                        break;
                    }
                }
                let end = ctrl.player.position;
                let reached = reached_top.unwrap_or_else(|| {
                    panic!("stair h={h:.2} tread={tread:.2} run={run}: did not reach the top (end {end:?}, top y {top_h:.2})")
                });
                assert!(
                    end.x > top_x + 0.3,
                    "stair h={h:.2} tread={tread:.2} run={run}: stopped at x={:.2} (top starts at {top_x:.2})",
                    end.x
                );
                assert!(
                    approx(end.y, top_h + 0.02, 0.05),
                    "stair h={h:.2} tread={tread:.2} run={run}: feet {:.3} at top (expected {:.3})",
                    end.y,
                    top_h + 0.02
                );
                assert!(ctrl.player.grounded);
                assert!(
                    max_up <= 0.06,
                    "stair h={h:.2} tread={tread:.2} run={run}: per-tick lift {max_up:.3} m at {max_up_at:?}"
                );
                // --- descend ---------------------------------------------------
                let mut descend_ticks = None;
                for i in 0..360 {
                    tick(&mut ctrl, &mut world, ch, &left(run));
                    if descend_ticks.is_none()
                        && ctrl.player.grounded
                        && approx(ctrl.player.position.y, 0.02, 0.03)
                        && ctrl.player.position.x < -0.3
                    {
                        descend_ticks = Some(i);
                        break;
                    }
                }
                let down = descend_ticks.unwrap_or_else(|| {
                    panic!(
                        "stair h={h:.2} tread={tread:.2} run={run}: stuck on the way down (end {:?})",
                        ctrl.player.position
                    )
                });
                assert!(
                    ctrl.player.grounded && approx(ctrl.player.position.y, 0.02, 0.04),
                    "stair h={h:.2} tread={tread:.2} run={run}: feet {:.3} after descending",
                    ctrl.player.position.y
                );
                println!(
                    "stair h={h:.2} tread={tread:.2} run={run}: top at tick {reached}, down at tick {down}, max_up={max_up:.3} max_down={max_down:.3} m/tick"
                );
            }
        }
    }

    /// Per-tick vertical motion statistics (the stumble detector): per-tick
    /// rise/drop and the number of vertical direction reversals (> 5 mm).
    struct Vertical {
        prev_y: f32,
        rose: bool,
        prev_dir: i32,
        max_up: f32,
        max_down: f32,
        reversals: u32,
    }

    impl Vertical {
        fn new(y: f32) -> Self {
            Self {
                prev_y: y,
                rose: false,
                prev_dir: 0,
                max_up: 0.0,
                max_down: 0.0,
                reversals: 0,
            }
        }

        fn push(&mut self, y: f32) {
            let dy = y - self.prev_y;
            self.prev_y = y;
            self.max_up = self.max_up.max(dy);
            self.max_down = self.max_down.max(-dy);
            if dy > 0.005 {
                self.rose = true;
                if self.prev_dir < 0 {
                    self.reversals += 1;
                }
                self.prev_dir = 1;
            } else if dy < -0.005 && self.rose {
                if self.prev_dir > 0 {
                    self.reversals += 1;
                }
                self.prev_dir = -1;
            }
        }
    }

    /// Result of one [`run_path`].
    struct PathRun {
        end: Vec3,
        /// Horizontal distance travelled from the settled start (m).
        dist: f32,
        vertical: Vertical,
        grounded_frac: f32,
    }

    /// Runs `ticks` of `input` from the `spawn` feet position (spawned 3 cm
    /// above it and settled first) looking along `yaw`, on the flat floor and
    /// an optional extruded `profile` strip (`(profile, half_len)`).
    fn run_path(
        cfg: PlayerConfig,
        profile: Option<(&[(f32, f32)], f32)>,
        spawn: Vec3,
        yaw: f32,
        input: PlayerInput,
        ticks: usize,
    ) -> PathRun {
        let mut world = world_with_ground();
        if let Some((p, half_len)) = profile {
            add_profile_ex(&mut world, p, half_len);
        }
        let (mut ctrl, ch) = player_at_pos(&mut world, &cfg, spawn, yaw);
        settle(&mut ctrl, &mut world, ch);
        let start = ctrl.player.position;
        let mut vertical = Vertical::new(start.y);
        let mut grounded = 0usize;
        for _ in 0..ticks {
            tick(&mut ctrl, &mut world, ch, &input);
            vertical.push(ctrl.player.position.y);
            if ctrl.player.grounded {
                grounded += 1;
            }
        }
        let end = ctrl.player.position;
        let d = end - start;
        PathRun {
            end,
            dist: (d.x * d.x + d.z * d.z).sqrt(),
            vertical,
            grounded_frac: grounded as f32 / ticks.max(1) as f32,
        }
    }

    /// Curb (face at `FACE` on the flat floor) crossed at every gait and
    /// approach angle: the horizontal distance stays (almost) unobstructed
    /// and the vertical motion stays smooth (no speed dips, no bounces).
    #[test]
    fn curbs_are_crossed_smoothly_at_every_gait_and_angle() {
        const FACE: f32 = 3.0;
        let offset = PLAYER_CONTROLLER_OFFSET;
        let gaits = [
            ("walk", 3.5f32, false),
            ("run", 6.65, true),
            ("sprint", 7.7, true),
        ];
        // Degrees off the curb normal: straight, and 30/45/60 deg oblique.
        let angles = [0.0f32, 30.0, 45.0, 60.0];
        let heights = [0.08f32, 0.10, 0.15, 0.20, 0.25, 0.30, 0.35];
        for (gait, speed, run) in gaits {
            let cfg = gait_cfg(speed);
            let input = PlayerInput {
                forward: 1.0,
                run,
                ..Default::default()
            };
            for angle in angles {
                // Direction (cos angle, 0, -sin angle): forward of yaw = angle - 90 deg.
                let yaw = angle.to_radians() - std::f32::consts::FRAC_PI_2;
                let cross = FACE / angle.to_radians().cos();
                let ramp = speed * speed / (2.0 * cfg.ground_accel);
                let ticks = (((cross + 1.6 + ramp) / speed) * 60.0).ceil() as usize + 6;
                let spawn = Vec3::new(0.0, 0.0, 4.0);
                let base = run_path(cfg, None, spawn, yaw, input, ticks);
                for h in heights {
                    let profile = curb_profile(FACE, h);
                    let r = run_path(cfg, Some((&profile, 8.0)), spawn, yaw, input, ticks);
                    let ratio = r.dist / base.dist.max(1.0e-6);
                    println!(
                        "curb {gait} {speed:.2} m/s angle={angle:.0} h={h:.2}: {:.3}/{:.3} m ({:.1} %) max_up={:.3} max_down={:.3} rev={} feet={:.3} grounded={:.0} %",
                        r.dist,
                        base.dist,
                        100.0 * ratio,
                        r.vertical.max_up,
                        r.vertical.max_down,
                        r.vertical.reversals,
                        r.end.y,
                        100.0 * r.grounded_frac
                    );
                    assert!(
                        ratio >= 0.98,
                        "{gait} angle={angle} h={h:.2}: lost {:.1} % of the distance ({:.3} vs {:.3} m)",
                        100.0 * (1.0 - ratio),
                        r.dist,
                        base.dist
                    );
                    assert!(
                        r.vertical.max_up <= 0.06,
                        "{gait} angle={angle} h={h:.2}: per-tick lift {:.3} m",
                        r.vertical.max_up
                    );
                    assert!(
                        r.vertical.max_down <= 0.06,
                        "{gait} angle={angle} h={h:.2}: per-tick drop {:.3} m",
                        r.vertical.max_down
                    );
                    assert!(
                        r.vertical.reversals <= 1,
                        "{gait} angle={angle} h={h:.2}: vertical motion reversed {} times",
                        r.vertical.reversals
                    );
                    assert!(
                        approx(r.end.y, h + offset, 0.04),
                        "{gait} angle={angle} h={h:.2}: feet at {:.3} m, expected on top at {:.3} m",
                        r.end.y,
                        h + offset
                    );
                    assert!(
                        r.end.x > FACE + 0.05,
                        "{gait} angle={angle} h={h:.2}: did not cross the curb (x {:.2})",
                        r.end.x
                    );
                    assert!(r.grounded_frac >= 0.99, "{gait} angle={angle} h={h:.2}: grounded only {:.0} %", 100.0 * r.grounded_frac);
                }
            }
        }
    }

    /// Walks 3 m along a narrow curb strip (0.2 m wide, 0.18 m high), straight
    /// and with a slight left/right view turn, then steps off the side.
    #[test]
    fn walks_along_a_narrow_curb_and_steps_off_smoothly() {
        let offset = PLAYER_CONTROLLER_OFFSET;
        let (w, h) = (0.20f32, 0.18f32);
        // Strip: riser at x = 0, flat top x in [0, w] at height h.
        let profile = [(0.0f32, 0.0f32), (0.0, h), (w, h), (w, 0.0)];
        for (gait, speed, run) in [("walk", 3.5f32, false), ("run", 6.65, true)] {
            for (label, wobble_deg) in [("straight", 0.0f32), ("turn +/-2 deg", 2.0f32)] {
                let cfg = gait_cfg(speed);
                let mut world = world_with_ground();
                add_profile_ex(&mut world, &profile, 8.0);
                let yaw0 = 0.0f32;
                let (mut ctrl, ch) =
                    player_at_pos(&mut world, &cfg, Vec3::new(w * 0.5, h, 4.0), yaw0);
                settle(&mut ctrl, &mut world, ch);
                let start = ctrl.player.position;
                assert!(
                    approx(start.y, h + offset, 0.03),
                    "{gait}/{label}: not standing on the curb top after settle: feet {:.3}",
                    start.y
                );
                let ramp = speed * speed / (2.0 * cfg.ground_accel);
                let ticks = (((3.0 + ramp) / speed) * 60.0).ceil() as usize + 4;
                let input = PlayerInput {
                    forward: 1.0,
                    run,
                    ..Default::default()
                };
                let mut vertical = Vertical::new(start.y);
                let mut on_top = 0usize;
                for i in 0..ticks {
                    if wobble_deg > 0.0 {
                        ctrl.player.yaw = yaw0
                            + wobble_deg.to_radians()
                                * (i as f32 * std::f32::consts::TAU / 36.0).sin();
                    }
                    tick(&mut ctrl, &mut world, ch, &input);
                    let pos = ctrl.player.position;
                    vertical.push(pos.y);
                    if ctrl.player.grounded && (pos.y - (h + offset)).abs() <= 0.03 {
                        on_top += 1;
                    }
                }
                let end = ctrl.player.position;
                let on_top_frac = on_top as f32 / ticks as f32;
                println!(
                    "along-curb {gait} {label}: on_top {:.1} % ({on_top}/{ticks}) z {:.2}->{:.2} max_up={:.3} max_down={:.3} rev={} feet={:.3} grounded={}",
                    100.0 * on_top_frac,
                    start.z,
                    end.z,
                    vertical.max_up,
                    vertical.max_down,
                    vertical.reversals,
                    end.y,
                    ctrl.player.grounded
                );
                assert!(
                    on_top_frac >= 0.95,
                    "{gait}/{label}: on the curb top only {:.1} % of the ticks (end {end:?})",
                    100.0 * on_top_frac
                );
                assert!(
                    ctrl.player.grounded && approx(end.y, h + offset, 0.03),
                    "{gait}/{label}: not on the curb top at the end: feet {:.3} grounded {}",
                    end.y,
                    ctrl.player.grounded
                );
                assert!(
                    start.z - end.z >= 2.8,
                    "{gait}/{label}: only walked {:.2} m along the curb",
                    start.z - end.z
                );
                assert!(
                    vertical.max_up <= 0.06 && vertical.max_down <= 0.06,
                    "{gait}/{label}: vertical step up {:.3} / down {:.3} m per tick",
                    vertical.max_up,
                    vertical.max_down
                );
                assert!(
                    vertical.reversals <= 1,
                    "{gait}/{label}: vertical motion reversed {} times on top",
                    vertical.reversals
                );
                // ---- step off the side (+X) -----------------------------------
                ctrl.player.yaw = 0.0;
                let off = PlayerInput {
                    strafe: 1.0,
                    run,
                    ..Default::default()
                };
                let mut off_v = Vertical::new(end.y);
                let off_ticks = 45;
                for _ in 0..off_ticks {
                    tick(&mut ctrl, &mut world, ch, &off);
                    off_v.push(ctrl.player.position.y);
                }
                let off_end = ctrl.player.position;
                println!(
                    "step-off {gait} {label}: x {:.2}->{:.2} feet={:.3} max_up={:.3} max_down={:.3} rev={} grounded={}",
                    end.x,
                    off_end.x,
                    off_end.y,
                    off_v.max_up,
                    off_v.max_down,
                    off_v.reversals,
                    ctrl.player.grounded
                );
                assert!(
                    off_end.x > w + 0.25,
                    "{gait}/{label}: did not step off the curb (x {:.2})",
                    off_end.x
                );
                assert!(
                    ctrl.player.grounded && approx(off_end.y, offset, 0.03),
                    "{gait}/{label}: feet {:.3} grounded {} after stepping off",
                    off_end.y,
                    ctrl.player.grounded
                );
                assert!(
                    off_v.max_down <= 0.06,
                    "{gait}/{label}: stepping off dropped {:.3} m in one tick",
                    off_v.max_down
                );
                assert!(
                    off_v.max_up <= 0.02,
                    "{gait}/{label}: stepping off bounced up {:.3} m",
                    off_v.max_up
                );
                assert!(
                    off_v.reversals <= 1,
                    "{gait}/{label}: stepping off reversed {} times",
                    off_v.reversals
                );
            }
        }
    }

    /// Standing-start approach to a nearby curb, a diagonal slide along a curb
    /// edge, and steps taller than `max_step_height` still blocking.
    #[test]
    fn curb_from_standing_start_diagonal_slide_and_tall_steps() {
        const FACE: f32 = 3.0;
        let offset = PLAYER_CONTROLLER_OFFSET;
        // (1) Standing 0.45 m before the curb: walk / sprint from rest.
        for (gait, speed, run) in [("walk", 3.5f32, false), ("sprint", 7.7, true)] {
            let cfg = gait_cfg(speed);
            let input = PlayerInput {
                strafe: 1.0,
                run,
                ..Default::default()
            };
            let ticks = 120;
            let spawn = Vec3::new(FACE - 0.45, 0.0, 0.0);
            let base = run_path(cfg, None, spawn, 0.0, input, ticks);
            for h in [0.15f32, 0.25, 0.35] {
                let profile = curb_profile(FACE, h);
                let r = run_path(cfg, Some((&profile, 6.0)), spawn, 0.0, input, ticks);
                let ratio = r.dist / base.dist.max(1.0e-6);
                println!(
                    "standing-start {gait} h={h:.2}: {:.3}/{:.3} m ({:.1} %) max_up={:.3} rev={} feet={:.3} grounded_frac={:.2}",
                    r.dist,
                    base.dist,
                    100.0 * ratio,
                    r.vertical.max_up,
                    r.vertical.reversals,
                    r.end.y,
                    r.grounded_frac
                );
                assert!(
                    ratio >= 0.98,
                    "standing-start {gait} h={h:.2}: lost {:.1} % ({:.3} vs {:.3} m)",
                    100.0 * (1.0 - ratio),
                    r.dist,
                    base.dist
                );
                assert!(r.vertical.max_up <= 0.06 && r.vertical.max_down <= 0.06);
                assert!(r.vertical.reversals <= 1);
                assert!(approx(r.end.y, h + offset, 0.04), "feet {:.3} vs {:.3}", r.end.y, h + offset);
            }
        }

        // (2) Walking at 20 deg into the curb edge from the lower floor: the
        // capsule mounts the curb smoothly while travelling diagonally along
        // the edge, without catching, bouncing or entering the curb solid.
        let h = 0.20f32;
        let cfg = gait_cfg(3.5);
        let ang = 20.0f32.to_radians();
        let yaw = -ang;
        let input = PlayerInput {
            forward: 1.0,
            ..Default::default()
        };
        let ticks = 156;
        let spawn = Vec3::new(2.0, 0.0, 3.0);
        let profile = curb_profile(FACE, h);
        let mut world = world_with_ground();
        add_profile_ex(&mut world, &profile, 8.0);
        let (mut ctrl, ch) = player_at_pos(&mut world, &cfg, spawn, yaw);
        settle(&mut ctrl, &mut world, ch);
        let start = ctrl.player.position;
        let mut v = Vertical::new(start.y);
        let mut min_clear = f32::MAX;
        for _ in 0..ticks {
            tick(&mut ctrl, &mut world, ch, &input);
            let pos = ctrl.player.position;
            v.push(pos.y);
            // Clearance between the capsule bottom sphere (centre = feet +
            // radius) and the curb solid (x >= FACE, y <= h): the corner
            // (FACE, h) while the sphere centre is above the top, the face
            // while it is below.
            let b = pos + Vec3::new(0.0, cfg.capsule_radius, 0.0);
            let dx = (FACE - b.x).max(0.0);
            let dy = (b.y - h).max(0.0);
            let dist = (dx * dx + dy * dy).sqrt();
            min_clear = min_clear.min(dist - cfg.capsule_radius);
        }
        let end = ctrl.player.position;
        println!(
            "diagonal-mount: x {:.2}->{:.2} z {:.2}->{:.2} max_up={:.3} max_down={:.3} rev={} min_clear={:.3} feet={:.3} grounded={}",
            start.x, end.x, start.z, end.z, v.max_up, v.max_down, v.reversals, min_clear, end.y, ctrl.player.grounded
        );
        assert!(
            start.z - end.z > 3.0,
            "did not travel along the curb edge: dz {:.2} m",
            start.z - end.z
        );
        assert!(
            min_clear > -0.01,
            "penetrated the curb while mounting it diagonally: clearance {min_clear:.3} m"
        );
        assert!(
            v.max_up <= 0.06 && v.max_down <= 0.02 && v.reversals <= 1,
            "mounting the curb edge diagonally jittered vertically: up {:.3} down {:.3} rev {}",
            v.max_up,
            v.max_down,
            v.reversals
        );
        assert!(
            approx(end.y, h + offset, 0.04) && ctrl.player.grounded,
            "not on the curb top after the diagonal approach: feet {:.3} grounded {}",
            end.y,
            ctrl.player.grounded
        );
        // (3) Steps taller than `max_step_height` still block: no lift, the
        // capsule stops at its radius + offset from the face.
        for h in [0.40f32, 0.60] {
            for (gait, speed, run) in [("walk", 3.5f32, false), ("run", 6.65, true)] {
                let cfg = gait_cfg(speed);
                let input = PlayerInput {
                    strafe: 1.0,
                    run,
                    ..Default::default()
                };
                let profile = curb_profile(FACE, h);
                let r = run_path(cfg, Some((&profile, 6.0)), Vec3::ZERO, 0.0, input, 90);
                println!(
                    "tall-step {gait} h={h:.2}: stopped x={:.3} (face {FACE}) gap={:.3} max_up={:.3} feet={:.3} grounded_frac={:.2}",
                    r.end.x,
                    FACE - r.end.x - cfg.capsule_radius,
                    r.vertical.max_up,
                    r.end.y,
                    r.grounded_frac
                );
                let expect_x = FACE - cfg.capsule_radius - offset;
                assert!(
                    approx(r.end.x, expect_x, 0.06),
                    "{gait} h={h:.2}: stopped at {:.3}, expected {expect_x:.3}",
                    r.end.x
                );
                assert!(
                    r.vertical.max_up <= 0.02,
                    "{gait} h={h:.2}: lifted {:.3} m at a step taller than max_step_height",
                    r.vertical.max_up
                );
                assert!(
                    approx(r.end.y, offset, 0.03),
                    "{gait} h={h:.2}: feet {:.3} (should stay on the floor)",
                    r.end.y
                );
            }
        }
    }
}
