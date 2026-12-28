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

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

use glam::Vec3;

use crate::player::PlayerPhysics;

/// Spacing of the terrain samples over the capsule's contact zone (m).
const ALONG_SPACING: f32 = 0.03;
/// Spacing of the terrain samples in the look-ahead zone (m).
const LOOKAHEAD_SPACING: f32 = 0.08;
/// Lateral sample lines across the movement direction (m): the capsule bottom
/// sphere is `radius` (0.35 m) wide on each side.
const LATERAL: [f32; 7] = [-0.33, -0.22, -0.11, 0.0, 0.11, 0.22, 0.33];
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
/// Largest number of terrain-profile samples (all lateral lines together) one
/// profile request may take (plan 71 M1). The stock profile (0.35 m capsule,
/// 8-tick look-ahead: 238 samples walking, 280 running) fits with ~3.5x
/// headroom for a wider capsule or a taller step, while an extreme speed or
/// acceleration can no longer grow the grid without bound. One tick may issue
/// two profiles (the pre-move assist and the blocked-move fallback), so the
/// per-tick total is bounded by twice this limit.
pub const MAX_PROFILE_SAMPLES: usize = 1024;
/// Largest worst-case ray count of one profile request: one ray per sample,
/// `RISER_REFINE` bisection rays per adjacent sample pair (a riser) and one
/// headroom ray (plan 71 M1). Bounds the query cost together with the memory.
pub const MAX_PROFILE_RAYS: usize = 4096;

/// Bounded size of one terrain profile (plan 71 M1), evaluated before any
/// grid, vector or physics query is created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProfileBudget {
    /// Lateral sample lines inside the capsule footprint.
    pub lines: usize,
    /// Samples along the movement direction on one line (fine contact zone
    /// plus the coarse look-ahead).
    pub samples_per_line: usize,
    /// Total samples over all lateral lines.
    pub samples: usize,
    /// Worst-case physics rays: one per sample, [`RISER_REFINE`] per adjacent
    /// sample pair and one headroom ray.
    pub rays: usize,
}

/// Why a profile request was refused by the profile budget (plan 71 M1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProfileBudgetError {
    /// A span/radius value is not finite, or the sample count would not be
    /// representable.
    InvalidRange,
    /// The request needs more samples than [`MAX_PROFILE_SAMPLES`].
    TooManySamples { requested: f32 },
    /// The worst-case ray count exceeds [`MAX_PROFILE_RAYS`].
    TooManyRays { requested: usize },
}

impl ProfileBudgetError {
    /// Single-line diagnostic naming the violated limit.
    pub fn message(self) -> String {
        match self {
            Self::InvalidRange => "the requested profile range is not finite".to_owned(),
            Self::TooManySamples { requested } => format!(
                "the step profile needs {requested:.0} samples (limit {MAX_PROFILE_SAMPLES})"
            ),
            Self::TooManyRays { requested } => format!(
                "the step profile needs up to {requested} rays (limit {MAX_PROFILE_RAYS})"
            ),
        }
    }
}

/// Sample count of one zone of `len` metres at `spacing` metres (at least
/// one), rejecting non-finite input and overflowed values (plan 71 M1).
fn zone_samples(len: f32, spacing: f32) -> Result<f32, ProfileBudgetError> {
    if !(len.is_finite() && spacing.is_finite() && len >= 0.0 && spacing > 0.0) {
        return Err(ProfileBudgetError::InvalidRange);
    }
    let n = (len / spacing).ceil().max(1.0);
    if !n.is_finite() {
        return Err(ProfileBudgetError::InvalidRange);
    }
    Ok(n)
}

/// Evaluates the bounded sample and ray budget of a terrain profile with the
/// capsule `radius` along `u` in `[u_min, u_max]`, fine up to `contact_max`,
/// without allocating or querying physics (plan 71 M1). The one place that
/// decides how much work a profile may take; [`sample_profile`] sizes its
/// grids from the result.
pub fn profile_budget(
    radius: f32,
    u_min: f32,
    u_max: f32,
    contact_max: f32,
) -> Result<ProfileBudget, ProfileBudgetError> {
    if !(radius.is_finite() && u_min.is_finite() && u_max.is_finite() && contact_max.is_finite())
        || radius <= 0.0
        || u_max <= u_min
    {
        return Err(ProfileBudgetError::InvalidRange);
    }
    let r2 = radius * radius;
    if !r2.is_finite() {
        return Err(ProfileBudgetError::InvalidRange);
    }
    let lines = LATERAL.iter().filter(|&&v| v * v < r2).count();
    if lines == 0 {
        return Err(ProfileBudgetError::InvalidRange);
    }
    let fine_end = contact_max.clamp(u_min, u_max);
    let fine = if fine_end > u_min {
        zone_samples(fine_end - u_min, ALONG_SPACING)? + 1.0
    } else {
        0.0
    };
    let look = if u_max > fine_end {
        zone_samples(u_max - fine_end, LOOKAHEAD_SPACING)?
    } else {
        0.0
    };
    let per_line_f = fine + look;
    let samples_f = per_line_f * lines as f32;
    if !samples_f.is_finite() || samples_f > MAX_PROFILE_SAMPLES as f32 {
        return Err(ProfileBudgetError::TooManySamples {
            requested: samples_f,
        });
    }
    let per_line = per_line_f as usize;
    if per_line == 0 {
        return Err(ProfileBudgetError::InvalidRange);
    }
    let samples = per_line
        .checked_mul(lines)
        .ok_or(ProfileBudgetError::InvalidRange)?;
    // Worst-case rays: every sample, `RISER_REFINE` bisection rays for every
    // adjacent sample pair (the refinement loop) and one headroom ray.
    let risers = per_line.saturating_sub(1);
    let rays_per_line = per_line
        .checked_add(RISER_REFINE as usize * risers)
        .ok_or(ProfileBudgetError::InvalidRange)?;
    let rays = rays_per_line
        .checked_mul(lines)
        .and_then(|r| r.checked_add(1))
        .ok_or(ProfileBudgetError::InvalidRange)?;
    if rays > MAX_PROFILE_RAYS {
        return Err(ProfileBudgetError::TooManyRays { requested: rays });
    }
    Ok(ProfileBudget {
        lines,
        samples_per_line: per_line,
        samples,
        rays,
    })
}

/// Number of ticks the step assist looks ahead: enough to climb
/// `max_step_height` at the per-tick rise budget, clamped to
/// `2..=MAX_LOOKAHEAD_TICKS` (plan 71 M1: the quotient is never converted to
/// `usize` while it is not finite or would overflow). An invalid input
/// returns the minimum horizon.
pub fn lookahead_ticks(max_step_height: f32, max_rise: f32) -> usize {
    if !(max_step_height.is_finite() && max_rise.is_finite())
        || max_step_height <= 0.0
        || max_rise <= 0.0
    {
        return 2;
    }
    let ratio = (max_step_height / max_rise).ceil();
    if !ratio.is_finite() || ratio >= (MAX_LOOKAHEAD_TICKS - 1) as f32 {
        return MAX_LOOKAHEAD_TICKS;
    }
    (ratio.max(1.0) as usize + 1).clamp(2, MAX_LOOKAHEAD_TICKS)
}

// Parallel tests share the process counter. Attribute synchronous requests
// to the calling test without resetting or masking production telemetry.
#[cfg(test)]
thread_local! {
    static LOCAL_REFUSALS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn local_refusals() -> u64 {
    LOCAL_REFUSALS.with(|n| n.get())
}

/// Profile requests refused because the sample/ray budget was exceeded
/// (plan 71 M1 diagnostics counter).
static BUDGET_REFUSALS: AtomicU64 = AtomicU64::new(0);
/// Last refusal reason code: 0 = none, 1 = invalid range, 2 = samples,
/// 3 = rays (plan 71 M1 diagnostics).
static LAST_BUDGET_REFUSAL: AtomicU8 = AtomicU8::new(0);

/// Number of step-assist/profile requests refused by the sample/ray budget
/// since process start (plan 71 M1).
pub fn budget_refusals() -> u64 {
    BUDGET_REFUSALS.load(Ordering::Relaxed)
}

/// Last reason a profile request was refused by the budget, `None` when no
/// request has been refused yet (plan 71 M1).
pub fn last_budget_refusal() -> Option<&'static str> {
    match LAST_BUDGET_REFUSAL.load(Ordering::Relaxed) {
        1 => Some("profile range is not finite"),
        2 => Some("profile sample limit exceeded"),
        3 => Some("profile ray limit exceeded"),
        _ => None,
    }
}

/// Records a budget refusal: counter, last reason and a single warning line
/// on the first refusal (plan 71 M1). The caller then keeps the normal
/// capsule-controller move instead of planning through the unchecked span.
fn record_budget_refusal(err: ProfileBudgetError) {
    #[cfg(test)]
    LOCAL_REFUSALS.with(|n| n.set(n.get() + 1));
    let count = BUDGET_REFUSALS.fetch_add(1, Ordering::Relaxed) + 1;
    let code = match err {
        ProfileBudgetError::InvalidRange => 1,
        ProfileBudgetError::TooManySamples { .. } => 2,
        ProfileBudgetError::TooManyRays { .. } => 3,
    };
    LAST_BUDGET_REFUSAL.store(code, Ordering::Relaxed);
    if count == 1 {
        log::warn!(
            "step profile budget exceeded: {}; using the normal capsule-controller move",
            err.message()
        );
    }
}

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
/// riser (step face) and not as a walkable slope: tan(38.7 deg). Lower than
/// the capsule controller's 48 deg walkable slope limit so a chamfered or
/// gently beveled riser (45-52 deg) is still recognised as a step edge (a
/// continued flat tread behind it is required to become a step top, so a
/// plain walkable ramp is left to the controller).
const RISER_SLOPE: f32 = 0.8;
/// Steepness below which a step top (tread) counts as flat: tan(24 deg):
/// wooden plank treads and slightly sloped landings still read as a step
/// top, while a continuing incline does not.
const PLATEAU_SLOPE: f32 = 0.45;
/// Rise (m) a tread front edge may still rise over the first sample after a
/// riser and be counted as a rounded/nosing step top (wooden treads, spalled
/// concrete step edges) instead of a continuing incline.
const NOSE_RISE: f32 = 0.025;
/// Extra clearance above the controller skin gap that the lift targets, so
/// the capsule controller does not touch the step edge while the assist
/// carries the capsule over it (keeps its own corner slide out of the rise).
const STEP_CLEARANCE_MARGIN: f32 = 0.012;

/// Sampled terrain profile over the capsule footprint.
struct Profile {
    /// Every sampled surface point `(u, v, h)` (riser/drop edges refined).
    all: Vec<(f32, f32, f32)>,
    /// Points on step tops: flat treads (`PLATEAU_SLOPE`) reached through a
    /// riser (`RISER_SLOPE`) and within `max_step_height`.
    tops: Vec<(f32, f32, f32)>,
    /// Every flat tread reached through a riser regardless of its height
    /// (including a second riser on a shallow staircase): those points are
    /// steps, not a blocking wall/incline, and are exempt from [`Self::too_high`].
    stepped: Vec<(f32, f32, f32)>,
    /// Terrain within the capsule's own footprint rises above the step limit
    /// without being a step tread: an incline or wall to leave to the capsule
    /// controller, not a step to climb.
    too_high: bool,
}

