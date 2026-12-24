//! Smooth step-up for the first-person player capsule.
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
//! When [`crate::player::PlayerController::apply`] sees the capsule controller
//! blocked (or strongly slowed) while walking on the ground, the terrain height
//! is sampled around the capsule's forward footprint. The capsule bottom is a
//! sphere of the capsule radius, so for a horizontal advance `a` the bottom
//! sphere centre must stay above `h(u) + sqrt(r^2 - d^2)` for every sampled
//! terrain point `(u, v)` at distance `d` from the new centre - the exact arc a
//! ball rolls along when it climbs a ledge or walks up a staircase. The capsule
//! is moved to that tangent height (and by the advance that the current tick's
//! vertical lift budget allows), which keeps the horizontal speed and produces
//! a monotone, smooth rise without lifting in front of the ledge.
//!
//! Obstacles higher than `max_step_height` (walls, crates) and profiles without
//! a riser that rise too fast (steep slopes) are rejected, so the controller
//! keeps its normal wall-sliding / slope behaviour there.

use glam::Vec3;

use crate::player::PlayerPhysics;

/// Spacing of the terrain samples along the movement direction (m).
const ALONG_SPACING: f32 = 0.03;
/// Lateral sample lines across the movement direction (m). The centre line
/// covers head-on curbs/stairs; the side lines keep a diagonally approached
/// ledge edge in the footprint.
const LATERAL: [f32; 5] = [-0.28, -0.14, 0.0, 0.14, 0.28];
/// Height difference between adjacent along-movement samples that marks a
/// riser (step face) instead of a smooth slope: 0.05 m over 0.03 m is ~59 deg.
const RISER_JUMP: f32 = 0.05;
/// Bisection steps used to refine a riser edge (0.03 m / 2^4 ~ 2 mm).
const RISER_REFINE: u32 = 4;
/// Smallest obstacle top above the feet that counts as something to step over (m).
const MIN_STEP_RISE: f32 = 0.02;

/// Parameters of one step-assist query.
pub struct StepQuery {
    /// Capsule centre after the (blocked) controller move, world space.
    pub center: Vec3,
    /// Horizontal unit direction of the requested movement.
    pub dir: Vec3,
    /// Horizontal distance still requested for this tick (m).
    pub remaining: f32,
    /// Capsule half height (cylinder half length, m).
    pub half_height: f32,
    /// Capsule radius (m).
    pub radius: f32,
    /// Feet height of the capsule at `center` (m).
    pub feet_y: f32,
    /// Maximum ledge height that may be climbed (m).
    pub max_step_height: f32,
    /// Maximum vertical lift allowed in this tick (m).
    pub max_rise: f32,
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

/// Computes the vertical + horizontal translation that carries the capsule over
/// a low step (or along a slope it was slowed down by).
///
/// Returns `None` when the obstacle is higher than `max_step_height` (a wall or
/// crate), when there is nothing to climb, when there is no headroom above the
/// capsule, or when the physics backend has no ray probes (unit-test mocks).
pub fn step_translation(physics: &mut dyn PlayerPhysics, q: &StepQuery) -> Option<Vec3> {
    let _z = gwe_profiler::zone!("player/step");
    let r = q.radius;
    if r <= 0.0 || q.dir.length_squared() < 1.0e-8 || q.remaining <= 0.0 {
        return None;
    }
    let reach = r + q.remaining;
    let origin_y = q.center.y + q.half_height + q.max_step_height + 0.05;
    // Probe well below the feet: mid-climb the capsule floats above the tread.
    let drop = (origin_y - q.feet_y).max(0.1) + 1.0;
    let mut probe = Probe {
        physics,
        center: q.center,
        dir: q.dir,
        side: Vec3::new(-q.dir.z, 0.0, q.dir.x),
        origin_y,
        drop,
    };

    // ---- sample the terrain over the forward footprint ----------------------
    let mut points: Vec<(f32, f32, f32)> = Vec::with_capacity(128);
    let mut has_riser = false;
    for &v in LATERAL.iter() {
        let v2 = v * v;
        if v2 >= reach * reach {
            continue;
        }
        let u_max = (reach * reach - v2).sqrt();
        let n = (u_max / ALONG_SPACING).floor() as usize;
        let mut line: Vec<(f32, f32)> = Vec::with_capacity(n + 1);
        for k in 0..=n {
            let u = (k as f32 * ALONG_SPACING).min(u_max);
            if let Some(h) = probe.height_at(u, v) {
                line.push((u, h));
            }
        }
        let mut refined: Vec<(f32, f32)> = line.clone();
        for w in line.windows(2) {
            let (u0, h0) = w[0];
            let (u1, h1) = w[1];
            let jump = h1 - h0;
            if jump.abs() <= RISER_JUMP {
                continue;
            }
            has_riser = true;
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
                // Raised surface: it may start as early as `lo`.
                refined.push((lo, h1));
            } else {
                // Drop: the raised surface may extend until `hi`.
                refined.push((hi, h0));
            }
        }
        for (u, h) in refined {
            points.push((u, v, h));
        }
    }
    if points.is_empty() {
        return None;
    }