/// Samples the terrain height profile over the capsule footprint along `u`
/// in `[u_min, u_max]`: fine (`ALONG_SPACING`) up to `contact_max`, coarse
/// (`LOOKAHEAD_SPACING`) beyond, on the lateral lines. Riser and drop edges
/// are bisected to ~2 mm; a riser followed by a flat tread marks a step top.
/// `budget` is the [`profile_budget`] of the same span: it sizes the vectors
/// and guarantees the evaluated sample/ray counts are not exceeded (plan 71
/// M1) — the caller evaluates the budget before calling this function.
fn sample_profile(
    probe: &mut Probe<'_>,
    q: &StepQuery,
    u_min: f32,
    u_max: f32,
    contact_max: f32,
    budget: &ProfileBudget,
) -> Profile {
    let feet = q.feet_y;
    let step_lo = feet + MIN_STEP_RISE;
    let step_hi = feet + q.max_step_height + STEP_HEIGHT_EPS;
    let r2 = q.radius * q.radius;
    let mut prof = Profile {
        all: Vec::with_capacity(budget.samples),
        tops: Vec::with_capacity(64),
        stepped: Vec::with_capacity(64),
        too_high: false,
    };
    // Refined riser corners per lateral line: `(v, [(u, h)])`.
    let mut lane_edges: Vec<(f32, Vec<(f32, f32)>)> = Vec::new();
    for &v in LATERAL.iter() {
        if v * v >= r2 {
            continue;
        }
        let mut edges: Vec<(f32, f32)> = Vec::new();
        let mut us: Vec<f32> = Vec::with_capacity(budget.samples_per_line);
        // Same `clamp` as `profile_budget`, so the sample counts agree.
        let fine_end = contact_max.clamp(u_min, u_max);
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
                    let du_j = (ub - ua).max(1.0e-4);
                    // A flat tread, or a short rounded/spalled nosing at the
                    // tread's front edge (a few millimetres of rise over the
                    // first sample): the rest of the tread still qualifies.
                    let flat = (hb - ha).abs() <= du_j * PLATEAU_SLOPE
                        || (hb - h1).abs() <= NOSE_RISE;
                    if flat {
                        j += 1;
                    } else {
                        break;
                    }
                }
                if j > i + 1 {
                    edges.push((lo, h1));
                    for &(uk, hk) in &line[(i + 1)..=j] {
                        if hk > step_lo {
                            prof.stepped.push((uk, v, hk));
                            if hk <= step_hi {
                                prof.tops.push((uk, v, hk));
                            }
                        }
                    }
                    if h1 > step_lo {
                        prof.stepped.push((lo, v, h1));
                        if h1 <= step_hi {
                            prof.tops.push((lo, v, h1));
                        }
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
    // A tall surface inside the capsule footprint only aborts the assist when
    // it is not a step tread: a second riser on a shallow staircase (or a
    // higher storey seen over it) must not kill the lift onto the first step,
    // while a wall or steep incline that is no step top stays with the
    // controller (the probe rays only reach `max_step_height + 0.05`, so
    // ceilings/upper slabs above that are invisible to the profile anyway).
    prof.too_high = prof.all.iter().any(|&(u, v, h)| {
        u >= -0.02
            && u <= q.radius + 0.02
            && h > step_hi
            && !prof
                .stepped
                .iter()
                .any(|&(su, sv, sh)| {
                    (su - u).abs() < 1.0e-4 && (sv - v).abs() < 1.0e-4 && (sh - h).abs() < 1.0e-4
                })
    });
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
    // Plan 71 M1: an invalid (non-finite or non-positive) query is refused
    // before any arithmetic, so a profile can never turn into a NaN range or
    // an overflowing grid length.
    if !r.is_finite()
        || r <= 0.0
        || !q.dir.is_finite()
        || q.dir.length_squared() < 1.0e-8
        || !q.advance.is_finite()
        || q.advance <= 0.0
        || !rose.is_finite()
        || rose <= 0.0
        || !q.max_step_height.is_finite()
        || q.max_step_height < 0.0
        || !q.feet_y.is_finite()
        || !q.center.is_finite()
    {
        return None;
    }
    let plan = q.plan_advance.max(q.advance);
    if !plan.is_finite() || plan <= 0.0 {
        return None;
    }
    let ticks = lookahead_ticks(q.max_step_height, rose);
    let look = ticks as f32 * plan;
    let reach = look + r;
    let contact = r + q.advance;
    if !look.is_finite() || !reach.is_finite() || !contact.is_finite() {
        record_budget_refusal(ProfileBudgetError::InvalidRange);
        return None;
    }
    // Plan 71 M1: the bounded grid size and query count are evaluated
    // *before* the probe grid and its vectors are built. When the request
    // exceeds the budget the assist is skipped: the capsule keeps the normal
    // controller move (which still validates every contact) and never gets
    // pushed through an unchecked span.
    let budget = match profile_budget(r, -r, reach, contact) {
        Ok(budget) => budget,
        Err(e) => {
            record_budget_refusal(e);
            return None;
        }
    };
    // Probe from just above the maximum step height instead of from the
    // capsule top: ceilings, porch roofs and upper stair flights over the
    // capsule must not hide the terrain tread, while every reachable step top
    // (`<= max_step_height`) is still below the ray origin.
    let origin_y = q.feet_y + q.max_step_height + 0.05;
    // Probe well below the feet: mid-climb the capsule floats above the floor.
    let drop = q.max_step_height + 0.45;
    let side = Vec3::new(-q.dir.z, 0.0, q.dir.x);
    let mut probe = Probe {
        physics,
        center: q.center,
        dir: q.dir,
        side,
        origin_y,
        drop,
    };
    let prof = sample_profile(&mut probe, q, -r, reach, contact, &budget);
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
    if !r.is_finite()
        || r <= 0.0
        || !q.dir.is_finite()
        || q.dir.length_squared() < 1.0e-8
        || !q.advance.is_finite()
        || q.advance <= 0.0
        || !q.max_rise.is_finite()
        || !q.max_step_height.is_finite()
        || q.max_step_height < 0.0
        || !q.feet_y.is_finite()
        || !q.center.is_finite()
    {
        return None;
    }
    let remaining = q.advance;
    let contact = r + remaining;
    if !contact.is_finite() {
        record_budget_refusal(ProfileBudgetError::InvalidRange);
        return None;
    }
    // Plan 71 M1: the repeated (fallback) profile is bounded like the
    // pre-move assist before any vector is built; over budget the capsule
    // stays at the controller pose instead of being pushed onto an
    // unchecked step.
    let budget = match profile_budget(r, 0.0, contact, contact) {
        Ok(budget) => budget,
        Err(e) => {
            record_budget_refusal(e);
            return None;
        }
    };
    // Same low probe origin as `step_assist`: reachable treads only.
    let origin_y = q.feet_y + q.max_step_height + 0.05;
    let drop = q.max_step_height + 0.45;
    let side = Vec3::new(-q.dir.z, 0.0, q.dir.x);
    let mut probe = Probe {
        physics,
        center: q.center,
        dir: q.dir,
        side,
        origin_y,
        drop,
    };
    let prof = sample_profile(&mut probe, q, 0.0, contact, contact, &budget);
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
        horizontal_part, player_character_desc, wish_velocity, MoveOutcome, PlayerConfig,
        PlayerController, PlayerInput, PlayerPhysics, RapierPlayerPhysics, PLAYER_CONTROLLER_OFFSET,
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
            let speed = if run { 7.2 } else { 4.4 };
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
            ("walk", 4.4f32, false),
            ("run", 7.2, true),
            ("sprint", 8.5, true),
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
        for (gait, speed, run) in [("walk", 4.4f32, false), ("run", 7.2, true)] {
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
        for (gait, speed, run) in [("walk", 4.4f32, false), ("sprint", 8.5, true)] {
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
        let cfg = gait_cfg(4.4);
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
            for (gait, speed, run) in [("walk", 4.4f32, false), ("run", 7.2, true)] {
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

    // -----------------------------------------------------------------------
    // Step pathologies diagnosed on real level geometry
    // -----------------------------------------------------------------------

    /// Axis-aligned static box in the step test worlds (ceilings, side walls).
    fn add_box(world: &mut RapierPhysicsWorld, center: Vec3, half: Vec3) {
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(half.x, half.y, half.z))
                    .at(PVec3::new(center.x, center.y, center.z))
                    .with_material(0.9, 0.0),
            )
            .unwrap();
        world.step(DT);
    }

    #[test]
    fn beveled_and_rounded_risers_are_climbed_smoothly() {
        // A chamfered / beveled riser at 45..52 deg (above or right at the
        // controller's 48 deg walkable slope limit) must still read as a step
        // edge with the flat landing behind it as the step top.
        let h = 0.16f32;
        for angle in [45.0f32, 50.0, 52.0] {
            let run_x = h / angle.to_radians().tan();
            let profile = vec![(4.0f32, 0.0f32), (4.0 + run_x, h), (24.0, h)];
            for run in [false, true] {
                let base = run_straight(None, 0.0, right(run), 150);
                let r = run_straight(Some(&profile), 0.0, right(run), 150);
                let ratio = r.dx / base.dx.max(1.0e-6);
                println!(
                    "bevel {angle:.0} deg run={run}: {} m vs {} m ({:.1} %) max_up={:.3} max_down={:.3} rev={} feet={:.3}",
                    r.dx, base.dx, 100.0 * ratio, r.max_up, r.max_down, r.reversals, r.end.y
                );
                assert!(ratio >= 0.97, "bevel {angle}: lost {:.1} % distance", 100.0 * (1.0 - ratio));
                assert!(r.end.x > 4.5, "bevel {angle}: did not climb past the riser (x {:.2})", r.end.x);
                assert!(approx(r.end.y, h + PLAYER_CONTROLLER_OFFSET, 0.04), "bevel {angle} run={run}: feet {:.3}", r.end.y);
                assert!(r.max_up <= 0.06 && r.max_down <= 0.04, "bevel {angle} run={run}: up {:.3} down {:.3}", r.max_up, r.max_down);
                assert!(r.reversals <= 1, "bevel {angle} run={run}: reversals {}", r.reversals);
            }
        }
        // Rounded (multi-facet) wooden/stone nosing at the riser top.
        let rounded = vec![
            (4.0f32, 0.0f32),
            (4.02, 0.03),
            (4.05, 0.07),
            (4.09, 0.11),
            (4.13, 0.14),
            (4.18, 0.16),
            (24.0, 0.16),
        ];
        for run in [false, true] {
            let base = run_straight(None, 0.0, right(run), 150);
            let r = run_straight(Some(&rounded), 0.0, right(run), 150);
            let ratio = r.dx / base.dx.max(1.0e-6);
            println!(
                "rounded nosing run={run}: {:.2}/{:.2} m ({:.1} %) max_up={:.3} rev={} feet={:.3}",
                r.dx, base.dx, 100.0 * ratio, r.max_up, r.reversals, r.end.y
            );
            assert!(ratio >= 0.97, "rounded: lost {:.1} %", 100.0 * (1.0 - ratio));
            assert!(approx(r.end.y, 0.16 + PLAYER_CONTROLLER_OFFSET, 0.04), "rounded run={run}: feet {:.3}", r.end.y);
            assert!(r.max_up <= 0.06 && r.reversals <= 1, "rounded run={run}: up {:.3} rev {}", r.max_up, r.reversals);
        }
    }

    #[test]
    fn warped_treads_still_count_as_step_tops() {
        // Curb with a 15 cm riser followed by a wooden tread warped ~20 deg
        // upwards, then the landing at the top of the warp.
        let h = 0.15f32;
        let warp = 0.6f32;
        let top = h + warp * 20.0f32.to_radians().tan();
        let profile = vec![
            (4.0f32, 0.0f32),
            (4.0, h),
            (4.0 + warp, top),
            (24.0, top),
        ];
        for run in [false, true] {
            let mut world = world_with_ground();
            add_profile(&mut world, &profile);
            let (mut ctrl, ch) = player_at(&mut world, 0.0);
            settle(&mut ctrl, &mut world, ch);
            let mut v = Vertical::new(ctrl.player.position.y);
            let input = right(run);
            let ticks = 150;
            for _ in 0..ticks {
                tick(&mut ctrl, &mut world, ch, &input);
                v.push(ctrl.player.position.y);
            }
            let end = ctrl.player.position;
            println!(
                "warped tread run={run}: end=({:.2},{:.3}) max_up={:.3} max_down={:.3} rev={} grounded={}",
                end.x, end.y, v.max_up, v.max_down, v.reversals, ctrl.player.grounded
            );
            assert!(end.x > 6.0, "warped tread run={run}: stalled at x {:.2}", end.x);
            assert!(approx(end.y, top + PLAYER_CONTROLLER_OFFSET, 0.05), "warped tread run={run}: feet {:.3} vs {:.3}", end.y, top + PLAYER_CONTROLLER_OFFSET);
            assert!(v.max_up <= 0.06, "warped tread run={run}: per-tick lift {:.3}", v.max_up);
            assert!(v.reversals <= 1, "warped tread run={run}: reversals {}", v.reversals);
        }
    }

    #[test]
    fn wall_behind_the_step_face_does_not_abort_the_lift() {
        // 18 cm step at x=4 whose tread is only 0.30 m deep before a 1 m wall
        // (door frame / foundation behind the porch step). Old high probe saw
        // the wall top as `too_high` inside the footprint and killed the lift.
        let profile = vec![
            (4.0f32, 0.0f32),
            (4.0, 0.18),
            (4.3, 0.18),
            (4.3, 1.0),
            (10.0, 1.0),
        ];
        for run in [false, true] {
            let mut world = world_with_ground();
            add_profile(&mut world, &profile);
            let (mut ctrl, ch) = player_at(&mut world, 0.0);
            settle(&mut ctrl, &mut world, ch);
            let mut v = Vertical::new(ctrl.player.position.y);
            let input = right(run);
            for _ in 0..120 {
                tick(&mut ctrl, &mut world, ch, &input);
                v.push(ctrl.player.position.y);
            }
            let end = ctrl.player.position;
            println!(
                "wall-behind run={run}: end=({:.2},{:.3}) max_up={:.3} max_down={:.3} rev={} grounded={}",
                end.x, end.y, v.max_up, v.max_down, v.reversals, ctrl.player.grounded
            );
            assert!(approx(end.y, 0.18 + PLAYER_CONTROLLER_OFFSET, 0.05), "wall-behind run={run}: feet {:.3}, expected on the step top", end.y);
            assert!(end.x > 3.5 && end.x < 4.1, "wall-behind run={run}: stopped at x {:.2}", end.x);
            assert!(v.max_up <= 0.06 && v.max_down <= 0.04, "wall-behind run={run}: up {:.3} down {:.3}", v.max_up, v.max_down);
            assert!(v.reversals <= 1, "wall-behind run={run}: reversals {}", v.reversals);
            assert!(ctrl.player.grounded);
        }
    }

    #[test]
    fn shallow_second_riser_stair_is_climbed() {
        // 0.18 m risers with only 0.18 m treads: the second riser sits inside
        // the capsule footprint right behind the first one (old `too_high`
        // aborted the whole lift).
        let (h, tread, steps) = (0.18f32, 0.18f32, 6usize);
        let profile = stairs_profile(h, tread, steps);
        let top_h = steps as f32 * h;
        let top_x = steps as f32 * tread;
        for run in [false, true] {
            let mut world = world_with_ground();
            add_profile(&mut world, &profile);
            let (mut ctrl, ch) = player_at(&mut world, -1.5);
            settle(&mut ctrl, &mut world, ch);
            let mut v = Vertical::new(ctrl.player.position.y);
            let input = right(run);
            let mut reached = false;
            for _ in 0..360 {
                tick(&mut ctrl, &mut world, ch, &input);
                v.push(ctrl.player.position.y);
                if ctrl.player.grounded
                    && approx(ctrl.player.position.y, top_h + PLAYER_CONTROLLER_OFFSET, 0.05)
                    && ctrl.player.position.x > top_x + 0.2
                {
                    reached = true;
                    break;
                }
            }
            let end = ctrl.player.position;
            println!(
                "shallow stairs run={run}: reached={reached} end=({:.2},{:.3}) max_up={:.3} max_down={:.3} rev={}",
                end.x, end.y, v.max_up, v.max_down, v.reversals
            );
            assert!(reached, "shallow stairs run={run}: did not reach the top (end {end:?})");
            assert!(v.max_up <= 0.06 && v.max_down <= 0.06, "shallow stairs run={run}: up {:.3} down {:.3}", v.max_up, v.max_down);
            assert!(v.reversals <= 1, "shallow stairs run={run}: reversals {}", v.reversals);
        }
    }

    #[test]
    fn low_porch_ceiling_does_not_hide_the_step_tread() {
        // 2.2 m ceiling over a 0.20 m step: the old profile probe ran from the
        // capsule top (+1.85 m) and could hit the roof/upper slab instead of
        // the tread; the lower probe sees the step and keeps its speed.
        let cfg = PlayerConfig::default();
        let h = 0.20f32;
        let profile = curb_profile(4.0, h);
        for run in [false, true] {
            let mut world = world_with_ground();
            add_profile(&mut world, &profile);
            // Ceiling slab: bottom at y = 2.2 over x in [1.0, 9.0], z [-4, 4].
            add_box(&mut world, Vec3::new(5.0, 2.3, 0.0), Vec3::new(4.0, 0.1, 4.0));
            let (mut ctrl, ch) = player_at(&mut world, 0.0);
            settle(&mut ctrl, &mut world, ch);
            let start = ctrl.player.position;
            let mut v = Vertical::new(start.y);
            let input = right(run);
            for _ in 0..150 {
                tick(&mut ctrl, &mut world, ch, &input);
                v.push(ctrl.player.position.y);
            }
            let end = ctrl.player.position;
            let expected_free = if run {
                cfg.run_speed * 150.0 * DT - cfg.run_speed * cfg.run_speed / (2.0 * cfg.ground_accel)
            } else {
                cfg.walk_speed * 150.0 * DT - cfg.walk_speed * cfg.walk_speed / (2.0 * cfg.ground_accel)
            };
            let ratio = (end.x - start.x) / expected_free;
            println!(
                "low ceiling run={run}: dx={:.2} m ({:.1} % of free) feet={:.3} max_up={:.3} rev={} grounded={}",
                end.x - start.x, 100.0 * ratio, end.y, v.max_up, v.reversals, ctrl.player.grounded
            );
            assert!(ratio >= 0.96, "low ceiling run={run}: lost {:.1} % speed", 100.0 * (1.0 - ratio));
            assert!(approx(end.y, h + PLAYER_CONTROLLER_OFFSET, 0.04), "low ceiling run={run}: feet {:.3}", end.y);
            assert!(v.max_up <= 0.06 && v.max_down <= 0.04, "low ceiling run={run}: up {:.3} down {:.3}", v.max_up, v.max_down);
            assert!(v.reversals <= 1, "low ceiling run={run}: reversals {}", v.reversals);
        }
    }

    #[test]
    fn narrow_ledge_and_side_wall_are_handled() {
        // (a) 0.15 m step onto a narrow 0.25 m deep ledge and back down: the
        // short tread must be a valid step top and the descent smooth.
        let ledge = vec![
            (4.0f32, 0.0f32),
            (4.0, 0.15),
            (4.25, 0.15),
            (4.25, 0.0),
            (10.0, 0.0),
        ];
        for run in [false, true] {
            let r = run_straight(Some(&ledge), 0.0, right(run), 120);
            println!(
                "narrow ledge run={run}: x={:.2} feet={:.3} max_up={:.3} max_down={:.3} rev={} grounded={}",
                r.end.x, r.end.y, r.max_up, r.max_down, r.reversals, r.grounded
            );
            assert!(r.end.x > 4.8, "narrow ledge run={run}: stuck at x {:.2}", r.end.x);
            assert!(approx(r.end.y, PLAYER_CONTROLLER_OFFSET, 0.04), "narrow ledge run={run}: feet {:.3}", r.end.y);
            assert!(r.max_up <= 0.06 && r.max_down <= 0.06, "narrow ledge run={run}: up {:.3} down {:.3}", r.max_up, r.max_down);
            assert!(r.reversals <= 2, "narrow ledge run={run}: reversals {}", r.reversals);
            assert!(r.grounded);
        }
        // (b) Side wall whose face is at lateral 0.33 m from the movement
        // line: the raised step next to it is still climbed without the wall
        // being mistaken for a step or blocking the lift.
        let h = 0.18f32;
        let profile = curb_profile(4.0, h);
        for run in [false, true] {
            let mut world = world_with_ground();
            add_profile(&mut world, &profile);
            // Wall at z >= 0.33, x in [4.0, 10.0], y in [0, 3].
            add_box(&mut world, Vec3::new(7.0, 1.5, 0.38), Vec3::new(3.0, 1.5, 0.05));
            let (mut ctrl, ch) = player_at_pos(
                &mut world,
                &gait_cfg(if run { 7.2 } else { 4.4 }),
                Vec3::new(0.0, 0.0, 0.0),
                0.0,
            );
            settle(&mut ctrl, &mut world, ch);
            let start = ctrl.player.position;
            let mut v = Vertical::new(start.y);
            let input = right(run);
            for _ in 0..150 {
                tick(&mut ctrl, &mut world, ch, &input);
                v.push(ctrl.player.position.y);
            }
            let end = ctrl.player.position;
            println!(
                "side wall 0.33 run={run}: end=({:.2},{:.3},{:.2}) max_up={:.3} max_down={:.3} rev={} grounded={}",
                end.x, end.y, end.z, v.max_up, v.max_down, v.reversals, ctrl.player.grounded
            );
            assert!(end.x > 4.8, "side wall run={run}: stuck at x {:.2}", end.x);
            assert!(approx(end.y, h + PLAYER_CONTROLLER_OFFSET, 0.05), "side wall run={run}: feet {:.3}", end.y);
            assert!(v.max_up <= 0.06 && v.max_down <= 0.04, "side wall run={run}: up {:.3} down {:.3}", v.max_up, v.max_down);
            assert!(v.reversals <= 1, "side wall run={run}: reversals {}", v.reversals);
            assert!(end.z < 0.33, "side wall run={run}: penetrated the wall (z {:.2})", end.z);
        }
    }

    #[test]
    fn oblique_stairs_are_climbed_smoothly() {
        // 30 deg oblique approach to an 0.18 m riser / 0.30 m tread staircase.
        let (h, tread, steps) = (0.18f32, 0.30f32, 4usize);
        let profile = stairs_profile(h, tread, steps);
        let top_h = steps as f32 * h;
        for run in [false, true] {
            let cfg = gait_cfg(if run { 7.2 } else { 4.4 });
            let ang = 30.0f32.to_radians();
            let yaw = -std::f32::consts::FRAC_PI_2 + ang;
            let input = PlayerInput {
                forward: 1.0,
                run,
                ..Default::default()
            };
            let mut world = world_with_ground();
            add_profile_ex(&mut world, &profile, 8.0);
            let spawn = Vec3::new(-1.5, 0.0, 1.5);
            let (mut ctrl, ch) = player_at_pos(&mut world, &cfg, spawn, yaw);
            settle(&mut ctrl, &mut world, ch);
            let mut v = Vertical::new(ctrl.player.position.y);
            let mut grounded_ticks = 0usize;
            let mut reached = false;
            for _ in 0..240 {
                tick(&mut ctrl, &mut world, ch, &input);
                v.push(ctrl.player.position.y);
                if ctrl.player.grounded {
                    grounded_ticks += 1;
                }
                let pos = ctrl.player.position;
                if ctrl.player.grounded
                    && pos.x > steps as f32 * tread + 0.3
                    && approx(pos.y, top_h + PLAYER_CONTROLLER_OFFSET, 0.06)
                {
                    reached = true;
                    break;
                }
            }
            let end = ctrl.player.position;
            let grounded_frac = grounded_ticks as f32 / 240.0;
            println!(
                "oblique stairs run={run}: reached={reached} end=({:.2},{:.3},{:.2}) max_up={:.3} max_down={:.3} rev={}",
                end.x, end.y, end.z, v.max_up, v.max_down, v.reversals
            );
            assert!(reached, "oblique stairs run={run}: did not reach the top (end {end:?})");
            assert!(v.max_up <= 0.06 && v.max_down <= 0.06, "oblique stairs run={run}: up {:.3} down {:.3}", v.max_up, v.max_down);
            assert!(v.reversals <= 1, "oblique stairs run={run}: reversals {}", v.reversals);
            let _ = grounded_frac;
        }
    }

    // -----------------------------------------------------------------------
    // Plan 55/C1: the step assist validates the full capsule volume
    // -----------------------------------------------------------------------
    //
    // The assist repositions the capsule without the kinematic controller, so
    // every segment it adds (rise, forward move, descent and the final resting
    // placement) is checked against the full capsule volume before it is
    // accepted. The scenes below are the ones the single upward ray from the
    // current head could not see: an obstacle beside the capsule, a rail below
    // the head, a protrusion between the profile lines, a lintel over the
    // front edge only and another character's capsule.

    /// Per-tick invariants of a checked run (plan 55/C1 acceptance): after
    /// every tick the final player capsule must not intersect any solid
    /// collider (or another character capsule), and the capsule swept from the
    /// previous centre to the new one must touch nothing — the "path along the
    /// moved segments is clear" requirement.
    struct CheckedRun {
        end: Vec3,
        vertical: Vertical,
        /// Largest per-tick capsule-centre displacement (m).
        max_step: f32,
    }

    fn run_checked(
        world: &mut RapierPhysicsWorld,
        cfg: &PlayerConfig,
        ctrl: &mut PlayerController,
        ch: CharacterId,
        input: &PlayerInput,
        ticks: usize,
    ) -> CheckedRun {
        let offset = cfg.capsule_center_offset();
        let to_p = |v: Vec3| PVec3::new(v.x, v.y, v.z);
        let start = ctrl.player.position;
        let mut prev = start + Vec3::new(0.0, offset, 0.0);
        let mut vertical = Vertical::new(start.y);
        let mut max_step = 0.0f32;
        for i in 0..ticks {
            tick(ctrl, world, ch, input);
            let feet = ctrl.player.position;
            let center = feet + Vec3::new(0.0, offset, 0.0);
            if let Some(hit) = world.capsule_sweep(
                to_p(center),
                PVec3::ZERO,
                cfg.capsule_half_height,
                cfg.capsule_radius,
                Some(ch),
            ) {
                panic!(
                    "tick {i}: player capsule at feet ({:.3}, {:.3}, {:.3}) intersects geometry \
                     (character {:?}, toi {:.3})",
                    feet.x, feet.y, feet.z, hit.character, hit.toi
                );
            }
            let motion = center - prev;
            if let Some(hit) = world.capsule_sweep(
                to_p(prev),
                to_p(motion),
                cfg.capsule_half_height,
                cfg.capsule_radius,
                Some(ch),
            ) {
                panic!(
                    "tick {i}: capsule path ({:.3}, {:.3}, {:.3}) -> ({:.3}, {:.3}, {:.3}) touches \
                     geometry (character {:?}) at toi {:.3}",
                    prev.x, prev.y, prev.z, center.x, center.y, center.z, hit.character, hit.toi
                );
            }
            max_step = max_step.max(motion.length());
            vertical.push(feet.y);
            prev = center;
        }
        CheckedRun {
            end: ctrl.player.position,
            vertical,
            max_step,
        }
    }

    /// World with the flat floor, a `height` curb at `face_x` and extra static
    /// boxes `(centre, half_extents)`.
    fn step_scene(face_x: f32, height: f32, boxes: &[(Vec3, Vec3)]) -> RapierPhysicsWorld {
        let mut world = world_with_ground();
        add_profile(&mut world, &curb_profile(face_x, height));
        for &(center, half) in boxes {
            add_box(&mut world, center, half);
        }
        world
    }

    /// Static box from `min` to `max`.
    fn box_between(min: Vec3, max: Vec3) -> (Vec3, Vec3) {
        ((min + max) * 0.5, (max - min) * 0.5)
    }

    /// Runs `input` from a settled start at `spawn` in `world` (walk and run)
    /// and asserts the per-tick capsule invariants.
    fn checked_walk(
        world: &mut RapierPhysicsWorld,
        cfg: &PlayerConfig,
        spawn: Vec3,
        yaw: f32,
        input: PlayerInput,
        ticks: usize,
    ) -> CheckedRun {
        let (mut ctrl, ch) = player_at_pos(world, cfg, spawn, yaw);
        settle(&mut ctrl, world, ch);
        run_checked(world, cfg, &mut ctrl, ch, &input, ticks)
    }

    /// [`PlayerPhysics`] wrapper that counts the queries the step assist issues
    /// (plan 55/C1): full-volume clearance sweeps, profile rays and capsule
    /// repositions.
    struct CountingPhysics<'a> {
        inner: RapierPlayerPhysics<'a>,
        clears: usize,
        rays: usize,
        places: usize,
    }

    impl PlayerPhysics for CountingPhysics<'_> {
        fn move_character(
            &mut self,
            desired_velocity: Vec3,
            dt: f32,
        ) -> Result<MoveOutcome, String> {
            self.inner.move_character(desired_velocity, dt)
        }

        fn jump(&mut self) -> Result<bool, String> {
            self.inner.jump()
        }

        fn surface_below(&mut self, origin: Vec3, max_distance: f32) -> Option<f32> {
            self.rays += 1;
            self.inner.surface_below(origin, max_distance)
        }

        fn obstacle_above(&mut self, origin: Vec3, max_distance: f32) -> Option<f32> {
            self.rays += 1;
            self.inner.obstacle_above(origin, max_distance)
        }

        fn place_center(&mut self, center: Vec3, grounded: bool) -> Result<(), String> {
            self.places += 1;
            self.inner.place_center(center, grounded)
        }

        fn set_grounded(&mut self, grounded: bool) {
            self.inner.set_grounded(grounded)
        }

        fn capsule_clear(
            &mut self,
            center: Vec3,
            motion: Vec3,
            half_height: f32,
            radius: f32,
        ) -> bool {
            self.clears += 1;
            self.inner
                .capsule_clear(center, motion, half_height, radius)
        }
    }

    /// Cost of the full-volume validation (plan 55/C1): how many
    /// `capsule_clear` sweeps, profile rays and capsule repositions one tick
    /// costs on flat ground, at a curb and on a staircase. Plan 71 M1: the
    /// profile ray counts are also checked against the baseline of plan 71
    /// §2.2 (flat 238 rays/tick, 35 679 over 150 ticks): the bounded profile
    /// budget and the reachable look-ahead forecast must not add rays.
    #[test]
    fn step_assist_volume_query_cost_per_tick() {
        // (label, profile, spawn_x, baseline (total rays, peak rays/tick))
        let cases: [(&str, Option<Vec<(f32, f32)>>, f32, (usize, usize)); 3] = [
            ("flat", None, 0.0, (35_679, 238)),
            ("curb 0.18", Some(curb_profile(4.0, 0.18)), 0.0, (36_159, 267)),
            ("stairs 0.18/0.28", Some(stairs_profile(0.18, 0.28, 8)), -1.5, (39_077, 351)),
        ];
        const TICKS: usize = 150;
        for (label, profile, spawn_x, base_rays) in cases {
            let mut world = world_with_ground();
            if let Some(p) = &profile {
                add_profile(&mut world, p);
            }
            let (mut ctrl, ch) = player_at(&mut world, spawn_x);
            settle(&mut ctrl, &mut world, ch);
            let input = right(false);
            let (mut total, mut peak) = ((0usize, 0usize, 0usize), (0usize, 0usize, 0usize));
            let mut active = 0usize;
            for _ in 0..TICKS {
                let (c, r, p) = {
                    let mut counting = CountingPhysics {
                        inner: RapierPlayerPhysics {
                            world: &mut world,
                            character: ch,
                        },
                        clears: 0,
                        rays: 0,
                        places: 0,
                    };
                    ctrl.apply(&input, DT, &mut counting).unwrap();
                    (counting.clears, counting.rays, counting.places)
                };
                world.step(DT);
                total = (total.0 + c, total.1 + r, total.2 + p);
                peak = (peak.0.max(c), peak.1.max(r), peak.2.max(p));
                if c > 0 {
                    active += 1;
                }
            }
            println!(
                "cost {label}: capsule_clear {}/tick total={} peak/tick={} (ticks with a sweep {}/{}) | \
                 profile rays total={} peak/tick={} | place_center total={} peak/tick={}",
                total.0 as f32 / TICKS as f32,
                total.0,
                peak.0,
                active,
                TICKS,
                total.1,
                peak.1,
                total.2,
                peak.2
            );
            assert!(
                peak.0 <= 6,
                "{label}: {} clearance sweeps in one tick",
                peak.0
            );
            assert!(
                total.1 <= base_rays.0,
                "{label}: profile rays grew to {} over {TICKS} ticks (baseline {})",
                total.1,
                base_rays.0
            );
            assert!(
                peak.1 <= base_rays.1,
                "{label}: profile rays per tick grew to {} (baseline {})",
                peak.1,
                base_rays.1
            );
            assert!(
                peak.1 <= MAX_PROFILE_RAYS,
                "{label}: {} profile rays in one tick exceed the budget",
                peak.1
            );
        }
    }
    /// A narrow jamb (door post) standing on the step edge right next to the
    /// movement line: the capsule is pushed around the post while the assist
    /// lifts it onto the step, and must never enter the post.
    #[test]
    fn narrow_jamb_at_the_step_is_not_entered() {
        const H: f32 = 0.18;
        let offset = PLAYER_CONTROLLER_OFFSET;
        // Post on the step: x in [4.0, 4.3], z in [0.30, 1.0] (0.30 m lateral).
        let jamb = box_between(Vec3::new(4.0, 0.0, 0.30), Vec3::new(4.3, 3.0, 1.0));
        for (label, speed, run) in [("walk", 4.4f32, false), ("run", 7.2, true)] {
            let cfg = gait_cfg(speed);
            let mut world = step_scene(4.0, H, &[jamb]);
            let r = checked_walk(
                &mut world,
                &cfg,
                Vec3::new(0.0, 0.0, 0.0),
                0.0,
                right(run),
                150,
            );
            println!(
                "jamb {label}: end=({:.2},{:.3},{:.2}) max_up={:.3} max_down={:.3} rev={}",
                r.end.x, r.end.y, r.end.z, r.vertical.max_up, r.vertical.max_down, r.vertical.reversals
            );
            assert!(
                r.end.x > 4.6,
                "jamb {label}: the capsule did not get past the post (x {:.2})",
                r.end.x
            );
            assert!(
                approx(r.end.y, H + offset, 0.05),
                "jamb {label}: feet {:.3}, expected on the step top",
                r.end.y
            );
            assert!(
                r.vertical.max_up <= 0.06 && r.vertical.max_down <= 0.04,
                "jamb {label}: up {:.3} down {:.3}",
                r.vertical.max_up,
                r.vertical.max_down
            );
        }
    }

    /// Protrusion beside the path at head height (a bracket over the step
    /// edge, 0.20 m to the side): the head ray misses it, the capsule volume
    /// does not.
    #[test]
    fn side_protrusion_at_head_height_is_not_entered() {
        const H: f32 = 0.18;
        let bracket = box_between(Vec3::new(4.0, 1.45, 0.20), Vec3::new(4.6, 1.85, 0.48));
        for (label, speed, run) in [("walk", 4.4f32, false), ("run", 7.2, true)] {
            let cfg = gait_cfg(speed);
            let mut world = step_scene(4.0, H, &[bracket]);
            let r = checked_walk(
                &mut world,
                &cfg,
                Vec3::new(0.0, 0.0, 0.0),
                0.0,
                right(run),
                150,
            );
            println!(
                "head bracket {label}: end=({:.2},{:.3},{:.2}) max_up={:.3} rev={}",
                r.end.x, r.end.y, r.end.z, r.vertical.max_up, r.vertical.reversals
            );
            // The bracket is a real obstacle: the capsule stays before it (or
            // slides around it), it never enters it (checked every tick).
            assert!(
                r.end.x > 3.5,
                "head bracket {label}: capsule went backwards (x {:.2})",
                r.end.x
            );
        }
    }

    /// Waist-high rail across the path right at the step edge: the profile
    /// probe (from 0.40 m above the feet) never sees it, so the assist offers
    /// a step — the capsule volume must refuse it instead of entering the rail.
    #[test]
    fn waist_high_rail_blocks_the_step_assist() {
        const H: f32 = 0.18;
        let offset = PLAYER_CONTROLLER_OFFSET;
        let rail = box_between(Vec3::new(4.0, 0.98, -0.60), Vec3::new(4.1, 1.02, 0.60));
        for (label, speed, run) in [("walk", 4.4f32, false), ("run", 7.2, true)] {
            let cfg = gait_cfg(speed);
            let mut world = step_scene(4.0, H, &[rail]);
            let r = checked_walk(
                &mut world,
                &cfg,
                Vec3::new(0.0, 0.0, 0.0),
                0.0,
                right(run),
                150,
            );
            println!(
                "rail {label}: end=({:.3},{:.3},{:.2}) max_up={:.3} rev={}",
                r.end.x, r.end.y, r.end.z, r.vertical.max_up, r.vertical.reversals
            );
            assert!(
                r.end.x < 3.70,
                "rail {label}: capsule passed the rail (x {:.3})",
                r.end.x
            );
            assert!(
                r.end.y < H + offset + 0.05,
                "rail {label}: capsule climbed over the rail (feet {:.3})",
                r.end.y
            );
        }
    }

    /// Low lintel over the front edge of the step only (it starts 0.20 m ahead
    /// of the blocked capsule): the upward ray from the head never hits it,
    /// the rising capsule's shoulder does.
    #[test]
    fn low_lintel_over_the_front_edge_is_not_entered() {
        const H: f32 = 0.18;
        let lintel = box_between(Vec3::new(3.83, 1.86, -2.0), Vec3::new(6.0, 2.20, 2.0));
        for (label, speed, run) in [("walk", 4.4f32, false), ("run", 7.2, true)] {
            let cfg = gait_cfg(speed);
            let mut world = step_scene(4.0, H, &[lintel]);
            let r = checked_walk(
                &mut world,
                &cfg,
                Vec3::new(0.0, 0.0, 0.0),
                0.0,
                right(run),
                150,
            );
            println!(
                "lintel {label}: end=({:.3},{:.3},{:.2}) max_up={:.3} rev={}",
                r.end.x, r.end.y, r.end.z, r.vertical.max_up, r.vertical.reversals
            );
            assert!(
                r.end.x < 3.80,
                "lintel {label}: capsule passed the lintel (x {:.3})",
                r.end.x
            );
        }
    }

    /// Post standing on the floor at the step face between two lateral profile
    /// lines (`v = 0.11` and `v = 0.22`): the sampled profile never sees it, so
    /// the assist offers the step and its blocked-move fallback would place the
    /// capsule over the post — the capsule volume refuses it.
    #[test]
    fn protrusion_between_profile_lines_is_not_entered() {
        const H: f32 = 0.18;
        let offset = PLAYER_CONTROLLER_OFFSET;
        let bollard = box_between(Vec3::new(3.98, 0.0, 0.15), Vec3::new(4.06, 0.60, 0.19));
        for (label, speed, run) in [("walk", 4.4f32, false), ("run", 7.2, true)] {
            let cfg = gait_cfg(speed);
            let mut world = step_scene(4.0, H, &[bollard]);
            let r = checked_walk(
                &mut world,
                &cfg,
                Vec3::new(0.0, 0.0, 0.0),
                0.0,
                right(run),
                150,
            );
            println!(
                "bollard {label}: end=({:.3},{:.3},{:.2}) max_up={:.3} rev={}",
                r.end.x, r.end.y, r.end.z, r.vertical.max_up, r.vertical.reversals
            );
            // The post is a real obstacle: the capsule slides around it or stays
            // before it, it never intersects it (checked every tick).
            assert!(
                r.end.x > 3.5,
                "bollard {label}: capsule went backwards (x {:.3})",
                r.end.x
            );
            let _ = (offset, H);
        }
    }

    /// Another character's capsule standing on the step right in front of the
    /// player: the blocked-move fallback must not push the player's capsule
    /// into the other capsule.
    #[test]
    fn oncoming_character_capsule_is_not_entered() {
        const H: f32 = 0.18;
        for (label, speed, run) in [("walk", 4.4f32, false), ("run", 7.2, true)] {
            let cfg = gait_cfg(speed);
            let mut world = step_scene(4.0, H, &[]);
            // Standing character on the step top, 0.72 m ahead of the blocked
            // player position (its capsule surface is 0.02 m away).
            let other = {
                let feet = Vec3::new(4.35, H + 0.02, 0.0);
                let center = feet + Vec3::new(0.0, cfg.capsule_center_offset(), 0.0);
                let desc = player_character_desc(
                    &cfg,
                    PVec3::new(center.x, center.y, center.z),
                );
                let ch = world.create_character(&desc).unwrap();
                world.step(DT);
                ch
            };
            let r = checked_walk(
                &mut world,
                &cfg,
                Vec3::new(0.0, 0.0, 0.0),
                0.0,
                right(run),
                150,
            );
            let _ = world.remove_character(other);
            println!(
                "character {label}: end=({:.3},{:.3},{:.2}) max_up={:.3} rev={}",
                r.end.x, r.end.y, r.end.z, r.vertical.max_up, r.vertical.reversals
            );
            assert!(
                r.end.x < 3.80,
                "character {label}: capsule passed through the other capsule (x {:.3})",
                r.end.x
            );
        }
    }

    // -----------------------------------------------------------------------
    // Real-level geometry reproduction (factory `level.cform`)
    // -----------------------------------------------------------------------

    use gwe_assets_xray::CformMesh;
    use std::collections::HashMap;

    /// Root of the game data install for the real-level probes
    /// (`GWE_TEST_ROOT` overrides the default).
    fn real_root() -> String {
        std::env::var("GWE_TEST_ROOT").unwrap_or_else(|_| r"D:\Games\GlobalWarRust".to_string())
    }

    fn real_level_path(root: &str, level: &str) -> std::path::PathBuf {
        std::path::Path::new(root)
            .join("gamedata")
            .join("levels")
            .join(level)
            .join("level.cform")
    }

    fn real_load_root(root: &str, level: &str) -> Result<(CformMesh, RapierPhysicsWorld), String> {
        let path = real_level_path(root, level);
        let data = std::fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let mesh = CformMesh::parse(&data).map_err(|e| format!("parse {}: {e}", path.display()))?;
        if mesh.vertices.is_empty() || mesh.faces.is_empty() {
            return Err(format!("{}: no geometry", path.display()));
        }
        let mut remap = vec![u32::MAX; mesh.vertices.len()];
        let mut verts: Vec<PVec3> = Vec::with_capacity(mesh.vertices.len());
        let mut indices: Vec<[u32; 3]> = Vec::with_capacity(mesh.faces.len());
        for face in &mesh.faces {
            let mut tri = [0u32; 3];
            let mut ok = true;
            for (k, &vi) in face.v.iter().enumerate() {
                let Some(src) = mesh.vertices.get(vi as usize) else {
                    ok = false;
                    break;
                };
                if !(src[0].is_finite() && src[1].is_finite() && src[2].is_finite()) {
                    ok = false;
                    break;
                }
                let slot = &mut remap[vi as usize];
                if *slot == u32::MAX {
                    *slot = verts.len() as u32;
                    verts.push(PVec3::new(src[0], src[1], src[2]));
                }
                tri[k] = *slot;
            }
            if ok {
                indices.push(tri);
            }
        }
        let cfg = PlayerConfig::default();
        let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::trimesh(verts, indices))
                    .with_material(0.9, 0.0),
            )
            .map_err(|e| format!("trimesh body rejected: {e}"))?;
        world.step(DT);
        Ok((mesh, world))
    }

    #[derive(Clone, Copy, Debug)]
    struct RealRiser {
        x: f32,
        ymin: f32,
        z: f32,
        h: f32,
        dx: f32,
        dz: f32,
        ymax: f32,
    }

    #[derive(Clone, Debug)]
    struct RealCandidate {
        /// "stair" (multi-riser flight) or "edge" (single long step).
        kind: &'static str,
        cluster_n: usize,
        levels: usize,
        span_lat: f32,
        span_along: f32,
        /// First (lowest) riser face centre `(x, z)` and its bottom/top heights.
        x: f32,
        z: f32,
        ymin: f32,
        top: f32,
        riser_h: f32,
        /// Estimated tread depth of the first step (0 for `edge`).
        tread: f32,
        /// Horizontal climbing direction (unit, xz).
        dir: (f32, f32),
    }

    /// Scans the cform triangles for stair-like clusters: near-vertical riser
    /// faces 0.06..0.42 m tall with an upward tread triangle at their top
    /// within 0.6 m on the outward side, clustered within 1.5 m. Returns
    /// multi-level stair flights (all) plus a spread sample of long single
    /// step edges.
    fn real_scan_candidates(mesh: &CformMesh) -> Vec<RealCandidate> {
        const CELL: f32 = 1.0;
        let verts = &mesh.vertices;
        let mut treads: Vec<(f32, f32, f32)> = Vec::new();
        let mut risers: Vec<RealRiser> = Vec::new();
        for face in &mesh.faces {
            let (Some(a), Some(b), Some(c)) = (
                verts.get(face.v[0] as usize),
                verts.get(face.v[1] as usize),
                verts.get(face.v[2] as usize),
            ) else {
                continue;
            };
            let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let nx = e1[1] * e2[2] - e1[2] * e2[1];
            let ny = e1[2] * e2[0] - e1[0] * e2[2];
            let nz = e1[0] * e2[1] - e1[1] * e2[0];
            let len = (nx * nx + ny * ny + nz * nz).sqrt();
            if len < 1.0e-12 {
                continue;
            }
            let ny_n = ny / len;
            let cx = (a[0] + b[0] + c[0]) / 3.0;
            let cy = (a[1] + b[1] + c[1]) / 3.0;
            let cz = (a[2] + b[2] + c[2]) / 3.0;
            if ny_n > 0.75 {
                treads.push((cx, cy, cz));
                continue;
            }
            let ymin = a[1].min(b[1]).min(c[1]);
            let ymax = a[1].max(b[1]).max(c[1]);
            let yext = ymax - ymin;
            let hdiag = ((a[0].max(b[0]).max(c[0]) - a[0].min(b[0]).min(c[0])).powi(2)
                + (a[2].max(b[2]).max(c[2]) - a[2].min(b[2]).min(c[2])).powi(2))
            .sqrt();
            if ny_n.abs() < 0.3 && (0.06..=0.42).contains(&yext) && hdiag >= 0.15 {
                let hl = (nx * nx + nz * nz).sqrt();
                if hl > 1.0e-6 {
                    risers.push(RealRiser {
                        x: cx,
                        ymin,
                        z: cz,
                        h: yext,
                        dx: nx / hl,
                        dz: nz / hl,
                        ymax,
                    });
                }
            }
        }
        // Spatial grid of upward tread triangles by centroid cell.
        let mut grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        for (i, &(cx, _, cz)) in treads.iter().enumerate() {
            grid.entry(((cx / CELL).floor() as i32, (cz / CELL).floor() as i32))
                .or_default()
                .push(i as u32);
        }
        // Keep risers whose outward side has an upward tread at their top.
        let mut kept: Vec<RealRiser> = Vec::new();
        for r in &risers {
            let top = r.ymax;
            let ix = (r.x / CELL).floor() as i32;
            let iz = (r.z / CELL).floor() as i32;
            let mut best: Option<f32> = None;
            for a in (ix - 1)..=(ix + 1) {
                for b in (iz - 1)..=(iz + 1) {
                    let Some(cell) = grid.get(&(a, b)) else {
                        continue;
                    };
                    for &ti in cell {
                        let (tx, ty, tz) = treads[ti as usize];
                        if (ty - top).abs() > 0.12 {
                            continue;
                        }
                        let dx = tx - r.x;
                        let dz = tz - r.z;
                        if dx * dx + dz * dz > 0.36 {
                            continue;
                        }
                        let sd = dx * r.dx + dz * r.dz;
                        // Outward normal points to the lower side: the tread
                        // at the top sits behind it (`sd` <= ~0).
                        if !(-0.55..=0.08).contains(&sd) {
                            continue;
                        }
                        let score = (dx * dx + dz * dz).sqrt() + (ty - top).abs();
                        if best.map_or(true, |b0| score < b0) {
                            best = Some(score);
                        }
                    }
                }
            }
            if best.is_some() {
                kept.push(RealRiser {
                    dx: -r.dx,
                    dz: -r.dz,
                    ..*r
                });
            }
        }
        // Cluster kept risers within 1.5 m (grid union-find).
        const LINK: f32 = 1.5;
        let mut cells: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        for (i, r) in kept.iter().enumerate() {
            cells
                .entry(((r.x / LINK).floor() as i32, (r.z / LINK).floor() as i32))
                .or_default()
                .push(i);
        }
        let mut parent: Vec<usize> = (0..kept.len()).collect();
        fn find(parent: &mut [usize], mut a: usize) -> usize {
            while parent[a] != a {
                parent[a] = parent[parent[a]];
                a = parent[a];
            }
            a
        }
        let keys: Vec<(i32, i32)> = cells.keys().copied().collect();
        for &(ix, iz) in &keys {
            let la = cells.get(&(ix, iz)).unwrap().clone();
            for dx in -1..=1 {
                for dz in -1..=1 {
                    let Some(lb) = cells.get(&(ix + dx, iz + dz)) else {
                        continue;
                    };
                    for &a in &la {
                        for &b in lb {
                            if b <= a {
                                continue;
                            }
                            let ra = &kept[a];
                            let rb = &kept[b];
                            let d2 = (ra.x - rb.x).powi(2)
                                + (ra.ymin - rb.ymin).powi(2)
                                + (ra.z - rb.z).powi(2);
                            if d2 <= LINK * LINK {
                                let (pa, pb) = (find(&mut parent, a), find(&mut parent, b));
                                if pa != pb {
                                    parent[pb] = pa;
                                }
                            }
                        }
                    }
                }
            }
        }
        let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
        for i in 0..kept.len() {
            let r = find(&mut parent, i);
            groups.entry(r).or_default().push(i);
        }
        let mut stairs: Vec<RealCandidate> = Vec::new();
        let mut edges: Vec<RealCandidate> = Vec::new();
        for pts in groups.values() {
            let n = pts.len();
            if !(2..=120).contains(&n) {
                continue;
            }
            let (mut mx, mut my, mut mz, mut mdx, mut mdz) = (0.0f32, 0.0, 0.0, 0.0, 0.0);
            for &i in pts {
                let r = &kept[i];
                mx += r.x;
                my += r.ymin;
                mz += r.z;
                mdx += r.dx;
                mdz += r.dz;
            }
            let inv = 1.0 / n as f32;
            let (cx, _cy, cz) = (mx * inv, my * inv, mz * inv);
            let dl = (mdx * mdx + mdz * mdz).sqrt();
            if dl < 0.5 {
                continue;
            }
            let (dmean_x, dmean_z) = (mdx / dl, mdz / dl);
            let aligned = pts
                .iter()
                .filter(|&&i| kept[i].dx * dmean_x + kept[i].dz * dmean_z > 0.85)
                .count();
            if (aligned as f32) < 0.85 * n as f32 {
                continue;
            }
            let (mut al_min, mut al_max) = (f32::MAX, f32::MIN);
            let (mut la_min, mut la_max) = (f32::MAX, f32::MIN);
            let (mut top_min, mut top_max) = (f32::MAX, f32::MIN);
            let (mut h_min, mut h_max) = (f32::MAX, f32::MIN);
            let mut tops: Vec<i32> = Vec::with_capacity(n);
            for &i in pts {
                let r = &kept[i];
                let rx = r.x - cx;
                let rz = r.z - cz;
                let al = rx * dmean_x + rz * dmean_z;
                let la = -rx * dmean_z + rz * dmean_x;
                al_min = al_min.min(al);
                al_max = al_max.max(al);
                la_min = la_min.min(la);
                la_max = la_max.max(la);
                top_min = top_min.min(r.ymax);
                top_max = top_max.max(r.ymax);
                h_min = h_min.min(r.h);
                h_max = h_max.max(r.h);
                tops.push((r.ymax / 0.05).round() as i32);
            }
            tops.sort_unstable();
            tops.dedup();
            let levels = tops.len();
            let span_along = al_max - al_min;
            let span_lat = la_max - la_min;
            let is_stair = n >= 3
                && (0.3..=6.0).contains(&span_along)
                && span_lat <= 4.0
                && top_max - top_min >= 0.12
                && h_min >= 0.06
                && h_max <= 0.43;
            let is_edge = !is_stair
                && n >= 4
                && span_along <= 0.6
                && span_lat <= 6.0
                && h_min >= 0.08
                && h_max <= 0.40
                && top_max - top_min <= 1.8;
            if !is_stair && !is_edge {
                continue;
            }
            // First (lowest) riser: average the bottom-level riser triangles.
            let (mut fx, mut fz, mut fy0, mut fymax) = (0.0f32, 0.0, 0.0, 0.0);
            let (mut fdx, mut fdz, mut cnt) = (0.0f32, 0.0, 0usize);
            let mut al1 = 0.0f32;
            for &i in pts {
                let r = &kept[i];
                if r.ymax <= top_min + 0.06 {
                    fx += r.x;
                    fz += r.z;
                    fy0 += r.ymin;
                    fymax += r.ymax;
                    fdx += r.dx;
                    fdz += r.dz;
                    let al = (r.x - cx) * dmean_x + (r.z - cz) * dmean_z;
                    al1 += al;
                    cnt += 1;
                }
            }
            if cnt == 0 {
                continue;
            }
            let ic = 1.0 / cnt as f32;
            let (fx, fz, fy0, fymax) = (fx * ic, fz * ic, fy0 * ic, fymax * ic);
            let fdl = (fdx * fdx + fdz * fdz).sqrt();
            let (dir_x, dir_z) = if fdl > 1.0e-3 {
                (fdx / fdl, fdz / fdl)
            } else {
                (dmean_x, dmean_z)
            };
            // Tread depth: distance to the next higher riser level.
            let mut next_top = f32::MAX;
            for &i in pts {
                let t = kept[i].ymax;
                if t > top_min + 0.05 && t < next_top {
                    next_top = t;
                }
            }
            let mut tread = 0.0f32;
            if next_top.is_finite() {
                let (mut al2, mut c2) = (0.0f32, 0usize);
                for &i in pts {
                    let r = &kept[i];
                    if r.ymax > top_min + 0.05 && r.ymax <= next_top + 0.06 {
                        al2 += (r.x - cx) * dmean_x + (r.z - cz) * dmean_z;
                        c2 += 1;
                    }
                }
                if c2 > 0 {
                    tread = (al2 / c2 as f32 - al1 * ic).max(0.0);
                }
            }
            let cand = RealCandidate {
                kind: if is_stair { "stair" } else { "edge" },
                cluster_n: n,
                levels,
                span_lat,
                span_along,
                x: fx,
                z: fz,
                ymin: fy0,
                top: fymax,
                riser_h: (fymax - fy0).max(0.0),
                tread,
                dir: (dir_x, dir_z),
            };
            if is_stair {
                stairs.push(cand);
            } else {
                edges.push(cand);
            }
        }
        stairs.sort_by(|a, b| {
            (a.z / 50.0)
                .floor()
                .partial_cmp(&(b.z / 50.0).floor())
                .unwrap()
                .then(a.x.partial_cmp(&b.x).unwrap())
                .then(a.z.partial_cmp(&b.z).unwrap())
        });
        edges.sort_by(|a, b| {
            ((a.x / 40.0).floor(), (a.z / 40.0).floor())
                .partial_cmp(&((b.x / 40.0).floor(), (b.z / 40.0).floor()))
                .unwrap()
                .then(a.x.partial_cmp(&b.x).unwrap())
                .then(a.z.partial_cmp(&b.z).unwrap())
        });
        // Spread sample of up to 36 edges over the map.
        let mut out = stairs;
        let stride = ((edges.len() + 35) / 36).max(1);
        for (i, e) in edges.into_iter().enumerate() {
            if i % stride == 0 {
                out.push(e);
            }
        }
        out
    }

    fn real_cast_down(
        world: &RapierPhysicsWorld,
        x: f32,
        y0: f32,
        z: f32,
        max_d: f32,
    ) -> Option<(f32, f32, PVec3)> {
        let hit = world.cast_ray_world(
            PVec3::new(x, y0, z),
            PVec3::new(0.0, -1.0, 0.0),
            max_d,
        );
        hit.hit
            .then_some((hit.point.y, hit.normal.y, hit.point))
    }

    /// Validates a candidate against the physics world and returns the feet
    /// position 1.2 m before the first riser on the lower floor.
    fn real_prepare(
        world: &RapierPhysicsWorld,
        c: &RealCandidate,
    ) -> Option<(Vec3, f32, f32)> {
        let dir = Vec3::new(c.dir.0, 0.0, c.dir.1);
        let spawn_x = c.x - dir.x * 1.2;
        let spawn_z = c.z - dir.z * 1.2;
        // Floor before the step.
        let mut floor_y = None;
        for (y0, max_d) in [(c.ymin + 0.6, 1.6), (c.ymin + 2.0, 4.0)] {
            if let Some((y, ny, _)) = real_cast_down(world, spawn_x, y0, spawn_z, max_d) {
                if ny > 0.65 && (y - c.ymin).abs() <= 0.3 {
                    floor_y = Some(y);
                    break;
                }
            }
        }
        let floor_y = floor_y?;
        // The 1.2 m approach must be free of obstacles above the feet.
        for u in [-0.95f32, -0.65, -0.35, -0.1] {
            let px = c.x + dir.x * u;
            let pz = c.z + dir.z * u;
            let (y, ny, _) = real_cast_down(world, px, floor_y + 0.42, pz, 0.9)?;
            if ny < 0.6 || y > floor_y + 0.38 || y < floor_y - 0.25 {
                return None;
            }
        }
        // A walkable tread must exist just behind the step face at the top.
        for u in [0.10f32, 0.20] {
            let px = c.x + dir.x * u;
            let pz = c.z + dir.z * u;
            let (y, ny, _) = real_cast_down(world, px, c.top + 0.20, pz, 0.7)?;
            if ny < 0.55 || (y - c.top).abs() > 0.14 {
                return None;
            }
        }
        // The capsule corridor (radius 0.35) must be clear of posts, railings
        // and walls at the face and first tread: otherwise the straight
        // approach is blocked by side geometry, not by the step, and the test
        // would measure a railing collision instead of the step assist.
        let side = Vec3::new(-dir.z, 0.0, dir.x);
        for u in [-0.8f32, -0.4, 0.0, 0.15, 0.30] {
            for v in [-0.30f32, -0.15, 0.0, 0.15, 0.30] {
                let px = c.x + dir.x * u + side.x * v;
                let pz = c.z + dir.z * u + side.z * v;
                if let Some((y, _, _)) = real_cast_down(world, px, floor_y + 1.5, pz, 1.7) {
                    if y > floor_y + 0.75 {
                        return None;
                    }
                }
            }
        }
        Some((Vec3::new(spawn_x, floor_y, spawn_z), c.dir.0, c.dir.1))
    }

    /// If a blocked capsule faces a climbable step (top within
    /// `max_step_height`), returns the step top height relative to the feet.
    fn real_climbable_step_top(
        world: &RapierPhysicsWorld,
        feet: Vec3,
        dir: Vec3,
        cfg: &PlayerConfig,
    ) -> Option<f32> {
        let origin = PVec3::new(feet.x, feet.y + 0.02, feet.z);
        // Only a step face the capsule is actually pressed against counts as
        // a block: a step still ~1 m ahead while accelerating from rest is not.
        let reach = cfg.capsule_radius + 0.12;
        let hit = world.cast_ray_world(origin, PVec3::new(dir.x, 0.0, dir.z), reach);
        if !hit.hit || hit.distance > cfg.capsule_radius + 0.10 {
            return None;
        }
        let fx = hit.point.x + dir.x * 0.06;
        let fz = hit.point.z + dir.z * 0.06;
        // Upward probe just behind the face: the first surface is the top.
        let up = world.cast_ray_world(
            PVec3::new(fx, feet.y + 0.01, fz),
            PVec3::new(0.0, 1.0, 0.0),
            cfg.max_step_height + 0.25,
        );
        if !up.hit {
            return None;
        }
        let rel = up.point.y - feet.y;
        if rel > 0.03 && rel <= cfg.max_step_height + 0.035 {
            Some(rel)
        } else {
            None
        }
    }

    /// Human-readable diagnostics of the step assist at one blocked tick.
    fn real_diagnose(
        world: &mut RapierPhysicsWorld,
        ch: CharacterId,
        cfg: &PlayerConfig,
        feet: Vec3,
        hv: Vec3,
        speed: f32,
    ) -> String {
        let offset = cfg.capsule_center_offset();
        let center = Vec3::new(feet.x, feet.y + offset, feet.z);
        let h = horizontal_part(hv);
        let dir = if h.length_squared() > 1.0e-8 {
            h.normalize()
        } else {
            Vec3::new(1.0, 0.0, 0.0)
        };
        let adv = h.length() * DT;
        let q = StepQuery {
            center,
            dir,
            advance: adv,
            plan_advance: adv.max(speed * DT),
            half_height: cfg.capsule_half_height,
            radius: cfg.capsule_radius,
            feet_y: feet.y,
            max_step_height: cfg.max_step_height,
            max_rise: cfg.step_rise_speed * DT,
            clearance: PLAYER_CONTROLLER_OFFSET,
        };
        // Profile diagnostics mirror `step_assist`.
        let origin_y = feet.y + cfg.max_step_height + 0.05;
        let drop = cfg.max_step_height + 0.45;
        let side = Vec3::new(-dir.z, 0.0, dir.x);
        let plan = q.plan_advance.max(q.advance);
        let ticks = lookahead_ticks(q.max_step_height, q.max_rise);
        let reach = ticks as f32 * plan + cfg.capsule_radius;
        let contact = cfg.capsule_radius + adv;
        let budget = profile_budget(cfg.capsule_radius, -cfg.capsule_radius, reach, contact)
            .expect("diagnostic query fits the profile budget");
        let (prof, assist, above) = {
            let mut back = RapierPlayerPhysics {
                world: &mut *world,
                character: ch,
            };
            let mut probe = Probe {
                physics: &mut back,
                center,
                dir,
                side,
                origin_y,
                drop,
            };
            let prof =
                sample_profile(&mut probe, &q, -cfg.capsule_radius, reach, contact, &budget);
            let assist = step_assist(&mut back, &q);
            let head = center + Vec3::new(0.0, cfg.capsule_half_height + cfg.capsule_radius, 0.0);
            let above = back.obstacle_above(head, cfg.max_step_height + 0.1);
            (prof, assist, above)
        };
        let step_hi = feet.y + cfg.max_step_height + STEP_HEIGHT_EPS;
        let mut too_high: Vec<(f32, f32, f32)> = prof
            .all
            .iter()
            .filter(|&&(u, _, hh)| u <= cfg.capsule_radius + 0.02 && hh > step_hi)
            .map(|&(u, v, hh)| (u, v, hh - feet.y))
            .collect();
        too_high.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        let mut tops_rel: Vec<(f32, f32, f32)> = prof
            .tops
            .iter()
            .map(|&(u, v, hh)| (u, v, hh - feet.y))
            .collect();
        tops_rel.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        let mut lane0: Vec<(f32, f32)> = prof
            .all
            .iter()
            .filter(|&&(u, v, _)| v.abs() < 0.005 && u >= -0.05)
            .map(|&(u, _, hh)| (u, hh - feet.y))
            .collect();
        lane0.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        lane0.truncate(40);
        let mut s = String::new();
        s.push_str(&format!(
            "assist={assist:?} adv={adv:.4} plan={:.4} dir=({:.2},{:.2}) prof_all={} tops={} too_high={} above={above:?}\n      lane0(u,h-feet)={:?}\n      too_high_pts(u,v,h-feet)={:?}\n      tops(u,v,h-feet)={:?}",
            q.plan_advance,
            dir.x,
            dir.z,
            prof.all.len(),
            prof.tops.len(),
            prof.too_high,
            &lane0[..],
            &too_high[..too_high.len().min(4)],
            &tops_rel[..tops_rel.len().min(6)]
        ));
        // Local heights ahead on the five lanes (from feet + max_step + 0.08).
        s.push_str("\n      lanes (h-feet at u=-0.30..1.14 step 0.12):");
        for &v in &[-0.30f32, -0.15, 0.0, 0.15, 0.30] {
            s.push_str(&format!("\n        v={v:+.2}:"));
            for k in 0..=12 {
                let u = -0.30 + k as f32 * 0.12;
                let p = center + dir * u + side * v;
                let hit = world.cast_ray_world(
                    PVec3::new(p.x, feet.y + cfg.max_step_height + 0.08, p.z),
                    PVec3::new(0.0, -1.0, 0.0),
                    0.9,
                );
                if hit.hit {
                    s.push_str(&format!(" {:+.2}", hit.point.y - feet.y));
                } else {
                    s.push_str("  --");
                }
            }
        }
        s
    }

    struct RealPassResult {
        blocked: bool,
        blocked_tick: usize,
        blocked_advance: f32,
        blocked_step_rel: f32,
        max_up: f32,
        max_down: f32,
        max_abs_dy: f32,
        reversals: u32,
        grounded_end: bool,
        end_feet: Vec3,
        diag: Option<String>,
        dip_diag: Option<String>,
        dips: Vec<(usize, f32)>,
    }

    fn real_sim_pass(
        world: &mut RapierPhysicsWorld,
        cfg: &PlayerConfig,
        feet: Vec3,
        yaw: f32,
        dir: Vec3,
        run: bool,
        ticks: usize,
        travel_limit: f32,
        verbose: bool,
    ) -> Option<RealPassResult> {
        let offset = cfg.capsule_center_offset();
        let spawn_feet = feet + Vec3::new(0.0, 0.03, 0.0);
        let center = spawn_feet + Vec3::new(0.0, offset, 0.0);
        let desc = player_character_desc(cfg, PVec3::new(center.x, center.y, center.z));
        let ch = world.create_character(&desc).ok()?;
        world.step(DT);
        let mut ctrl = PlayerController::new(spawn_feet, *cfg);
        ctrl.player.yaw = yaw;
        for _ in 0..30 {
            tick(&mut ctrl, world, ch, &PlayerInput::default());
        }
        if !ctrl.player.grounded || (ctrl.player.position.y - feet.y).abs() > 0.4 {
            let _ = world.remove_character(ch);
            return None;
        }
        let input = PlayerInput {
            forward: 1.0,
            run,
            ..Default::default()
        };
        let speed = wish_velocity(yaw, &input, cfg).length();
        let start = ctrl.player.position;
        let mut vertical = Vertical::new(start.y);
        let mut max_abs_dy = 0.0f32;
        let mut blocked = false;
        let mut blocked_tick = 0usize;
        let mut blocked_advance = 0.0f32;
        let mut blocked_step_rel = 0.0f32;
        let mut streak = 0usize;
        let mut diag = None;
        let mut dip_diag: Option<String> = None;
        let mut dips: Vec<(usize, f32)> = Vec::new();
        let mut traveled = 0.0f32;
        for i in 0..ticks {
            let before = ctrl.player.position;
            let before_hv = ctrl.player.horizontal_velocity;
            tick(&mut ctrl, world, ch, &input);
            let after = ctrl.player.position;
            vertical.push(after.y);
            let dy_i = after.y - before.y;
            if dy_i < -0.005 && dips.len() < 12 {
                if verbose && dip_diag.is_none() {
                    dip_diag = Some(real_diagnose(world, ch, cfg, before, before_hv, speed));
                }
                dips.push((i, dy_i));
            }
            max_abs_dy = max_abs_dy.max(dy_i.abs());
            let al = (after.x - before.x) * dir.x + (after.z - before.z) * dir.z;
            traveled += al;
            // A steep staircase that is slower than the wish speed because the
            // smooth vertical-rise budget (`step_rise_speed`, ~3.4 m/s) caps
            // the climb is rate-limited, not blocked: only count a blocked
            // tick when the capsule is not rising at that cap.
            let rising_at_cap = dy_i >= 0.9 * (cfg.step_rise_speed * DT);
            if al < 0.8 * speed * DT && !rising_at_cap {
                streak += 1;
                if streak >= 2 && !blocked {
                    if let Some(rel) = real_climbable_step_top(world, after, dir, cfg) {
                        blocked = true;
                        blocked_tick = i;
                        blocked_advance = al;
                        blocked_step_rel = rel;
                        if verbose {
                            diag = Some(real_diagnose(
                                world, ch, cfg, before, before_hv, speed,
                            ));
                        }
                    }
                }
            } else {
                streak = 0;
            }
            // Stop once the candidate stairs/ledge has been crossed: geometry
            // further along the straight line is unrelated to the step under
            // test (and often a wall or different terrain).
            if traveled > travel_limit {
                break;
            }
        }
        let out = RealPassResult {
            blocked,
            blocked_tick,
            blocked_advance,
            blocked_step_rel,
            max_up: vertical.max_up,
            max_down: vertical.max_down,
            max_abs_dy,
            reversals: vertical.reversals,
            grounded_end: ctrl.player.grounded,
            end_feet: ctrl.player.position,
            diag,
            dip_diag,
            dips,
        };
        let _ = world.remove_character(ch);
        Some(out)
    }

    /// Real-level repro over `factory/level.cform`: scans stair-like clusters,
    /// places the player 1.2 m before the first riser and walks/runs 3 s at
    /// 60 Hz. Prints every stumble (blocked at a climbable step, per-tick
    /// |dy| > 0.065 m, or > 1 vertical reversal) with its local profile and
    /// the step-assist state; ignored by default.
    #[test]
    #[ignore = "real level scan: run with --ignored --nocapture"]
    fn real_level_factory_step_candidates() {
        let root = real_root();
        let path = real_level_path(&root, "factory");
        if !path.exists() {
            eprintln!("skip: {} is not present", path.display());
            return;
        }
        let (mesh, mut world) = real_load_root(&root, "factory").expect("load factory cform");
        let t0 = std::time::Instant::now();
        let cands = real_scan_candidates(&mesh);
        let stairs = cands.iter().filter(|c| c.kind == "stair").count();
        println!(
            "scanned {} faces: {} candidates ({} stair clusters, {} edge clusters) in {:.2} s",
            mesh.faces.len(),
            cands.len(),
            stairs,
            cands.len() - stairs,
            t0.elapsed().as_secs_f32()
        );
        let cfg = PlayerConfig::default();
        let mut prepared = 0usize;
        let mut skipped = 0usize;
        let mut failures = 0usize;
        let mut fail_walk = 0usize;
        let mut fail_run = 0usize;
        let mut blocked_fail = 0usize;
        let mut dy_fail = 0usize;
        let mut rev_fail = 0usize;
        for (idx, c) in cands.iter().enumerate() {
            let Some((feet, dx, dz)) = real_prepare(&world, c) else {
                skipped += 1;
                continue;
            };
            prepared += 1;
            let dir = Vec3::new(dx, 0.0, dz);
            let yaw = (-dir.x).atan2(-dir.z);
            let travel_limit = 1.2 + c.span_along.max(0.4) + 1.0;
            for (label, run) in [("walk", false), ("run", true)] {
                let Some(r) = real_sim_pass(
                    &mut world,
                    &cfg,
                    feet,
                    yaw,
                    dir,
                    run,
                    180,
                    travel_limit,
                    true,
                ) else {
                    println!(
                        "  #{idx} {} {}: unstable spawn at ({:.2}, {:.2}, {:.2}), skipped",
                        c.kind, label, feet.x, feet.y, feet.z
                    );
                    continue;
                };
                let dy_bad = r.max_abs_dy > 0.065;
                let rev_bad = r.reversals > 1;
                if !(r.blocked || dy_bad || rev_bad) {
                    continue;
                }
                failures += 1;
                if run {
                    fail_run += 1;
                } else {
                    fail_walk += 1;
                }
                if r.blocked {
                    blocked_fail += 1;
                }
                if dy_bad {
                    dy_fail += 1;
                }
                if rev_bad {
                    rev_fail += 1;
                }
                println!(
                    "FAIL #{idx} {} {} n={} lv={} at ({:.2},{:.2},{:.2}) y0={:.2} top={:.2} h={:.3} tread={:.2} dir=({:.2},{:.2}) lat={:.2} along={:.2}:\n  blocked={} tick={} advance={:.4} (wish*dt={:.4}) step_top_rel={:.3} max_up={:.3} max_down={:.3} max|dy|={:.3} reversals={} grounded={} end=({:.2},{:.2},{:.2})",
                    c.kind,
                    label,
                    c.cluster_n,
                    c.levels,
                    c.x,
                    c.ymin,
                    c.z,
                    c.ymin,
                    c.top,
                    c.riser_h,
                    c.tread,
                    c.dir.0,
                    c.dir.1,
                    c.span_lat,
                    c.span_along,
                    r.blocked,
                    r.blocked_tick,
                    r.blocked_advance,
                    wish_velocity(yaw, &PlayerInput { forward: 1.0, run, ..Default::default() }, &cfg).length() * DT,
                    r.blocked_step_rel,
                    r.max_up,
                    r.max_down,
                    r.max_abs_dy,
                    r.reversals,
                    r.grounded_end,
                    r.end_feet.x,
                    r.end_feet.y,
                    r.end_feet.z,
                );
                if let Some(d) = &r.diag {
                    println!("  {d}");
                }
                if !r.dips.is_empty() {
                    println!("  dips(tick,dy)={:?}", r.dips);
                    if let Some(d) = &r.dip_diag {
                        println!("  dip_diag: {d}");
                    }
                }
            }
        }
        println!(
            "SUMMARY factory: candidates={} prepared={} skipped={} pass_failures={} (walk={} run={}; blocked_at_step={} |dy|>0.065={} reversals>1={})",
            cands.len(),
            prepared,
            skipped,
            failures,
            fail_walk,
            fail_run,
            blocked_fail,
            dy_fail,
            rev_fail
        );
        assert_eq!(
            failures, 0,
            "{failures} real-level step pass(es) stumbled (see FAIL lines above)"
        );
    }

    // -----------------------------------------------------------------------
    // Plan 71 M1: bounded profile grid and request budget
    // -----------------------------------------------------------------------

    /// Physics mock for the profile budget tests: counts the rays the profile
    /// asks for and fails the test as soon as more than `max_rays` are
    /// requested (plan 71 M1: the budget is checked before any query).
    struct RayCountingPhysics {
        rays: usize,
        max_rays: usize,
    }

    impl PlayerPhysics for RayCountingPhysics {
        fn move_character(&mut self, _desired: Vec3, _dt: f32) -> Result<MoveOutcome, String> {
            unreachable!("profile budget test does not move the capsule")
        }

        fn jump(&mut self) -> Result<bool, String> {
            unreachable!("profile budget test does not jump")
        }

        fn surface_below(&mut self, _origin: Vec3, _max_distance: f32) -> Option<f32> {
            self.rays += 1;
            assert!(
                self.rays <= self.max_rays,
                "profile requested {} rays (budget {})",
                self.rays,
                self.max_rays
            );
            Some(0.0)
        }

        fn obstacle_above(&mut self, _origin: Vec3, _max_distance: f32) -> Option<f32> {
            self.rays += 1;
            assert!(
                self.rays <= self.max_rays,
                "profile requested {} rays (budget {})",
                self.rays,
                self.max_rays
            );
            None
        }
    }

    fn stock_query(cfg: &PlayerConfig) -> StepQuery {
        let plan = cfg.walk_speed * DT;
        StepQuery {
            center: Vec3::new(0.0, cfg.capsule_center_offset(), 0.0),
            dir: Vec3::new(1.0, 0.0, 0.0),
            advance: plan,
            plan_advance: plan,
            half_height: cfg.capsule_half_height,
            radius: cfg.capsule_radius,
            feet_y: 0.0,
            max_step_height: cfg.max_step_height,
            max_rise: cfg.step_rise_speed * DT,
            clearance: PLAYER_CONTROLLER_OFFSET,
        }
    }

    /// Boundary evaluation of the profile budget without allocating a grid or
    /// querying physics (plan 71 M1): the stock profile fits without
    /// truncation, extreme spans and non-finite ranges are refused before any
    /// sample can be built.
    #[test]
    fn profile_budget_bounds_samples_and_rays_without_allocation() {
        // Stock walking profile: radius 0.35, 8-tick look-ahead at 4.4 m/s.
        let walk = profile_budget(0.35, -0.35, 0.9367, 0.4233).expect("stock walk profile fits");
        assert_eq!(walk.lines, 7);
        assert_eq!(walk.samples_per_line, 34);
        assert_eq!(walk.samples, 34 * 7);
        assert_eq!(walk.rays, 7 * (34 + RISER_REFINE as usize * 33) + 1);
        assert!(walk.samples <= MAX_PROFILE_SAMPLES);
        assert!(walk.rays >= 238 && walk.rays <= MAX_PROFILE_RAYS);
        // Stock running profile (wish speed 7.2 m/s, same 8-tick horizon).
        let run = profile_budget(0.35, -0.35, 1.31, 0.47).expect("stock run profile fits");
        assert_eq!(run.samples, 280);
        assert!(run.rays <= MAX_PROFILE_RAYS);
        // A taller step (10-tick horizon, 0.7 m) still fits the budget.
        assert!(profile_budget(0.35, -0.35, 1.55, 0.47).is_ok());
        // A narrow capsule keeps fewer lateral sample lines.
        let narrow = profile_budget(0.1, -0.1, 0.5, 0.2).expect("narrow capsule fits");
        assert!(narrow.lines < 7 && narrow.samples <= MAX_PROFILE_SAMPLES);
        // Extreme speed/acceleration: the span is finite but the sample
        // request is refused (1e6 m look-ahead would be millions of samples).
        let huge = profile_budget(0.35, -0.35, 1.0e6, 1.0e5).expect_err("huge span must fail");
        assert!(
            matches!(huge, ProfileBudgetError::TooManySamples { .. }),
            "{huge:?}"
        );
        assert!(huge.message().contains("samples"), "{}", huge.message());
        // Samples still fit, but the worst-case ray count (every pair a
        // refined riser) exceeds the ray budget.
        let rays = profile_budget(0.35, -0.35, 7.02, 1.183).expect_err("ray limit");
        assert!(
            matches!(rays, ProfileBudgetError::TooManyRays { .. }),
            "{rays:?}"
        );
        assert!(rays.message().contains("rays"), "{}", rays.message());
        // Non-finite and degenerate ranges are refused, never converted.
        for (r, lo, hi, contact) in [
            (0.35, -0.35, f32::INFINITY, 0.4),
            (0.35, -0.35, f32::NAN, 0.4),
            (0.35, -0.35, 0.5, f32::INFINITY),
            (0.35, -0.35, 0.5, f32::NAN),
            (0.0, -0.35, 0.5, 0.4),
            (f32::NAN, -0.35, 0.5, 0.4),
            (0.35, 0.5, 0.5, 0.5),
            (0.35, 0.5, 0.4, 0.45),
        ] {
            assert_eq!(
                profile_budget(r, lo, hi, contact),
                Err(ProfileBudgetError::InvalidRange),
                "budget({r}, {lo}, {hi}, {contact})"
            );
        }
    }

    /// The look-ahead horizon is clamped for extreme rise budgets without
    /// converting a non-finite or overflowing quotient to `usize` (plan 71
    /// M1): a near-zero `step_rise_speed` cannot panic or saturate.
    #[test]
    fn lookahead_ticks_is_bounded_for_extreme_inputs() {
        let cfg = PlayerConfig::default();
        let rise = cfg.step_rise_speed * DT;
        assert_eq!(lookahead_ticks(cfg.max_step_height, rise), 8);
        assert_eq!(lookahead_ticks(0.35, rise * 20.0), 2);
        assert_eq!(lookahead_ticks(0.35, 0.2), 3);
        assert_eq!(lookahead_ticks(0.35, rise * 0.1), MAX_LOOKAHEAD_TICKS);
        assert_eq!(lookahead_ticks(0.35, f32::MIN_POSITIVE), MAX_LOOKAHEAD_TICKS);
        assert_eq!(lookahead_ticks(0.35, 0.0), 2);
        assert_eq!(lookahead_ticks(0.35, -1.0), 2);
        assert_eq!(lookahead_ticks(0.35, f32::NAN), 2);
        assert_eq!(lookahead_ticks(f32::INFINITY, rise), 2);
    }

    /// An over-budget (extreme profile) request is refused before any sample
    /// vector is built or any ray is cast, records the reason in the
    /// diagnostics counter and falls back to the normal controller move (plan
    /// 71 M1); a stock profile still passes within the budget.
    #[test]
    fn step_assist_refuses_extreme_profile_before_any_ray() {
        let cfg = PlayerConfig::default();
        let base = stock_query(&cfg);
        // Extreme look-ahead (a synthetic huge speed/acceleration profile).
        let huge = StepQuery {
            plan_advance: 1.0e5,
            ..base
        };
        let before = local_refusals();
        let mut phys = RayCountingPhysics {
            rays: 0,
            max_rays: MAX_PROFILE_RAYS,
        };
        assert!(
            step_assist(&mut phys, &huge).is_none(),
            "over-budget assist must be skipped"
        );
        assert_eq!(phys.rays, 0, "the budget must be checked before any ray");
        assert!(local_refusals() > before, "refusal counter must increase");
        assert!(last_budget_refusal().is_some(), "refusal reason must be kept");

        // The repeated (blocked-move) fallback obeys the same budget.
        let before = local_refusals();
        let huge_move = StepQuery {
            advance: 1.0e5,
            plan_advance: 1.0e5,
            ..base
        };
        assert!(
            step_translation(&mut phys, &huge_move).is_none(),
            "over-budget fallback must be skipped"
        );
        assert_eq!(phys.rays, 0, "the fallback budget must precede any ray");
        assert!(local_refusals() > before, "fallback refusal must be counted");

        // Non-finite queries are refused before the budget, without a ray.
        let nan = StepQuery {
            advance: f32::NAN,
            plan_advance: f32::NAN,
            ..base
        };
        assert!(step_assist(&mut phys, &nan).is_none());
        assert!(step_translation(&mut phys, &nan).is_none());
        assert_eq!(phys.rays, 0);

        // A stock profile is not truncated: within the ray budget.
        let before = local_refusals();
        let mut phys = RayCountingPhysics {
            rays: 0,
            max_rays: MAX_PROFILE_RAYS,
        };
        assert!(
            step_assist(&mut phys, &base).is_some(),
            "stock profile must pass the budget"
        );
        assert!(
            phys.rays > 0 && phys.rays <= MAX_PROFILE_RAYS,
            "stock profile rays {}",
            phys.rays
        );
        assert_eq!(local_refusals(), before);
    }

    /// An extreme but valid profile (huge speed and acceleration) running in
    /// the real controller: the reachable look-ahead forecast and the profile
    /// budget keep every tick bounded, the capsule stays on the normal
    /// controller path (no direct placement through an unchecked span) and
    /// never passes a solid wall (plan 71 M1).
    #[test]
    fn extreme_profile_stays_bounded_and_does_not_pass_a_wall() {
        let mut cfg = PlayerConfig::default();
        cfg.walk_speed = 100.0;
        cfg.run_speed = 100.0;
        cfg.sprint_speed = 100.0;
        cfg.ground_accel = 1.0e9;
        // The profile itself is inside the shared validation ranges: the
        // step budget is what protects the tick.
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());

        let mut world = world_with_ground();
        let (wall_center, wall_half) =
            box_between(Vec3::new(1.5, 0.0, -4.0), Vec3::new(2.0, 3.0, 4.0));
        add_box(&mut world, wall_center, wall_half);
        let (mut ctrl, ch) = player_at_pos(&mut world, &cfg, Vec3::new(0.0, 0.0, 0.0), 0.0);
        settle(&mut ctrl, &mut world, ch);
        let input = PlayerInput {
            strafe: 1.0,
            ..Default::default()
        };
        let before = local_refusals();
        let mut peak_rays = 0usize;
        let mut placed = 0usize;
        for _ in 0..20 {
            let (rays, places) = {
                let mut counting = CountingPhysics {
                    inner: RapierPlayerPhysics {
                        world: &mut world,
                        character: ch,
                    },
                    clears: 0,
                    rays: 0,
                    places: 0,
                };
                let out = ctrl
                    .apply(&input, DT, &mut counting)
                    .expect("extreme profile apply stays Ok");
                assert!(out.position.is_finite(), "non-finite position {:?}", out.position);
                (counting.rays, counting.places)
            };
            world.step(DT);
            peak_rays = peak_rays.max(rays);
            placed += places;
            assert!(
                peak_rays <= MAX_PROFILE_RAYS,
                "a tick requested {peak_rays} profile rays"
            );
            assert!(
                ctrl.player.position.x < 1.5,
                "capsule passed through the wall: x = {:.3}",
                ctrl.player.position.x
            );
        }
        assert!(
            local_refusals() > before,
            "the extreme profile must hit the profile budget"
        );
        assert!(ctrl.player.position.is_finite());
        println!(
            "extreme profile: {} budget refusal(s), peak profile rays/tick {peak_rays}, direct placements {placed}",
            local_refusals() - before
        );
    }

    /// The look-ahead forecast uses the *reachable* speed, not the wish speed
    /// (plan 71 M1): a huge speed with the stock acceleration from a
    /// standstill cannot demand an unbounded look-ahead on the first tick.
    #[test]
    fn lookahead_forecast_limits_plan_by_reachable_acceleration() {
        let mut cfg = PlayerConfig::default();
        cfg.walk_speed = 100.0;
        cfg.run_speed = 100.0;
        cfg.sprint_speed = 100.0;
        assert!(cfg.validate().is_ok(), "{:?}", cfg.validate());
        let mut world = world_with_ground();
        let (mut ctrl, ch) = player_at_pos(&mut world, &cfg, Vec3::new(0.0, 0.0, 0.0), 0.0);
        settle(&mut ctrl, &mut world, ch);
        let input = PlayerInput {
            strafe: 1.0,
            ..Default::default()
        };
        let before = local_refusals();
        let rays = {
            let mut counting = CountingPhysics {
                inner: RapierPlayerPhysics {
                    world: &mut world,
                    character: ch,
                },
                clears: 0,
                rays: 0,
                places: 0,
            };
            ctrl.apply(&input, DT, &mut counting).expect("apply");
            counting.rays
        };
        assert_eq!(
            local_refusals(),
            before,
            "a reachable first-tick forecast must fit the profile budget"
        );
        assert!(
            rays > 0 && rays <= MAX_PROFILE_RAYS,
            "first tick requested {rays} profile rays"
        );
    }
}