    // ---- classify the obstacle ----------------------------------------------
    let mut h_max = f32::MIN;
    for &(u, _, h) in &points {
        if u <= reach + 1.0e-3 {
            h_max = h_max.max(h);
        }
    }
    let rise_top = h_max - q.feet_y;
    if rise_top <= MIN_STEP_RISE {
        // Nothing in the footprint: not a ledge (blocked by something outside
        // the sampled band, or a flat floor).
        return None;
    }
    if rise_top > q.max_step_height + 0.005 {
        // Taller than a step: wall / crate, leave it to the capsule controller.
        return None;
    }

    // ---- exact tangent height of the capsule bottom sphere ------------------
    let b_now = q.center.y - q.half_height;
    let r2 = r * r;
    let lift_for = |points: &[(f32, f32, f32)], a: f32| -> f32 {
        let mut need = 0.0f32;
        for &(u, v, h) in points {
            let du = u - a;
            let d2 = du * du + v * v;
            if d2 >= r2 {
                continue;
            }
            let c = h + (r2 - d2).sqrt() - b_now;
            if c > need {
                need = c;
            }
        }
        need
    };

    let remaining = q.remaining.max(0.0);
    let (advance, lift) = if has_riser {
        let full = lift_for(&points, remaining);
        if full <= q.max_rise {
            (remaining, full)
        } else {
            // Cap the lift per tick: the advance shrinks to what the lift budget
            // allows, so the capsule creeps onto the step over a few ticks
            // instead of popping up onto it in a single frame.
            let (mut lo, mut hi) = (0.0f32, remaining);
            for _ in 0..10 {
                let mid = 0.5 * (lo + hi);
                if lift_for(&points, mid) <= q.max_rise {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            (lo, lift_for(&points, lo).min(q.max_rise))
        }
    } else {
        // Smooth slope: the profile gives the exact tangent height for the full
        // advance, no lift cap (the slope itself limits the rise).
        (remaining, lift_for(&points, remaining))
    };
    if lift <= 1.0e-3 && advance <= 1.0e-3 {
        return None;
    }

    // ---- headroom ------------------------------------------------------------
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
        RapierPlayerPhysics,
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

    /// Extrudes a 2D `(x, y)` polyline profile along `z` into a static trimesh
    /// strip (`z` in `[-6, 6]`), the same way `level.cform` stairs/curbs are
    /// just triangles of one static mesh.
    fn profile_shape(profile: &[(f32, f32)]) -> ColliderShape {
        let mut verts = Vec::new();
        let mut idx = Vec::new();
        for w in profile.windows(2) {
            let (ax, ay) = w[0];
            let (bx, by) = w[1];
            let base = verts.len() as u32;
            verts.push(PVec3::new(ax, ay, -6.0));
            verts.push(PVec3::new(bx, by, -6.0));
            verts.push(PVec3::new(ax, ay, 6.0));
            verts.push(PVec3::new(bx, by, 6.0));
            idx.push([base, base + 2, base + 1]);
            idx.push([base + 1, base + 2, base + 3]);
        }
        ColliderShape::trimesh(verts, idx)
    }

    fn add_profile(world: &mut RapierPhysicsWorld, profile: &[(f32, f32)]) {
        world
            .add_body(&BodyDesc::static_body(profile_shape(profile)).with_material(0.9, 0.0))
            .unwrap();
        world.step(DT);
    }

    fn player_at(world: &mut RapierPhysicsWorld, spawn_x: f32) -> (PlayerController, CharacterId) {
        let cfg = PlayerConfig::default();
        let center = Vec3::new(spawn_x, cfg.capsule_center_offset() + 0.05, 0.0);
        let desc = player_character_desc(&cfg, PVec3::new(center.x, center.y, center.z));
        let character = world.create_character(&desc).unwrap();
        world.step(DT);
        let feet = center - Vec3::new(0.0, cfg.capsule_center_offset(), 0.0);
        (PlayerController::new(feet, cfg), character)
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
                    ratio > 0.90,
                    "curb h={h:.2} run={run}: lost {:.1} % of the distance ({:.2} vs {:.2} m)",
                    100.0 * (1.0 - ratio),
                    r.dx,
                    base.dx
                );
                assert!(
                    approx(r.end.y, h + 0.02, 0.05),
                    "curb h={h:.2} run={run}: feet at {:.3} m, expected on top at {:.3}",
                    r.end.y,
                    h + 0.02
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
}
