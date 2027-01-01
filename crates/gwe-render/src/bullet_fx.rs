//! Bullet visual FX render core: tracers, muzzle flashes and bullet impacts.
//!
//! CPU-side pools with fixed hard caps (`TRACER_MAX` / `FLASH_MAX` /
//! `IMPACT_MAX`) preallocated once: push / advance / clear never allocate and
//! the pools never grow past their caps. Each view shares one vertex list
//! between additive lights (tracers, muzzle flashes, sparks) and a trailing
//! back-to-front alpha batch of dust and muzzle smoke. Both test depth
//! without writing it. A shot reuses its flash slot for the smoke phase.
//!
//! Defaults are empty pools with `enabled = true`: nothing is built, no draw
//! call is recorded and the frame is bit-identical to one without the system.
//! The future Shot / Bullet Manager feeds the pools via [`BulletFx::push_tracer`],
//! [`BulletFx::push_muzzle_flash`] and [`BulletFx::push_impact`], advances the
//! ages by the frame `dt` ([`BulletFx::advance`]) and clears them on reload
//! ([`BulletFx::clear`]). Nothing here touches the network or the save.
//!
//! Vertex layout (11 floats / 44 B, matches `bullet_fx.wgsl`): `pos.xyz`
//! (world), `uv.xy` (ribbon: `x` across `-1..1`, `y` `0` tail .. `1` head;
//! billboards both `-1..1`), `color.rgba` (`rgb` tint, `a` faded intensity),
//! `misc.xy` (`x` kind `0` tracer / `1` flash / `2` impact / `4` smoke, `y`
//! ribbon/head flag, signed flash shape, dust/sparks flag or smoke phase).

/// Floats per bullet FX vertex (`pos.xyz`, `uv`, `color.rgba`, `misc.xy`).
pub const BULLET_FX_VERTEX_FLOATS: usize = 11;
/// Stride of one bullet FX vertex in bytes (`bullet_fx.wgsl` layout).
pub const BULLET_FX_VERTEX_STRIDE: u32 = (BULLET_FX_VERTEX_FLOATS * 4) as u32;
/// Size of the per-view bullet FX uniform (`view_proj` + reserved params).
pub const BULLET_FX_UNIFORM_BYTES: u64 = 80;
/// Hard cap of live tracers per frame (the pool never grows past this).
pub const TRACER_MAX: usize = 128;
/// Hard cap of live muzzle flashes per frame.
pub const FLASH_MAX: usize = 64;
/// Hard cap of live bullet impacts per frame.
pub const IMPACT_MAX: usize = 128;
/// Maximum bullet FX quads built for one view per frame (sum of the pool caps).
pub const BULLET_FX_MAX_QUADS: usize = TRACER_MAX + FLASH_MAX + IMPACT_MAX;

/// Tracer width clamp / default in metres (full ribbon width).
pub const TRACER_WIDTH_MIN: f32 = 0.004;
pub const TRACER_WIDTH_MAX: f32 = 0.5;
pub const TRACER_DEFAULT_WIDTH: f32 = 0.05;
/// Tracer life clamp / default in seconds.
pub const TRACER_LIFE_MIN: f32 = 0.02;
pub const TRACER_LIFE_MAX: f32 = 3.0;
pub const TRACER_DEFAULT_LIFE: f32 = 0.08;
/// Tracer speed clamp / default in m/s.
pub const TRACER_SPEED_MIN: f32 = 1.0;
pub const TRACER_SPEED_MAX: f32 = 5000.0;
pub const TRACER_DEFAULT_SPEED: f32 = 350.0;
/// Default warm tracer colour (linear RGB).
pub const TRACER_DEFAULT_COLOR: [f32; 3] = [1.0, 0.78, 0.42];
/// Muzzle flash size clamp / default (full billboard width, metres).
pub const FLASH_SIZE_MIN: f32 = 0.02;
pub const FLASH_SIZE_MAX: f32 = 3.0;
pub const FLASH_DEFAULT_SIZE: f32 = 0.35;
/// Muzzle flash life clamp / default in seconds (very brief).
pub const FLASH_LIFE_MIN: f32 = 0.01;
pub const FLASH_LIFE_MAX: f32 = 1.0;
pub const FLASH_DEFAULT_LIFE: f32 = 0.06;
/// Default muzzle flash colour (linear RGB).
pub const FLASH_DEFAULT_COLOR: [f32; 3] = [1.0, 0.84, 0.56];
/// A directional flare gives up its quad to smoke when the light expires.
const SMOKE_LIFE: f32 = 0.22;
const SMOKE_MAX_PER_VIEW: usize = 16;
/// Impact billboard size clamp / default (metres).
pub const IMPACT_SIZE_MIN: f32 = 0.02;
pub const IMPACT_SIZE_MAX: f32 = 3.0;
pub const IMPACT_DEFAULT_SIZE: f32 = 0.3;
/// Impact life clamp / default in seconds.
pub const IMPACT_LIFE_MIN: f32 = 0.02;
pub const IMPACT_LIFE_MAX: f32 = 2.0;
pub const IMPACT_DEFAULT_LIFE: f32 = 0.25;
/// Default impact tint (neutral dust / sparks highlight).
pub const IMPACT_DEFAULT_COLOR: [f32; 3] = [0.78, 0.72, 0.62];

/// Shape kind written to `misc.x` (matches `bullet_fx.wgsl`).
const KIND_TRACER: f32 = 0.0;
const KIND_FLASH: f32 = 1.0;
const KIND_IMPACT: f32 = 2.0;
const KIND_SMOKE: f32 = 4.0; // 3 is the laser dot.

/// One flying tracer: `start -> end` segment, head moved by `speed * age`,
/// visible ribbon spans `tail -> head`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tracer {
    /// Spawn position of the bullet (muzzle).
    pub start: [f32; 3],
    /// Nominal impact / end point of the segment.
    pub end: [f32; 3],
    /// Bullet speed in m/s (clamped; non-finite / `<= 0` -> default).
    pub speed: f32,
    /// Full ribbon width in metres (clamped, scaled by `tracer_width_scale`).
    pub width: f32,
    /// Linear RGB tint.
    pub color: [f32; 3],
    /// Lifetime in seconds (clamped, scaled); non-finite / `<= 0` is rejected.
    pub life: f32,
    /// Trail length behind the head in metres; `0` draws the whole path from `start`.
    pub trail: f32,
    /// Optional max path length in metres (`<= 0` / non-finite = full `start..end`).
    pub max_range: f32,
    /// Seconds since spawn.
    pub age: f32,
    /// Deterministic jitter seed assigned by the pool at spawn (caller value ignored).
    pub seed: u32,
}

impl Tracer {
    /// Tracer from `start` to `end` with defaults: speed 350 m/s, width 0.05 m,
    /// life 0.08 s, warm tint, `age = 0`.
    pub fn new(start: [f32; 3], end: [f32; 3]) -> Self {
        Self {
            start,
            end,
            speed: TRACER_DEFAULT_SPEED,
            width: TRACER_DEFAULT_WIDTH,
            color: TRACER_DEFAULT_COLOR,
            life: TRACER_DEFAULT_LIFE,
            trail: 0.0,
            max_range: 0.0,
            age: 0.0,
            seed: 0,
        }
    }
}

impl Default for Tracer {
    fn default() -> Self {
        Self::new([0.0, 0.0, 0.0], [0.0, 0.0, 1.0])
    }
}

/// One muzzle event (brief additive flare, then smoke for a directional shot).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MuzzleFlash {
    /// World position of the muzzle.
    pub pos: [f32; 3],
    /// Barrel direction (zero / non-finite = no offset; centre is lifted
    /// `size * 0.25` along it).
    pub direction: [f32; 3],
    /// Full billboard width in metres (clamped, scaled by `flash_size_scale`).
    pub size: f32,
    /// Light lifetime in seconds (clamped); non-finite / `<= 0` is rejected.
    pub life: f32,
    /// Linear RGB tint.
    pub color: [f32; 3],
    /// Seconds since spawn.
    pub age: f32,
    /// Shot seed, or zero to use the pool's deterministic flash sequence.
    pub seed: u32,
}

impl MuzzleFlash {
    /// Muzzle flash at `pos` along `direction` with defaults (`size 0.35` m,
    /// `life 0.06` s, warm white, `age = 0`).
    pub fn new(pos: [f32; 3], direction: [f32; 3]) -> Self {
        Self {
            pos,
            direction,
            size: FLASH_DEFAULT_SIZE,
            life: FLASH_DEFAULT_LIFE,
            color: FLASH_DEFAULT_COLOR,
            age: 0.0,
            seed: 0,
        }
    }
}

impl Default for MuzzleFlash {
    fn default() -> Self {
        Self::new([0.0, 0.0, 0.0], [0.0, 0.0, 1.0])
    }
}

/// Impact visual variant (dust puff vs metal / stone sparks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImpactKind {
    /// Expanding, translucent dust puff tinted by the surface colour.
    Dust,
    /// Brighter radial sparks with a hot core.
    Sparks,
}

mod marks;
pub use marks::MarkMaterial;
pub(crate) use marks::MARK_MAX;

/// One bullet impact billboard at a hit point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImpactFx {
    /// Hit position on the surface (world metres).
    pub pos: [f32; 3],
    /// Surface normal (zero / non-finite -> `+Y`), also the initial ejecta direction.
    pub normal: [f32; 3],
    /// Full billboard width in metres (clamped, scaled by `impact_size_scale`).
    pub size: f32,
    /// Lifetime in seconds (clamped); non-finite / `<= 0` is rejected.
    pub life: f32,
    /// Surface / material tint (linear RGB).
    pub color: [f32; 3],
    /// Seconds since spawn.
    pub age: f32,
    /// Dust puff or sparks.
    pub kind: ImpactKind,
    /// Only static contacts with a measured normal may leave a mark.
    pub mark: Option<MarkMaterial>,
    /// Deterministic jitter seed assigned by the pool at spawn.
    pub seed: u32,
}

impl ImpactFx {
    /// Dust impact at `pos` with normal `normal` and surface tint `color`
    /// (`size 0.3` m, `life 0.25` s, `age = 0`).
    pub fn new(pos: [f32; 3], normal: [f32; 3], color: [f32; 3]) -> Self {
        Self {
            pos,
            normal,
            size: IMPACT_DEFAULT_SIZE,
            life: IMPACT_DEFAULT_LIFE,
            color,
            age: 0.0,
            kind: ImpactKind::Dust,
            mark: None,
            seed: 0,
        }
    }
}

impl Default for ImpactFx {
    fn default() -> Self {
        Self::new([0.0, 0.0, 0.0], [0.0, 1.0, 0.0], IMPACT_DEFAULT_COLOR)
    }
}

/// Bullet visual FX settings. [`Default`] = `enabled = true`, unit scales and
/// the hard pool caps with empty pools (bit-identical frame). Sanitized:
/// non-finite scales -> `1.0`, scales clamped `0.1..=4.0`, `max_*` clamped to
/// the hard caps (`0` disables that pool).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BulletFxSettings {
    /// Master switch (`false` = no pushes, no builds, no draw call).
    pub enabled: bool,
    /// Tracer width multiplier applied at spawn (`0.1..=4.0`).
    pub tracer_width_scale: f32,
    /// Tracer lifetime multiplier applied at spawn (`0.1..=4.0`).
    pub tracer_lifetime_scale: f32,
    /// Muzzle flash size multiplier applied at spawn (`0.1..=4.0`).
    pub flash_size_scale: f32,
    /// Impact size multiplier applied at spawn (`0.1..=4.0`).
    pub impact_size_scale: f32,
    /// Live tracer cap (`0..=TRACER_MAX`).
    pub max_tracers: u32,
    /// Live muzzle flash cap (`0..=FLASH_MAX`).
    pub max_flashes: u32,
    /// Live impact cap (`0..=IMPACT_MAX`).
    pub max_impacts: u32,
}

impl Default for BulletFxSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            tracer_width_scale: 1.0,
            tracer_lifetime_scale: 1.0,
            flash_size_scale: 1.0,
            impact_size_scale: 1.0,
            max_tracers: TRACER_MAX as u32,
            max_flashes: FLASH_MAX as u32,
            max_impacts: IMPACT_MAX as u32,
        }
    }
}

impl BulletFxSettings {
    /// Clamps every field into its valid range (non-finite scales -> `1.0`).
    pub fn sanitized(&self) -> Self {
        let scale = |v: f32| if v.is_finite() { v.clamp(0.1, 4.0) } else { 1.0 };
        Self {
            enabled: self.enabled,
            tracer_width_scale: scale(self.tracer_width_scale),
            tracer_lifetime_scale: scale(self.tracer_lifetime_scale),
            flash_size_scale: scale(self.flash_size_scale),
            impact_size_scale: scale(self.impact_size_scale),
            max_tracers: self.max_tracers.min(TRACER_MAX as u32),
            max_flashes: self.max_flashes.min(FLASH_MAX as u32),
            max_impacts: self.max_impacts.min(IMPACT_MAX as u32),
        }
    }

    /// `true` when the master switch is on.
    pub fn active(&self) -> bool {
        self.enabled
    }
}

// ---------------------------------------------------------------------------
// CPU reference math
// ---------------------------------------------------------------------------

fn finite3(p: [f32; 3]) -> bool {
    p[0].is_finite() && p[1].is_finite() && p[2].is_finite()
}
fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn scale3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}
fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn length(a: [f32; 3]) -> f32 {
    (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt()
}
fn normalize_or(a: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    if !finite3(a) {
        return fallback;
    }
    let l = length(a);
    if l > 1e-6 && l.is_finite() {
        [a[0] / l, a[1] / l, a[2] / l]
    } else {
        fallback
    }
}
/// Direction and length of `start -> end` (`+Z`, 0 for a degenerate segment).
fn segment(start: [f32; 3], end: [f32; 3]) -> ([f32; 3], f32) {
    if !finite3(start) || !finite3(end) {
        return ([0.0, 0.0, 1.0], 0.0);
    }
    let d = sub(end, start);
    let l = length(d);
    if l > 1e-6 && l.is_finite() {
        ([d[0] / l, d[1] / l, d[2] / l], l)
    } else {
        ([0.0, 0.0, 1.0], 0.0)
    }
}

fn tracer_travel(start: [f32; 3], end: [f32; 3], speed: f32, age: f32) -> ([f32; 3], f32, f32) {
    let (dir, len) = segment(start, end);
    let travel = if len > 0.0 && speed.is_finite() && speed > 0.0 && age.is_finite() && age > 0.0 {
        (speed * age).min(len)
    } else {
        0.0
    };
    (dir, len, travel)
}

/// Head position of a tracer at `age` seconds: `start + dir * min(speed * age,
/// len)`. Non-finite / `age <= 0` / `speed <= 0` / degenerate segment -> `start`.
pub fn tracer_head(start: [f32; 3], end: [f32; 3], speed: f32, age: f32) -> [f32; 3] {
    let (dir, _, travel) = tracer_travel(start, end, speed, age);
    add(start, scale3(dir, travel))
}

/// Tail position of a tracer ribbon at `age` seconds. `trail` is the visible
/// length behind the head; `trail <= 0` / non-finite draws the whole travelled
/// path from `start`. Clamped to `0..=travel`.
pub fn tracer_tail(start: [f32; 3], end: [f32; 3], speed: f32, age: f32, trail: f32) -> [f32; 3] {
    let (dir, len, travel) = tracer_travel(start, end, speed, age);
    if len <= 0.0 {
        return start;
    }
    let trail_len = if trail.is_finite() && trail > 0.0 {
        trail.min(len)
    } else {
        len
    };
    add(start, scale3(dir, (travel - trail_len).clamp(0.0, len)))
}

fn fade(age: f32, life: f32, power: i32) -> f32 {
    if !age.is_finite() || !life.is_finite() || life <= 0.0 || age < 0.0 || age >= life {
        return 0.0;
    }
    (1.0 - (age / life).clamp(0.0, 1.0)).powi(power)
}

/// Tracer ribbon alpha: `(1 - age/life)^2` (1 -> 0.25 at mid -> 0).
pub fn tracer_alpha(age: f32, life: f32) -> f32 {
    fade(age, life, 2)
}
/// Muzzle flash alpha: fast fade `(1 - age/life)^3` (0.125 at mid).
pub fn flash_alpha(age: f32, life: f32) -> f32 {
    fade(age, life, 3)
}
/// Impact alpha: `(1 - age/life)^2` (0.25 at mid).
pub fn impact_alpha(age: f32, life: f32) -> f32 {
    fade(age, life, 2)
}

fn sanitize_color(c: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    let ch = |v: f32, d: f32| if v.is_finite() { v.clamp(0.0, 4.0) } else { d };
    [ch(c[0], fallback[0]), ch(c[1], fallback[1]), ch(c[2], fallback[2])]
}
fn sanitize_size(v: f32, default: f32, min: f32, max: f32, scale: f32) -> f32 {
    let base = if v.is_finite() { v } else { default };
    ((base.clamp(min, max)) * scale).clamp(min, max)
}
fn sanitize_life(v: f32, min: f32, max: f32, scale: f32) -> Option<f32> {
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    Some(((v.clamp(min, max)) * scale).clamp(min, max))
}
fn sanitize_age(age: f32) -> f32 {
    if age.is_finite() && age > 0.0 {
        age
    } else {
        0.0
    }
}
fn clamped_end(start: [f32; 3], end: [f32; 3], max_range: f32) -> [f32; 3] {
    if max_range.is_finite() && max_range > 0.0 {
        let (dir, len) = segment(start, end);
        if len > max_range {
            return add(start, scale3(dir, max_range));
        }
    }
    end
}
fn seed_roll(seed: u32) -> f32 {
    ((seed & 0xFFFF) as f32 / 65536.0) * std::f32::consts::TAU
}
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// World-space helper: the tracer end point after `max_range` clamping.
pub fn tracer_end(start: [f32; 3], end: [f32; 3], max_range: f32) -> [f32; 3] {
    clamped_end(start, end, max_range)
}

// ---------------------------------------------------------------------------
// Pools + deterministic update
// ---------------------------------------------------------------------------

/// CPU pools, settings and independent deterministic seed streams.
#[derive(Clone, Debug)]
pub struct BulletFx {
    settings: BulletFxSettings,
    tracers: Vec<Tracer>,
    flashes: Vec<MuzzleFlash>,
    impacts: Vec<ImpactFx>,
    marks: std::collections::VecDeque<marks::Mark>,
    tracer_sequence: u64,
    flash_sequence: u64,
    impact_sequence: u64,
}

impl Default for BulletFx {
    fn default() -> Self {
        Self::new()
    }
}

impl BulletFx {
    pub fn new() -> Self {
        Self {
            settings: BulletFxSettings::default(),
            tracers: Vec::with_capacity(TRACER_MAX),
            flashes: Vec::with_capacity(FLASH_MAX),
            impacts: Vec::with_capacity(IMPACT_MAX),
            marks: std::collections::VecDeque::with_capacity(MARK_MAX),
            tracer_sequence: 0,
            flash_sequence: 0,
            impact_sequence: 0,
        }
    }

    pub fn settings(&self) -> BulletFxSettings {
        self.settings
    }

    /// Applies sanitized settings; shrinking a `max_*` cap drops the oldest
    /// items of that pool. Disabling keeps the live items (not built/drawn).
    pub fn set_settings(&mut self, settings: BulletFxSettings) {
        self.settings = settings.sanitized();
        let (mt, mf, mi) = (
            self.settings.max_tracers as usize,
            self.settings.max_flashes as usize,
            self.settings.max_impacts as usize,
        );
        trim_oldest(&mut self.tracers, mt);
        trim_oldest(&mut self.flashes, mf);
        trim_oldest(&mut self.impacts, mi);
        self.trim_marks(mi.min(MARK_MAX));
    }

    // Disabling tracers cannot change the flare or sparks of the same shot.
    fn next_seed(sequence: &mut u64, salt: u64) -> u32 {
        *sequence = sequence.wrapping_add(1);
        ((splitmix64(*sequence ^ salt) >> 16) as u32) | 1
    }

    /// Spawns one tracer. Rejects (`false`): non-finite `start` / `end`, life
    /// non-finite / `<= 0`, degenerate segment, `age >= life`, disabled
    /// settings or zero cap. Other scalars are sanitized / clamped (see the
    /// field docs) and `width` / `life` get the settings scales. A full pool
    /// drops its oldest tracer.
    pub fn push_tracer(&mut self, tracer: Tracer) -> bool {
        let s = self.settings;
        let cap = (s.max_tracers as usize).min(TRACER_MAX);
        if !s.enabled || cap == 0 || !finite3(tracer.start) || !finite3(tracer.end) {
            return false;
        }
        let Some(life) =
            sanitize_life(tracer.life, TRACER_LIFE_MIN, TRACER_LIFE_MAX, s.tracer_lifetime_scale)
        else {
            return false;
        };
        let (_, len) = segment(tracer.start, tracer.end);
        if len <= 1e-4 {
            return false;
        }
        let age = sanitize_age(tracer.age);
        if age >= life {
            return false;
        }
        let speed = if tracer.speed.is_finite() && tracer.speed > 0.0 {
            tracer.speed.clamp(TRACER_SPEED_MIN, TRACER_SPEED_MAX)
        } else {
            TRACER_DEFAULT_SPEED
        };
        let width = sanitize_size(
            tracer.width,
            TRACER_DEFAULT_WIDTH,
            TRACER_WIDTH_MIN,
            TRACER_WIDTH_MAX,
            s.tracer_width_scale,
        );
        let clamp_len = |v: f32| if v.is_finite() && v > 0.0 { v.min(len) } else { 0.0 };
        let seed = Self::next_seed(&mut self.tracer_sequence, 0xA5A5_5A5A);
        let item = Tracer {
            start: tracer.start,
            end: tracer.end,
            speed,
            width,
            color: sanitize_color(tracer.color, TRACER_DEFAULT_COLOR),
            life,
            trail: clamp_len(tracer.trail),
            max_range: clamp_len(tracer.max_range),
            age,
            seed,
        };
        push_capped(&mut self.tracers, cap, item);
        true
    }

    /// Spawns one muzzle flash. Rejects non-finite `pos`, invalid life,
    /// disabled settings or zero cap. `size` is sanitized / scaled, direction
    /// non-finite / zero becomes no offset, colour non-finite -> default.
    pub fn push_muzzle_flash(&mut self, flash: MuzzleFlash) -> bool {
        let s = self.settings;
        let cap = (s.max_flashes as usize).min(FLASH_MAX);
        if !s.enabled || cap == 0 || !finite3(flash.pos) {
            return false;
        }
        let Some(life) = sanitize_life(flash.life, FLASH_LIFE_MIN, FLASH_LIFE_MAX, 1.0) else {
            return false;
        };
        let age = sanitize_age(flash.age);
        if age >= life {
            return false;
        }
        let size = sanitize_size(
            flash.size,
            FLASH_DEFAULT_SIZE,
            FLASH_SIZE_MIN,
            FLASH_SIZE_MAX,
            s.flash_size_scale,
        );
        let direction = if finite3(flash.direction) && length(flash.direction) > 1e-6 {
            normalize_or(flash.direction, [0.0, 0.0, 0.0])
        } else {
            [0.0, 0.0, 0.0]
        };
        let seed = if flash.seed != 0 {
            flash.seed
        } else {
            Self::next_seed(&mut self.flash_sequence, 0xBB67_AE85)
        };
        let item = MuzzleFlash {
            pos: flash.pos,
            direction,
            size,
            life,
            color: sanitize_color(flash.color, FLASH_DEFAULT_COLOR),
            age,
            seed,
        };
        push_capped(&mut self.flashes, cap, item);
        true
    }

    /// Spawns one bullet impact. Rejects non-finite `pos`, invalid life,
    /// disabled settings or zero cap. `normal` non-finite / zero -> `+Y`,
    /// `size` sanitized / scaled, colour non-finite -> default.
    pub fn push_impact(&mut self, impact: ImpactFx) -> bool {
        let s = self.settings;
        let cap = (s.max_impacts as usize).min(IMPACT_MAX);
        if !s.enabled || cap == 0 || !finite3(impact.pos) {
            return false;
        }
        let Some(life) = sanitize_life(impact.life, IMPACT_LIFE_MIN, IMPACT_LIFE_MAX, 1.0) else {
            return false;
        };
        let age = sanitize_age(impact.age);
        if age >= life {
            return false;
        }
        let size = sanitize_size(
            impact.size,
            IMPACT_DEFAULT_SIZE,
            IMPACT_SIZE_MIN,
            IMPACT_SIZE_MAX,
            s.impact_size_scale,
        );
        let seed = Self::next_seed(&mut self.impact_sequence, 0x3C6E_F372);
        let item = ImpactFx {
            pos: impact.pos,
            normal: normalize_or(impact.normal, [0.0, 1.0, 0.0]),
            size,
            life,
            color: sanitize_color(impact.color, IMPACT_DEFAULT_COLOR),
            age,
            kind: impact.kind,
            mark: impact.mark,
            seed,
        };
        if let Some(material) = item.mark {
            if finite3(impact.normal) && length(impact.normal) > 1e-4 {
                self.add_mark(item, material, cap.min(MARK_MAX));
            }
        }
        push_capped(&mut self.impacts, cap, item);
        true
    }

    /// Advances every age by `dt` seconds. Directional flashes retain their
    /// original age for a short smoke phase, even on a large time step.
    /// Non-finite / non-positive `dt` is ignored. In-place, order preserved.
    pub fn advance(&mut self, dt: f32) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        for t in &mut self.tracers {
            t.age += dt;
        }
        self.tracers.retain(|t| t.age < t.life);
        for f in &mut self.flashes {
            f.age += dt;
        }
        self.flashes.retain(|f| {
            f.age < f.life || (f.direction != [0.0; 3] && f.age < f.life + SMOKE_LIFE)
        });
        self.advance_marks(dt);
        for i in &mut self.impacts {
            i.age += dt;
        }
        self.impacts.retain(|i| i.age < i.life);
    }

    /// Drops every live item and resets the deterministic seed streams.
    pub fn clear(&mut self) {
        self.tracers.clear();
        self.flashes.clear();
        self.impacts.clear();
        self.marks.clear();
        self.tracer_sequence = 0;
        self.flash_sequence = 0;
        self.impact_sequence = 0;
    }

    /// `(tracers, flashes, impacts)` live counts. Smoke no longer emits light.
    pub fn counts(&self) -> (usize, usize, usize) {
        let lit = self.flashes.iter().filter(|f| f.age < f.life).count();
        (self.tracers.len(), lit, self.impacts.len())
    }

    /// `true` when no item is alive.
    pub fn is_empty(&self) -> bool {
        self.tracers.is_empty() && self.flashes.is_empty() && self.impacts.is_empty() && self.marks.is_empty()
    }

    pub fn tracers(&self) -> &[Tracer] {
        &self.tracers
    }
    /// Muzzle events including the smoke phase (`age >= life`).
    pub fn flashes(&self) -> &[MuzzleFlash] {
        &self.flashes
    }
    pub fn impacts(&self) -> &[ImpactFx] {
        &self.impacts
    }

    /// Builds the per-view vertex list of the live items as seen from
    /// `cam_pos` (`quads * 4 * BULLET_FX_VERTEX_FLOATS` floats, `0` = no draw).
    /// Deterministic: same pool contents + camera -> identical vertices.
    pub fn build_vertices(&self, out: &mut Vec<f32>, cam_pos: [f32; 3]) -> u32 {
        build_bullet_fx_vertices(
            out,
            &self.tracers,
            &self.flashes,
            &self.impacts,
            self.settings.enabled,
            cam_pos,
        )
    }
}

fn trim_oldest<T>(pool: &mut Vec<T>, cap: usize) {
    if pool.len() > cap {
        let excess = pool.len() - cap;
        pool.drain(0..excess);
    }
}

fn push_capped<T>(pool: &mut Vec<T>, cap: usize, item: T) {
    if pool.len() >= cap {
        let excess = pool.len() + 1 - cap;
        pool.drain(0..excess);
    }
    pool.push(item);
}

// ---------------------------------------------------------------------------
// CPU vertex builder (camera-facing ribbons / billboards)
// ---------------------------------------------------------------------------

/// Half-width vector of a camera-facing ribbon quad seen from `cam`;
/// fallback when looking along the segment: perpendicular to world up / `+Z`.
fn ribbon_side(tail: [f32; 3], head: [f32; 3], cam: [f32; 3], half_width: f32) -> [f32; 3] {
    let (dir, len) = segment(tail, head);
    if len <= 1e-6 {
        return [half_width, 0.0, 0.0];
    }
    let mid = scale3(add(tail, head), 0.5);
    let to_cam = normalize_or(sub(cam, mid), [0.0, 0.0, 1.0]);
    let mut side = cross(dir, to_cam);
    if length(side) <= 1e-4 {
        side = cross(dir, [0.0, 1.0, 0.0]);
        if length(side) <= 1e-4 {
            side = cross(dir, [0.0, 0.0, 1.0]);
        }
        if length(side) <= 1e-4 {
            side = [1.0, 0.0, 0.0];
        }
    }
    scale3(normalize_or(side, [1.0, 0.0, 0.0]), half_width)
}

/// Camera-facing billboard basis at `center` seen from `cam`, rolled by `roll`.
/// World `+Y` is the up hint; a vertical view falls back to `+Z` / `+X`.
pub(crate) fn billboard_axes(center: [f32; 3], cam: [f32; 3], roll: f32) -> ([f32; 3], [f32; 3]) {
    let to_cam = normalize_or(sub(cam, center), [0.0, 0.0, 1.0]);
    let mut right = cross([0.0, 1.0, 0.0], to_cam);
    if length(right) <= 1e-4 {
        right = cross([0.0, 0.0, 1.0], to_cam);
    }
    if length(right) <= 1e-4 {
        right = cross([1.0, 0.0, 0.0], to_cam);
    }
    let right = normalize_or(right, [1.0, 0.0, 0.0]);
    let up = normalize_or(cross(to_cam, right), [0.0, 1.0, 0.0]);
    if roll.is_finite() && roll != 0.0 {
        let (s, c) = roll.sin_cos();
        (
            add(scale3(right, c), scale3(up, s)),
            sub(scale3(up, c), scale3(right, s)),
        )
    } else {
        (right, up)
    }
}

/// Appends four vertices in the shared quad index order (`0,1,2` / `2,1,3`).
fn push_quad(
    out: &mut Vec<f32>,
    p: [[f32; 3]; 4],
    uv: [[f32; 2]; 4],
    color: [f32; 4],
    misc: [f32; 2],
) {
    for i in 0..4 {
        out.extend_from_slice(&[
            p[i][0], p[i][1], p[i][2], uv[i][0], uv[i][1], color[0], color[1], color[2], color[3],
            misc[0], misc[1],
        ]);
    }
}

pub(crate) fn push_billboard(
    out: &mut Vec<f32>,
    center: [f32; 3],
    axes: ([f32; 3], [f32; 3]),
    half: f32,
    color: [f32; 4],
    misc: [f32; 2],
) {
    let r = scale3(axes.0, half);
    let u = scale3(axes.1, half);
    let p = [
        sub(sub(center, r), u),
        add(sub(center, r), u),
        sub(add(center, r), u),
        add(add(center, r), u),
    ];
    let uv = [[-1.0, -1.0], [-1.0, 1.0], [1.0, -1.0], [1.0, 1.0]];
    push_quad(out, p, uv, color, misc);
}

/// Animated tongues use the existing depth-tested additive soft sprite.
/// Place them before translucent smoke without evicting combat effects.
pub(crate) fn campfire_quads(
    out: &mut Vec<f32>,
    dust: u32,
    lamps: &[[f32; 8]],
    eye: [f32; 3],
    time: f32,
) -> u32 {
    const STRIDE: usize = BULLET_FX_VERTEX_FLOATS * 4;
    let start = out.len();
    let mut budget = BULLET_FX_MAX_QUADS.saturating_sub(start / STRIDE).min(96);
    for &[x, y, z, ..] in lamps {
        let dx = eye[0] - x;
        let dz = eye[2] - z;
        let d2 = dx * dx + dz * dz;
        let dist = d2 + (eye[1] - y).powi(2);
        if dist > 55.0 * 55.0 || budget == 0 { continue; }
        let count = if dist < 225.0 { 14 } else { 5 };
        let inv = d2.max(0.001).sqrt().recip();
        let right = if d2 < 0.001 { [1., 0., 0.] } else { [dz * inv, 0., -dx * inv] };
        let seed = x * 1.7 + z * 0.73;
        for i in 0..count.min(budget) {
            let angle = seed + i as f32 * 2.4;
            let (s, c) = angle.sin_cos();
            let phase = time * (6.0 + 1.6 * s) + angle;
            let radius = 0.055 * (i as f32).sqrt();
            let base = [x + radius * c, y - 0.43, z + radius * s];
            let h = (0.62 - radius * 1.6) * (1.0 + 0.25 * phase.sin());
            let tip = add(base, [0.07 * (phase * 1.7).sin(), h, 0.065 * phase.cos()]);
            let wide = scale3(right, 0.145);
            let narrow = scale3(right, 0.022);
            push_quad(out, [sub(base, wide), sub(tip, narrow), add(base, wide), add(tip, narrow)],
                [[-1., -0.65], [-1., 1.], [1., -0.65], [1., 1.]],
                [1.65, 0.27 + 0.12 * s, 0.018, 0.70], [KIND_TRACER, 1.]);
            budget -= 1;
        }
    }
    let added = out.len() - start;
    if added > 0 && dust > 0 {
        out[start - dust as usize * STRIDE..].rotate_right(added);
    }
    (added / STRIDE) as u32
}

#[test]
fn campfire_quads_preserve_smoke_and_budget() {
    let stride = BULLET_FX_VERTEX_FLOATS * 4;
    let mut out = vec![7.; stride];
    let lamps = [[0.; 8]; 64];
    assert_eq!(campfire_quads(&mut out, 1, &lamps, [100.; 3], 0.), 0);
    assert_eq!(campfire_quads(&mut out, 1, &lamps, [0.; 3], 1.), 96);
    assert!(out.iter().all(|v| v.is_finite()));
    assert!(out[out.len()-stride..].iter().all(|&v| v == 7.));
    out.resize(stride * BULLET_FX_MAX_QUADS, 0.);
    assert_eq!(campfire_quads(&mut out, 1, &lamps, [0.; 3], 2.), 0);
}

/// Builds one view's vertex list: additive tracers, flashes and sparks,
/// then alpha-blended dust and smoke from far to near. `out` is cleared first and receives at most
/// `BULLET_FX_MAX_QUADS * 4 * BULLET_FX_VERTEX_FLOATS` floats (reuses its
/// capacity: no per-frame allocation after warm-up). Returns the quad count
/// (`0` = no draw). Expired items, fully faded dust and zero-length
/// ribbons (tracer at `age = 0`) are skipped.
pub fn build_bullet_fx_vertices(
    out: &mut Vec<f32>,
    tracers: &[Tracer],
    flashes: &[MuzzleFlash],
    impacts: &[ImpactFx],
    enabled: bool,
    cam_pos: [f32; 3],
) -> u32 {
    build_batches(out, tracers, flashes, impacts, enabled, cam_pos, None, [0.0; 3], false).0
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CloudIndex {
    Dust(usize),
    Smoke(usize),
}

/// Returns (total quads, trailing alpha quads). A position-only caller gets
/// radial sorting. The renderer supplies the view axis for true eye depth.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_batches(
    out: &mut Vec<f32>,
    tracers: &[Tracer],
    flashes: &[MuzzleFlash],
    impacts: &[ImpactFx],
    enabled: bool,
    cam_pos: [f32; 3],
    forward: Option<[f32; 3]>,
    wind: [f32; 3],
    material_profiles: bool,
) -> (u32, u32) {
    out.clear();
    if !enabled || !finite3(cam_pos) {
        return (0, 0);
    }
    let mut quads = 0usize;

    for t in tracers {
        if quads >= BULLET_FX_MAX_QUADS {
            break;
        }
        if !finite3(t.start) || !finite3(t.end) || t.age >= t.life || t.life <= 0.0 {
            continue;
        }
        let alpha = tracer_alpha(t.age, t.life);
        if alpha <= 1e-4 {
            continue;
        }
        let end = clamped_end(t.start, t.end, t.max_range);
        let head = tracer_head(t.start, end, t.speed, t.age);
        let tail = tracer_tail(t.start, end, t.speed, t.age, t.trail);
        if length(sub(head, tail)) <= 1e-4 {
            continue;
        }
        // Compare the apparent trail length with its width at the head.
        // Project onto the plane through the head facing the eye. This
        // ratio is independent of viewport resolution and vertical FOV.
        let eye_tail = sub(tail, cam_pos);
        let (axis, depth) = segment(cam_pos, head);
        let tail_depth = eye_tail[0] * axis[0] + eye_tail[1] * axis[1] + eye_tail[2] * axis[2];
        if depth > t.width && tail_depth >= 0.0
            && length(cross(eye_tail, axis)) * depth <= t.width * tail_depth
        {
            // One soft spot at the real head depth, never an extra quad.
            push_billboard(
                out, head, billboard_axes(head, cam_pos, 0.0), t.width * 0.5,
                [t.color[0], t.color[1], t.color[2], alpha], [KIND_TRACER, 1.0],
            );
            quads += 1;
            continue;
        }
        let side = ribbon_side(tail, head, cam_pos, t.width * 0.5);
        let p = [sub(tail, side), add(tail, side), sub(head, side), add(head, side)];
        let uv = [[-1.0, 0.0], [1.0, 0.0], [-1.0, 1.0], [1.0, 1.0]];
        push_quad(out, p, uv, [t.color[0], t.color[1], t.color[2], alpha], [KIND_TRACER, 0.0]);
        quads += 1;
    }

    #[derive(Clone, Copy, Default)]
    struct SmokeCandidate {
        distance: f32,
        index: usize,
        extinction: f32,
        center: [f32; 3],
        depth: f32,
    }
    let mut smoke = [SmokeCandidate::default(); FLASH_MAX];
    let mut candidates = 0;
    for (index, f) in flashes.iter().enumerate() {
        if quads >= BULLET_FX_MAX_QUADS {
            break;
        }
        if !finite3(f.pos) || !f.life.is_finite() || f.life <= 0.0 || !f.age.is_finite() {
            continue;
        }
        if f.age >= f.life {
            if candidates < FLASH_MAX && f.age > f.life && f.age < f.life + SMOKE_LIFE
                && f.direction != [0.0; 3]
            {
                let center = smoke_center(f, wind);
                let delta = sub(center, cam_pos);
                let distance = length(delta);
                let depth = view_depth(delta, forward);
                if (0.25..32.0).contains(&distance) && depth > 0.0 {
                    // Faded shots must not displace visible smoke from the view budget.
                    let t = (f.age - f.life) / SMOKE_LIFE;
                    let near = ((distance - 0.25) / 0.35).clamp(0.0, 1.0);
                    let far = ((32.0 - distance) / 12.0).clamp(0.0, 1.0);
                    let extinction = smoke_extinction(t) * near * far;
                    if extinction <= 1e-4 {
                        continue;
                    }
                    smoke[candidates] = SmokeCandidate {
                        distance, index, extinction, center, depth,
                    };
                    candidates += 1;
                }
            }
            continue;
        }
        let alpha = flash_alpha(f.age, f.life);
        if alpha <= 1e-4 {
            continue;
        }
        let dir = normalize_or(f.direction, [0.0, 0.0, 0.0]);
        let center = add(f.pos, scale3(dir, f.size * 0.25));
        // Low bits roll the flare, high bits vary its outline and energy.
        // Squeeze across the projected barrel. The unnormalized cross
        // product goes smoothly to zero when looking down the bore.
        let (right, up) = billboard_axes(center, cam_pos, seed_roll(f.seed));
        let across = cross(dir, cross(right, up));
        let squeeze = |v: [f32; 3]| {
            let dot = v[0] * across[0] + v[1] * across[1] + v[2] * across[2];
            sub(v, scale3(across, 0.38 * dot))
        };
        let shape = (f.seed >> 16) as f32 * (2.0 / 65535.0) - 1.0;
        push_billboard(
            out,
            center,
            (squeeze(right), squeeze(up)),
            f.size * 0.5,
            [f.color[0], f.color[1], f.color[2], alpha],
            [KIND_FLASH, shape],
        );
        quads += 1;
    }

    if impacts.is_empty() && candidates == 0 {
        return (quads as u32, 0);
    }

    // Sort only clouds, never mutate the pool (the next view has a different
    // eye). The public slice builder can receive more than IMPACT_MAX hits.
    let mut order = [(0.0_f32, CloudIndex::Dust(0)); BULLET_FX_MAX_QUADS];
    let mut dust = 0;
    for (index, i) in impacts.iter().enumerate() {
        if quads >= BULLET_FX_MAX_QUADS {
            break;
        }
        let alpha = impact_alpha(i.age, i.life);
        if !finite3(i.pos) || alpha <= 1e-4 {
            continue;
        }
        match i.kind {
            ImpactKind::Sparks => {
                let n = normalize_or(i.normal, [0.0, 1.0, 0.0]);
                let phase = i.age / i.life;
                let profile = impact_profile(i, material_profiles);
                let center = add(i.pos, scale3(n, i.size * (0.12 + profile.travel * phase)));
                push_billboard(
                    out,
                    center,
                    impact_axes(i, center, cam_pos, profile.aspect, phase * profile.spin),
                    i.size * (0.5 + phase * profile.growth),
                    [i.color[0], i.color[1], i.color[2], alpha],
                    [KIND_IMPACT, 1.0],
                );
            }
            ImpactKind::Dust => {
                let delta = sub(dust_center(i, impact_profile(i, material_profiles).travel), cam_pos);
                order[dust] = (view_depth(delta, forward), CloudIndex::Dust(index));
                dust += 1;
            }
        }
        quads += 1;
    }

    // Contacts get priority. In a crowd keep the nearest smoke, then sort
    // it together with dust by eye depth. Select without allocating.
    let keep = candidates.min(SMOKE_MAX_PER_VIEW).min(BULLET_FX_MAX_QUADS - quads);
    if candidates > keep {
        smoke[..candidates].select_nth_unstable_by(keep, |a, b| {
            a.distance.total_cmp(&b.distance).then_with(|| a.index.cmp(&b.index))
        });
        smoke[..keep].sort_unstable_by_key(|candidate| candidate.index);
    }
    for (slot, candidate) in smoke[..keep].iter().enumerate() {
        order[dust + slot] = (candidate.depth, CloudIndex::Smoke(slot));
    }
    let order = &mut order[..dust + keep];
    order.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let additive = quads - dust;
    let mut visible = 0;
    for &(_, source) in order.iter() {
        let index = match source {
            CloudIndex::Dust(index) => index,
            CloudIndex::Smoke(index) => {
                let c = smoke[index];
                push_smoke(out, &flashes[c.index], cam_pos, c.center, c.distance, c.extinction);
                visible += 1;
                continue;
            }
        };
        let i = &impacts[index];
        let center = dust_center(i, impact_profile(i, material_profiles).travel);
        let phase = i.age / i.life;
        let expansion = phase * (2.0 - phase);
        let profile = impact_profile(i, material_profiles);
        let width = i.size * (0.65 + (0.95 + profile.growth) * expansion);
        // Fade when the eye enters the cloud to avoid a full-screen veil.
        let near = (length(sub(center, cam_pos)) / width.max(IMPACT_SIZE_MIN) - 0.25).clamp(0.0, 1.0);
        let opacity = (1.0 - phase) * near;
        if opacity <= 1e-4 {
            continue;
        }
        visible += 1;
        push_billboard(
            out,
            center,
            impact_axes(i, center, cam_pos, profile.aspect, phase * profile.spin),
            width * 0.5,
            [i.color[0], i.color[1], i.color[2], opacity],
            [KIND_IMPACT, 0.0],
        );
    }

    ((additive + visible) as u32, visible as u32)
}

/// Sample env.wgsl attenuation once per visible plume. Smoke scatters
/// from every direction, so there is no surface normal factor.
pub(crate) fn light_smoke(
    vertices: &mut [f32],
    lamps: &[[f32; 8]],
    blocked: impl Fn(usize, glam::Vec3) -> bool,
    torch: Option<(glam::Vec3, glam::Vec3)>,
    flashes: &[MuzzleFlash],
) {
    use glam::Vec3;
    const N: usize = BULLET_FX_VERTEX_FLOATS;
    let smooth = |lo: f32, hi: f32, x: f32| {
        let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    let active_flashes = flashes.iter().filter(|f| f.age >= 0.0 && f.age < f.life);
    for quad in vertices.chunks_exact_mut(4 * N) {
        if quad[9] != KIND_SMOKE {
            continue;
        }
        let center = (Vec3::from_slice(quad) + Vec3::from_slice(&quad[3 * N..])) * 0.5;
        let mut rgb = Vec3::ZERO;
        for flash in active_flashes.clone() {
            let distance2 = center.distance_squared(Vec3::from_array(flash.pos));
            let radius = (4.0 * flash.size).clamp(0.35, 1.5);
            let proximity = (1.0 - distance2 / (radius * radius)).max(0.0);
            let remaining = 1.0 - flash.age / flash.life;
            rgb += Vec3::from_array(flash.color) * (1.6 * proximity.powi(2) * remaining.powi(2));
        }
        for (i, lamp) in lamps.iter().take(crate::weather_visual::MAX_INDOOR_LAMPS).enumerate() {
            let d2 = center.distance_squared(Vec3::from_slice(lamp));
            let r2 = lamp[3] * lamp[3];
            if d2 < r2 && !blocked(i, center) {
                let fade = 1.0 - d2 / r2;
                rgb += Vec3::from_slice(&lamp[4..]) * fade * fade;
            }
        }
        if let Some((eye, dir)) = torch {
            let ray = center - eye;
            let d2 = ray.length_squared().max(0.0001);
            let angle = ray.dot(dir) / d2.sqrt();
            let beam = smooth(0.88, 0.99, angle) + 1.4 * smooth(0.974, 0.999, angle);
            let power = beam * (1.0 - smooth(400.0, 900.0, d2)) / (1.0 + 0.055 * d2);
            rgb += Vec3::new(1.0, 0.96, 0.86) * power;
        }
        // Preserve hue at the previous peak intensity. Two 12-bit channels
        // fit exactly in a float integer. The vertex shader unpacks before interpolation.
        rgb = rgb.max(Vec3::ZERO);
        rgb *= 2.0 / rgb.max_element().max(2.0);
        let gb = (rgb.y * 2047.5).round() + 4096.0 * (rgb.z * 2047.5).round();
        for vertex in quad.chunks_exact_mut(N) {
            vertex[6] = rgb.x;
            vertex[7] = gb;
        }
    }
}

fn view_depth(delta: [f32; 3], forward: Option<[f32; 3]>) -> f32 {
    let axis = forward.unwrap_or(delta);
    delta[0] * axis[0] + delta[1] * axis[1] + delta[2] * axis[2]
}

/// Keep outdoor illumination and drift in sync with the world weather mask.
pub(crate) fn smoke_weather(
    env: &crate::environment::Environment,
    speed: f32,
    degrees: f32,
    underground: bool,
) -> ([f32; 3], f32) {
    if underground {
        return ([0.0; 3], 0.0);
    }
    (smoke_wind(speed, degrees), smoke_light(env))
}

/// Match rain heading (+X towards +Z). Limit entrainment near the barrel
/// so even storm winds displace a puff by at most 44 cm over its lifetime.
fn smoke_wind(speed: f32, degrees: f32) -> [f32; 3] {
    if !speed.is_finite() || !degrees.is_finite() || speed <= 0.0 {
        return [0.0; 3];
    }
    let (sin, cos) = degrees.to_radians().sin_cos();
    scale3([cos, 0.0, sin], speed.min(20.0) * 0.2)
}

fn smoke_center(f: &MuzzleFlash, wind: [f32; 3]) -> [f32; 3] {
    let t = (f.age - f.life) / SMOKE_LIFE;
    let size = f.size.min(0.5);
    let speed = 0.32 + 0.16 * (f.seed >> 16) as f32 / 65535.0;
    let mut center = add(f.pos, scale3(f.direction, size * (0.25 + speed * t * (2.0 - t))));
    center[1] += size * t * (0.18 + 0.24 * t);
    // Integrate a linear ramp from still air to the entrained velocity.
    add(center, scale3(wind, 0.5 * SMOKE_LIFE * t * t))
}

/// Diffuse illumination of powder smoke, normalized to the default environment.
fn smoke_light(env: &crate::environment::Environment) -> f32 {
    let light = env.pack();
    let luminance = |i: usize| {
        0.2126 * light[i] + 0.7152 * light[i + 1] + 0.0722 * light[i + 2]
    };
    ((luminance(8) + 0.5 * light[3] * luminance(4)) / 0.65).clamp(0.0, 2.0)
}

// Smooth both ends of the attack so overlapping shots build up gradually.
fn smoke_extinction(t: f32) -> f32 {
    let attack = (t * 10.0).clamp(0.0, 1.0);
    0.15 * attack * attack * (3.0 - 2.0 * attack) * (1.0 - t).powi(2)
}

fn push_smoke(
    out: &mut Vec<f32>,
    f: &MuzzleFlash,
    eye: [f32; 3],
    center: [f32; 3],
    distance: f32,
    extinction: f32,
) {
    let t = (f.age - f.life) / SMOKE_LIFE;
    let width = (f.size.min(0.5) * (0.35 + 0.8 * t * (2.0 - t))).min(distance * 0.48);
    push_billboard(
        out,
        center,
        billboard_axes(center, eye, seed_roll(f.seed) + t * 0.35),
        width * 0.5,
        // Smoke uses color.r for the world radius of the depth interval.
        [width * 0.5, 0.0, 0.0, extinction],
        [KIND_SMOKE, t],
    );
}

#[derive(Clone, Copy)]
struct ImpactProfile {
    travel: f32,
    aspect: f32,
    growth: f32,
    spin: f32,
}

fn impact_profile(i: &ImpactFx, enabled: bool) -> ImpactProfile {
    let (travel, aspect, growth, spin) = match i.mark.filter(|_| enabled) {
        Some(MarkMaterial::Metal) => (0.72, 0.38, 0.15, 0.0),
        Some(MarkMaterial::Glass) => (0.28, 0.68, 0.48, 1.1),
        Some(MarkMaterial::Wood) => (0.34, 0.48, -0.5, 0.3),
        Some(MarkMaterial::Masonry) => (0.08, 0.80, 0.20, 0.1),
        Some(MarkMaterial::Soil) => (0.0, 0.90, 0.65, 0.4),
        None => (0.0, 1.0, 0.0, 0.0),
    };
    ImpactProfile { travel, aspect, growth, spin }
}

fn impact_axes(i: &ImpactFx, center: [f32; 3], eye: [f32; 3], aspect: f32, spin: f32)
    -> ([f32; 3], [f32; 3])
{
    let (right, up) = billboard_axes(center, eye, seed_roll(i.seed) + spin);
    (scale3(right, aspect), up)
}

fn dust_center(i: &ImpactFx, travel: f32) -> [f32; 3] {
    let n = normalize_or(i.normal, [0.0, 1.0, 0.0]);
    let phase = i.age / i.life;
    // Rapid ejection loses speed, then the lighter fraction rises.
    let offset = i.size * (0.12 + (0.28 + travel) * phase * (2.0 - phase));
    let mut center = add(i.pos, scale3(n, offset));
    center[1] += i.size * 0.22 * phase * phase;
    center
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tracer() -> Tracer {
        Tracer {
            start: [0.0, 0.0, 0.0],
            end: [10.0, 0.0, 0.0],
            speed: 100.0,
            width: 0.1,
            color: [1.0, 0.5, 0.25],
            life: 0.2,
            trail: 0.0,
            max_range: 0.0,
            age: 0.0,
            seed: 0,
        }
    }

    #[test]
    fn settings_default_and_sanitize() {
        let p = BulletFx::new();
        let d = BulletFxSettings::default();
        assert!(d.enabled && d.active());
        assert_eq!((d.tracer_width_scale, d.tracer_lifetime_scale), (1.0, 1.0));
        assert_eq!(
            (d.max_tracers, d.max_flashes, d.max_impacts),
            (TRACER_MAX as u32, FLASH_MAX as u32, IMPACT_MAX as u32)
        );
        assert_eq!(p.settings(), d);
        assert!(p.is_empty());
        assert_eq!(p.counts(), (0, 0, 0));
        let mut out = vec![9.0; 16];
        assert_eq!(p.build_vertices(&mut out, [0.0; 3]), 0);
        assert!(out.is_empty(), "empty pool clears the vertex list");
        let s = BulletFxSettings {
            enabled: false,
            tracer_width_scale: f32::NAN,
            tracer_lifetime_scale: 99.0,
            flash_size_scale: -5.0,
            impact_size_scale: f32::INFINITY,
            max_tracers: 9999,
            max_flashes: 9999,
            max_impacts: 9999,
        }
        .sanitized();
        assert!(!s.enabled);
        assert_eq!(
            (s.tracer_width_scale, s.tracer_lifetime_scale, s.flash_size_scale, s.impact_size_scale),
            (1.0, 4.0, 0.1, 1.0)
        );
        assert_eq!(
            (s.max_tracers, s.max_flashes, s.max_impacts),
            (TRACER_MAX as u32, FLASH_MAX as u32, IMPACT_MAX as u32)
        );
        let zero = BulletFxSettings { max_tracers: 0, ..BulletFxSettings::default() }.sanitized();
        assert_eq!(zero.max_tracers, 0, "0 cap kept (pool disabled)");
    }

    #[test]
    fn tracer_head_and_tail_follow_speed_and_clamp() {
        let (s, e) = ([0.0, 0.0, 0.0], [10.0, 0.0, 0.0]);
        assert_eq!(tracer_head(s, e, 100.0, 0.0), s);
        assert_eq!(tracer_head(s, e, 100.0, 0.05), [5.0, 0.0, 0.0]);
        assert_eq!(tracer_head(s, e, 100.0, 5.0), e, "overshoot clamps at end");
        for (speed, age) in [(f32::NAN, 0.05), (100.0, -1.0), (0.0, 0.05)] {
            assert_eq!(tracer_head(s, e, speed, age), s);
        }
        assert_eq!(tracer_head(s, s, 100.0, 0.05), s, "degenerate segment");
        assert_eq!(tracer_tail(s, e, 100.0, 0.05, 0.0), s, "trail 0 = full path");
        assert_eq!(tracer_tail(s, e, 100.0, 0.05, 2.0), [3.0, 0.0, 0.0]);
        assert_eq!(tracer_tail(s, e, 100.0, 0.01, 2.0), s, "trail clamps at start");
        assert_eq!(tracer_tail(s, e, 100.0, 0.05, f32::NAN), s);
        assert_eq!(tracer_end(s, e, 4.0), [4.0, 0.0, 0.0]);
        assert_eq!(tracer_end(s, e, 0.0), e);
        assert_eq!(tracer_end(s, e, f32::NAN), e);
        assert_eq!(tracer_head([1.0, 2.0, 3.0], [1.0, 2.0, 5.0], 50.0, 0.02), [1.0, 2.0, 4.0]);
    }

    #[test]
    fn fade_alpha_at_start_mid_and_end() {
        let cases: [(fn(f32, f32) -> f32, i32); 3] = [
            (tracer_alpha, 2),
            (flash_alpha, 3),
            (impact_alpha, 2),
        ];
        for (f, power) in cases {
            assert!((f(0.0, 0.1) - 1.0).abs() < 1e-6, "alpha at age 0 = 1");
            let expect = 0.5f32.powi(power);
            assert!((f(0.05, 0.1) - expect).abs() < 1e-6, "mid alpha vs {expect}");
            assert_eq!(f(0.1, 0.1), 0.0, "alpha at end = 0");
            assert_eq!(f(0.2, 0.1), 0.0);
            assert_eq!(f(-1.0, 0.1), 0.0);
            assert_eq!(f(0.05, 0.0), 0.0);
            assert_eq!(f(f32::NAN, 0.1), 0.0);
            assert_eq!(f(0.05, f32::INFINITY), 0.0);
            let mut prev = 1.0;
            for step in 1..=10 {
                let a = f(step as f32 * 0.008, 0.1);
                assert!(a <= prev + 1e-6, "alpha must not rise over time");
                prev = a;
            }
        }
        assert!((flash_alpha(0.05, 0.1) - 0.125).abs() < 1e-6);
        assert!((tracer_alpha(0.05, 0.1) - 0.25).abs() < 1e-6);
    }

    #[test]
    fn pool_sanitizes_and_rejects_non_finite() {
        let mut p = BulletFx::new();
        let mut bad = sample_tracer();
        bad.start[0] = f32::NAN;
        assert!(!p.push_tracer(bad));
        let mut bad = sample_tracer();
        bad.end[2] = f32::INFINITY;
        assert!(!p.push_tracer(bad));
        let mut deg = sample_tracer();
        deg.end = deg.start;
        assert!(!p.push_tracer(deg));
        for life in [f32::NAN, f32::INFINITY, 0.0, -1.0] {
            let mut t = sample_tracer();
            t.life = life;
            assert!(!p.push_tracer(t), "life {life} must be rejected");
        }
        let mut stale = sample_tracer();
        stale.age = 5.0;
        assert!(!p.push_tracer(stale));
        assert_eq!(p.counts(), (0, 0, 0), "rejections leave the pool empty");

        let mut t = sample_tracer();
        t.width = f32::NAN;
        t.speed = 1.0e9;
        t.color = [f32::NAN, 0.5, -3.0];
        t.trail = f32::INFINITY;
        t.max_range = 1.0;
        assert!(p.push_tracer(t));
        let got = p.tracers()[0];
        assert_eq!(got.width, TRACER_DEFAULT_WIDTH);
        assert_eq!(got.speed, TRACER_SPEED_MAX);
        assert_eq!(got.color[0], TRACER_DEFAULT_COLOR[0]);
        assert_eq!((got.color[1], got.color[2]), (0.5, 0.0));
        assert_eq!(got.trail, 0.0);
        assert_eq!(got.max_range, 1.0);
        assert_ne!(got.seed, 0, "seed assigned by the pool");

        let mut p2 = BulletFx::new();
        p2.set_settings(BulletFxSettings {
            tracer_width_scale: 2.0,
            tracer_lifetime_scale: 0.5,
            ..BulletFxSettings::default()
        });
        let mut t = sample_tracer();
        t.width = 0.1;
        t.life = 0.2;
        assert!(p2.push_tracer(t));
        let got = p2.tracers()[0];
        assert!((got.width - 0.2).abs() < 1e-6);
        assert!((got.life - 0.1).abs() < 1e-6);
        let mut t = sample_tracer();
        t.width = 1.0e-9;
        t.life = 1.0e-9;
        assert!(p2.push_tracer(t));
        let got = p2.tracers()[1];
        assert_eq!(got.width, (TRACER_WIDTH_MIN * 2.0).clamp(TRACER_WIDTH_MIN, TRACER_WIDTH_MAX));
        assert_eq!(got.life, TRACER_LIFE_MIN);

        p.set_settings(BulletFxSettings { enabled: false, ..BulletFxSettings::default() });
        assert!(!p.push_tracer(sample_tracer()));
        assert!(!p.push_muzzle_flash(MuzzleFlash::new([1.0, 2.0, 3.0], [1.0, 0.0, 0.0])));
        assert!(!p.push_impact(ImpactFx::new([1.0, 2.0, 3.0], [0.0, 1.0, 0.0], [1.0, 1.0, 1.0])));

        let mut p3 = BulletFx::new();
        assert!(!p3.push_muzzle_flash(MuzzleFlash::new([f32::NAN, 0.0, 0.0], [0.0, 0.0, 1.0])));
        let mut f = MuzzleFlash::new([1.0, 2.0, 3.0], [f32::NAN, 0.0, 0.0]);
        f.size = 100.0;
        assert!(p3.push_muzzle_flash(f));
        let got = p3.flashes()[0];
        assert_eq!(got.size, FLASH_SIZE_MAX);
        assert_eq!(got.direction, [0.0, 0.0, 0.0], "bad direction = no offset");

        assert!(!p3.push_impact(ImpactFx::new([0.0, f32::NAN, 0.0], [0.0, 1.0, 0.0], [1.0, 1.0, 1.0])));
        let mut imp = ImpactFx::new([2.0, 1.0, 3.0], [0.0, 0.0, 0.0], [f32::NAN, 0.4, 9.0]);
        imp.size = -4.0;
        imp.life = 0.0;
        assert!(!p3.push_impact(imp), "non-positive life rejected");
        imp.life = 0.3;
        assert!(p3.push_impact(imp));
        let got = p3.impacts()[0];
        assert_eq!(got.size, IMPACT_SIZE_MIN);
        assert_eq!(got.normal, [0.0, 1.0, 0.0], "zero normal falls back to +Y");
        assert_eq!(got.color[0], IMPACT_DEFAULT_COLOR[0]);
        assert_eq!((got.color[1], got.color[2]), (0.4, 4.0));
    }

    #[test]
    fn pool_caps_drop_oldest_and_counters_stay_bounded() {
        let mut p = BulletFx::new();
        p.set_settings(BulletFxSettings {
            max_tracers: 2,
            max_flashes: 1,
            max_impacts: 2,
            ..BulletFxSettings::default()
        });
        for x in 0..5 {
            let mut t = sample_tracer();
            t.start = [x as f32, 0.0, 0.0];
            t.end = [x as f32 + 1.0, 0.0, 0.0];
            assert!(p.push_tracer(t));
        }
        let starts: Vec<f32> = p.tracers().iter().map(|t| t.start[0]).collect();
        assert_eq!(starts, vec![3.0, 4.0], "oldest dropped, newest kept");
        for _ in 0..3 {
            assert!(p.push_muzzle_flash(MuzzleFlash::new([1.0, 1.0, 1.0], [1.0, 0.0, 0.0])));
        }
        assert_eq!(p.flashes().len(), 1);
        for i in 0..4 {
            let mut fx = ImpactFx::new([i as f32, 0.0, 0.0], [0.0, 1.0, 0.0], [1.0, 1.0, 1.0]);
            fx.age = i as f32 * 0.01;
            assert!(p.push_impact(fx));
        }
        assert_eq!(p.counts(), (2, 1, 2));
        let ages: Vec<f32> = p.impacts().iter().map(|i| i.age).collect();
        assert_eq!(ages, vec![0.02, 0.03], "two newest impacts kept");

        let mut big = BulletFx::new();
        for i in 0..(TRACER_MAX + 50) {
            let mut t = sample_tracer();
            t.start = [i as f32, 0.0, 0.0];
            t.end = [i as f32 + 1.0, 0.0, 0.0];
            assert!(big.push_tracer(t));
        }
        assert_eq!(big.counts().0, TRACER_MAX);
        assert_eq!(big.tracers.capacity(), TRACER_MAX, "pool capacity stays fixed");
        assert_eq!(big.tracers()[0].start[0], 50.0, "oldest 50 dropped");
        big.set_settings(BulletFxSettings { max_tracers: 4, ..BulletFxSettings::default() });
        assert_eq!(big.counts().0, 4);
        assert_eq!(big.tracers()[3].start[0], (TRACER_MAX + 49) as f32);
        big.set_settings(BulletFxSettings { max_tracers: 0, ..BulletFxSettings::default() });
        assert_eq!(big.counts().0, 0);
        assert!(!big.push_tracer(sample_tracer()), "zero cap disables the pool");
    }

    #[test]
    fn advance_ages_and_expires_all_pools() {
        let mut p = BulletFx::new();
        assert!(p.push_tracer(sample_tracer())); // life 0.2
        let mut f = MuzzleFlash::new([1.0, 2.0, 3.0], [1.0, 0.0, 0.0]);
        f.life = 0.05;
        assert!(p.push_muzzle_flash(f));
        let mut i = ImpactFx::new([1.0, 2.0, 3.0], [0.0, 1.0, 0.0], [1.0, 1.0, 1.0]);
        i.life = 0.1;
        assert!(p.push_impact(i));
        assert_eq!(p.counts(), (1, 1, 1));
        for dt in [0.0, -1.0, f32::NAN] {
            p.advance(dt);
        }
        assert_eq!(p.counts(), (1, 1, 1));
        assert_eq!(p.tracers()[0].age, 0.0);
        p.advance(0.03);
        assert_eq!(p.counts(), (1, 1, 1));
        assert!((p.tracers()[0].age - 0.03).abs() < 1e-6);
        assert!((p.flashes()[0].age - 0.03).abs() < 1e-6);
        p.advance(0.03);
        assert_eq!(p.counts(), (1, 0, 1), "flash expired");
        assert!((p.tracers()[0].age - 0.06).abs() < 1e-6);
        p.advance(0.05);
        assert_eq!(p.counts(), (1, 0, 0), "impact expired");
        p.advance(0.5);
        assert_eq!(p.counts(), (0, 0, 0));
        assert!(p.is_empty());

        let mut a = BulletFx::new();
        assert!(a.push_tracer(sample_tracer()));
        let seed1 = a.tracers()[0].seed;
        a.clear();
        assert_eq!(a.counts(), (0, 0, 0));
        assert!(a.push_tracer(sample_tracer()));
        assert_eq!(a.tracers()[0].seed, seed1, "clear resets the deterministic seed");
    }

    #[test]
    fn build_vertices_is_deterministic_and_well_formed() {
        let (mut a, mut b) = (BulletFx::new(), BulletFx::new());
        for p in [&mut a, &mut b] {
            let mut t = sample_tracer();
            t.age = 0.05; // head at 5 m, alpha 0.75^2
            t.width = 0.2;
            assert!(p.push_tracer(t));
            assert!(p.push_muzzle_flash(MuzzleFlash::new([2.0, 3.0, 0.0], [-1.0, 0.0, 0.0])));
            let mut i = ImpactFx::new([1.0, 0.5, 2.0], [0.0, 1.0, 0.0], [0.7, 0.6, 0.5]);
            i.age = 0.05;
            i.kind = ImpactKind::Sparks;
            assert!(p.push_impact(i));
        }
        let cam = [0.0, 0.0, 20.0];
        let (mut va, mut vb) = (Vec::new(), Vec::new());
        assert_eq!(a.build_vertices(&mut va, cam), 3, "one quad per live item");
        assert_eq!(b.build_vertices(&mut vb, cam), 3);
        assert_eq!(va, vb, "same inputs -> identical vertices");
        assert_eq!(va.len(), 3 * 4 * BULLET_FX_VERTEX_FLOATS);
        let mut again = Vec::new();
        assert_eq!(a.build_vertices(&mut again, cam), 3);
        assert_eq!(again, va, "rebuild is identical");

        let v = |q: usize| &va[q * 4 * BULLET_FX_VERTEX_FLOATS..(q + 1) * 4 * BULLET_FX_VERTEX_FLOATS];
        // Tracer: kind 0, alpha 0.75^2, ribbon root at the start (x 0..5).
        let qt = v(0);
        assert_eq!(qt[9], 0.0, "tracer kind");
        assert!((qt[8] - 0.75_f32.powi(2)).abs() < 1e-5, "tracer alpha {}", qt[8]);
        assert_eq!((qt[3], qt[4]), (-1.0, 0.0), "tail-left uv");
        let qt2 = qt.chunks_exact(BULLET_FX_VERTEX_FLOATS).nth(2).unwrap();
        assert_eq!((qt2[3], qt2[4]), (-1.0, 1.0), "head-left uv");
        let xs: Vec<f32> = qt.chunks_exact(BULLET_FX_VERTEX_FLOATS).map(|q| q[0]).collect();
        let ys: Vec<f32> = qt.chunks_exact(BULLET_FX_VERTEX_FLOATS).map(|q| q[1]).collect();
        assert!(xs.iter().cloned().fold(f32::INFINITY, f32::min).abs() < 1e-4);
        assert!((xs.iter().cloned().fold(f32::NEG_INFINITY, f32::max) - 5.0).abs() < 1e-4);
        for y in ys {
            assert!((y.abs() - 0.1).abs() < 1e-4, "ribbon half width 0.1, got {y}");
        }
        // Flash: kind 1, alpha 1 at age 0, centre lifted `size * 0.25` along dir.
        let qf = v(1);
        assert_eq!(qf[9], 1.0, "flash kind");
        assert!((qf[8] - 1.0).abs() < 1e-5);
        let center = [
            (qf[0] + qf[33]) * 0.5,
            (qf[1] + qf[34]) * 0.5,
            (qf[2] + qf[35]) * 0.5,
        ];
        assert!((center[0] - (2.0 - FLASH_DEFAULT_SIZE * 0.25)).abs() < 1e-4);
        assert!((center[1] - 3.0).abs() < 1e-4 && center[2].abs() < 1e-4);
        // Impact: kind 2, variant 1 (sparks), alpha 0.8^2, centre lifted +Y.
        let qi = v(2);
        assert_eq!((qi[9], qi[10]), (2.0, 1.0), "impact kind + sparks variant");
        assert!((qi[8] - 0.8_f32.powi(2)).abs() < 1e-5);
        let icy = (qi[1] + qi[34]) * 0.5;
        assert!((icy - (0.5 + IMPACT_DEFAULT_SIZE * 0.12)).abs() < 1e-4);

        // Age 0 tracer has zero length -> skipped; disabled builds nothing.
        let mut fresh = BulletFx::new();
        assert!(fresh.push_tracer(sample_tracer()));
        let mut out = Vec::new();
        assert_eq!(fresh.build_vertices(&mut out, cam), 0);
        fresh.set_settings(BulletFxSettings { enabled: false, ..BulletFxSettings::default() });
        fresh.advance(0.01);
        assert_eq!(fresh.build_vertices(&mut out, cam), 0);
        // Camera on the line: ribbon fallback stays finite (no NaN).
        let mut edge = BulletFx::new();
        let mut t = sample_tracer();
        t.age = 0.05;
        assert!(edge.push_tracer(t));
        assert_eq!(edge.build_vertices(&mut out, [5.0, 0.0, 0.0]), 1);
        assert!(out.iter().all(|v| v.is_finite()), "ribbon fallback stays finite");
        assert!(edge.push_tracer(t));
        assert_eq!(edge.build_vertices(&mut out, [f32::NAN, 0.0, 0.0]), 0);
        assert!(out.is_empty(), "non-finite camera builds nothing");
    }

    #[test]
    fn flash_seeds_and_sparks_are_independent_of_tracer_delivery() {
        let mut all = BulletFx::new();
        let mut limited = BulletFx::new();
        limited.set_settings(BulletFxSettings { max_tracers: 0, ..BulletFxSettings::default() });
        for seed in [0, 0x7d12_83ab, 0] {
            assert!(all.push_tracer(sample_tracer()));
            assert!(!limited.push_tracer(sample_tracer()));
            for pool in [&mut all, &mut limited] {
                assert!(pool.push_muzzle_flash(MuzzleFlash { seed, ..MuzzleFlash::default() }));
                assert!(pool.push_impact(ImpactFx { kind: ImpactKind::Sparks, ..ImpactFx::default() }));
            }
        }
        assert_eq!(all.flashes(), limited.flashes());
        assert_eq!(all.impacts(), limited.impacts());
        let flashes = all.flashes();
        assert_eq!(flashes[1].seed, 0x7d12_83ab, "preserve the simulation shot seed");
        assert_ne!(flashes[0].seed, flashes[2].seed, "unseeded shots must vary");
        limited.clear();
        assert!(limited.push_muzzle_flash(MuzzleFlash::default()));
        assert_eq!(limited.flashes()[0], flashes[0], "clear restarts the flash sequence");
    }

    #[test]
    fn flash_shape_stays_attached_across_views_and_age() {
        let mut pool = BulletFx::new();
        // Zero roll, barrel along Z. Only the across-barrel dimension
        // shrinks in a side view. End-on, the billboard stays square.
        let flash = MuzzleFlash { seed: 0xc000_0000, ..MuzzleFlash::default() };
        assert!(pool.push_muzzle_flash(flash));
        let mut out = Vec::new();
        let eye = [0.0, 0.0, 2.0];
        assert_eq!(pool.build_vertices(&mut out, eye), 1);
        let initial = out.clone();
        let width = |v: &[f32]| {
            let p = &v[BULLET_FX_VERTEX_FLOATS..];
            length(sub([p[0], p[1], p[2]], [v[0], v[1], v[2]]))
        };
        assert!((width(&out) - flash.size).abs() < 1e-5);
        assert_eq!(pool.build_vertices(&mut out, [2.0, 0.0, flash.size * 0.25]), 1);
        assert!(width(&out) < 0.8 * flash.size);
        assert_eq!(out[10], initial[10]);
        pool.advance(flash.life * 0.5);
        assert_eq!(pool.build_vertices(&mut out, eye), 1);
        for (index, (&a, &b)) in initial.iter().zip(&out).enumerate() {
            if index % BULLET_FX_VERTEX_FLOATS == 8 {
                assert!(a > b && b > 0.0);
            } else {
                assert_eq!(a, b, "only the pulse envelope can change over time");
            }
        }
    }

    #[test]
    fn material_profiles_change_impact_geometry_within_the_same_budget() {
        let geometry = |mark, kind, enabled| {
            let impact = ImpactFx { mark: Some(mark), kind, age: 0.04, ..ImpactFx::default() };
            let mut out = Vec::new();
            let counts = build_batches(
                &mut out, &[], &[], &[impact], true, [0., 0., -3.], None, [0.; 3], enabled,
            );
            assert_eq!(counts, (1, u32::from(kind == ImpactKind::Dust)));
            out
        };
        use MarkMaterial::*;
        for (a, b, kind) in [(Metal, Glass, ImpactKind::Sparks), (Wood, Soil, ImpactKind::Dust),
            (Soil, Masonry, ImpactKind::Dust)] {
            assert_eq!(geometry(a, kind, false), geometry(b, kind, false));
            assert_ne!(geometry(a, kind, true), geometry(b, kind, true));
        }
    }

    #[test]
    fn smoke_receives_only_nearby_live_muzzle_flashes() {
        let mut quad = Vec::new();
        push_billboard(
            &mut quad, [0., 0., 2.], ([1., 0., 0.], [0., 1., 0.]),
            0.5, [0.5, 0., 0., 0.4], [KIND_SMOKE, 0.1],
        );
        let mut flash = MuzzleFlash::new([0., 0., 2.], [0., 0., 1.]);
        light_smoke(&mut quad, &[], |_, _| false, None, &[flash]);
        let peak = quad[6];
        assert!(peak > 0.0);
        flash.age = flash.life * 0.5;
        light_smoke(&mut quad, &[], |_, _| false, None, &[flash]);
        assert!((0.0..peak).contains(&quad[6]) && quad[6] > 0.0);
        flash.age = flash.life;
        light_smoke(&mut quad, &[], |_, _| false, None, &[flash]);
        assert_eq!(quad[6], 0.0);
        flash.age = 0.0;
        flash.pos[2] += 3.0;
        light_smoke(&mut quad, &[], |_, _| false, None, &[flash]);
        assert_eq!(quad[6], 0.0);
        assert_eq!(quad[8], 0.4);
    }

    #[test]
    fn smoke_light_is_local_and_tracks_the_primary_beam() {
        use glam::Vec3;
        let mut quad = Vec::new();
        push_billboard(
            &mut quad, [0.0, 0.0, 2.0], ([1., 0., 0.], [0., 1., 0.]),
            0.5, [0.5, 0., 0., 0.4], [KIND_SMOKE, 0.1],
        );
        let lamp = [0., 0., 2., 1., 1., 1., 1., 0.];
        light_smoke(&mut quad, &[lamp], |_, _| true, None, &[]);
        assert_eq!(quad[6], 0.);
        light_smoke(&mut quad, &[lamp], |_, _| false, None, &[]);
        assert!(quad.chunks_exact(BULLET_FX_VERTEX_FLOATS).all(|v| (v[6] - 1.).abs() < 1e-5));
        light_smoke(&mut quad, &[], |_, _| false, Some((Vec3::ZERO, Vec3::Z)), &[]);
        assert!(quad[6] > 1.);
        let mut distant = lamp;
        distant[2] = 4.;
        light_smoke(&mut quad, &[distant], |_, _| false, Some((Vec3::ZERO, Vec3::X)), &[]);
        assert_eq!(quad[6], 0.);
        assert_eq!((quad[5], quad[8]), (0.5, 0.4));
    }

    #[test]
    fn smoke_preserves_lamp_and_torch_colors_at_saturation() {
        use glam::Vec3;
        let mut quad = Vec::new();
        push_billboard(
            &mut quad, [0., 0., 2.], ([1., 0., 0.], [0., 1., 0.]),
            0.5, [0.5, 0., 0., 0.4], [KIND_SMOKE, 0.1],
        );
        let decode = |v: &[f32]| {
            let gb = v[7] as u32;
            Vec3::new(v[6], (gb & 4095) as f32 / 2047.5, (gb >> 12) as f32 / 2047.5)
        };
        let lamp = [0., 0., 2., 1., 1., 2., 4., 0.];
        light_smoke(&mut quad, &[lamp], |_, _| false, None, &[]);
        for v in quad.chunks_exact(BULLET_FX_VERTEX_FLOATS) {
            assert!(decode(v).distance(Vec3::new(0.5, 1., 2.)) < 0.001);
            assert_eq!((v[5], v[8]), (0.5, 0.4));
        }
        light_smoke(&mut quad, &[], |_, _| false, Some((Vec3::ZERO, Vec3::Z)), &[]);
        let beam = decode(&quad);
        assert!(beam.x > beam.y && beam.y > beam.z);
        light_smoke(&mut quad, &[], |_, _| false, None, &[]);
        assert_eq!(decode(&quad), Vec3::ZERO);
    }

    #[test]
    fn underground_smoke_ignores_outdoor_weather() {
        let mut env = crate::environment::Environment::default();
        for intensity in [0.0, 3.0] {
            env.sun_intensity = intensity;
            assert_eq!(smoke_weather(&env, 15.0, 90.0, true), ([0.0; 3], 0.0));
            let (wind, light) = smoke_weather(&env, 15.0, 90.0, false);
            assert!(wind[2] > 0.0 && light > 0.0);
        }
    }

    #[test]
    fn smoke_responds_to_ambient_and_direct_light() {
        let mut env = crate::environment::Environment::default();
        assert!((smoke_light(&env) - 1.0).abs() < 1e-5);
        env.sun_intensity = 0.0;
        assert!((0.4..0.5).contains(&smoke_light(&env)));
        env.ambient = [0.0; 3];
        assert_eq!(smoke_light(&env), 0.0);
        env.sun_intensity = 100.0;
        assert_eq!(smoke_light(&env), 2.0);
    }

    #[test]
    fn smoke_wind_tracks_weather_and_limits_storm_drift() {
        for (speed, heading) in [(0.0, 0.0), (-1.0, 90.0), (f32::NAN, 0.0), (1.0, f32::INFINITY)] {
            assert_eq!(smoke_wind(speed, heading), [0.0; 3]);
        }
        let mut shot = MuzzleFlash::new([0.0, 0.0, 2.0], [1.0, 0.0, 0.0]);
        shot.age = shot.life + SMOKE_LIFE * 0.5;
        let calm = smoke_center(&shot, [0.0; 3]);
        let drift = |v, h| sub(smoke_center(&shot, smoke_wind(v, h)), calm);
        assert!(length(sub(drift(10.0, 0.0), [0.055, 0.0, 0.0])) < 1e-5);
        assert!(length(sub(drift(100.0, 90.0), [0.0, 0.0, 0.11])) < 1e-5);
        assert_eq!(drift(100.0, 90.0), drift(20.0, 90.0));
    }

    #[test]
    fn smoke_culls_at_the_drifted_position() {
        let mut shot = MuzzleFlash::new([0.0, 0.0, 31.8], [1.0, 0.0, 0.0]);
        shot.age = shot.life + SMOKE_LIFE * 0.8;
        let mut out = Vec::new();
        let mut render = |heading| {
            build_batches(
                &mut out, &[], &[shot], &[], true, [0.0; 3], None, smoke_wind(20.0, heading), false,
            )
        };
        assert_eq!(render(90.0), (0, 0));
        assert_eq!(render(-90.0), (1, 1));
    }

    #[test]
    fn smoke_extinction_has_a_soft_attack_and_overlaps_the_previous_shot() {
        assert_eq!(smoke_extinction(0.0), 0.0);
        assert_eq!(smoke_extinction(1.0), 0.0);
        assert!(smoke_extinction(0.001) < 0.0001);
        let peak = smoke_extinction(0.1);
        assert!(peak > smoke_extinction(0.05));
        let previous = smoke_extinction(0.1 + 0.1 / SMOKE_LIFE);
        assert!(previous > 0.0 && previous < peak);
        let transmission = |depth: f32| (-depth).exp();
        let burst = transmission(peak) * transmission(previous);
        assert!(burst < transmission(peak));
        assert!((burst - transmission(peak + previous)).abs() < 1e-6);
    }

    #[test]
    fn smoke_reuses_the_flare_quad_then_rises_expands_and_fades() {
        let mut pool = BulletFx::new();
        let shot = MuzzleFlash::new([0.0, 0.0, 2.0], [1.0, 0.0, 0.0]);
        assert!(pool.push_muzzle_flash(shot));
        let mut out = Vec::new();
        let eye = [0.0; 3];
        assert_eq!(pool.build_vertices(&mut out, eye), 1);
        assert_eq!(out[9], KIND_FLASH);
        let sample = |v: &[f32]| {
            let point = |n: usize| {
                let p = &v[n * BULLET_FX_VERTEX_FLOATS..];
                [p[0], p[1], p[2]]
            };
            assert_eq!(v[9], KIND_SMOKE);
            (scale3(add(point(0), point(3)), 0.5), length(sub(point(0), point(1))), v[8])
        };
        pool.advance(0.09);
        assert_eq!(pool.counts(), (0, 0, 0), "the light has expired");
        assert!(!pool.is_empty());
        assert_eq!(pool.build_vertices(&mut out, eye), 1);
        let (start, width, alpha) = sample(&out);
        assert!((out[5] * 2.0 - width).abs() < 1e-5);
        let paused = out.clone();
        assert_eq!(pool.build_vertices(&mut out, start), 0, "eye in smoke");
        assert_eq!(pool.build_vertices(&mut out, eye), 1);
        assert_eq!(out, paused, "another view must not advance smoke");
        pool.advance(0.09);
        assert_eq!(pool.build_vertices(&mut out, eye), 1);
        let (later, wider, faded) = sample(&out);
        assert!(later[0] > start[0] && later[1] > start[1]);
        assert!(wider > width && 0.0 < faded && faded < alpha && alpha < 0.16);
        pool.advance(0.11);
        assert!(pool.is_empty());
        assert_eq!(pool.build_vertices(&mut out, eye), 0);
    }

    #[test]
    fn faded_shots_do_not_exhaust_the_smoke_budget() {
        let shot = |z| MuzzleFlash::new([0.0, 0.0, z], [1.0, 0.0, 0.0]);
        let mut pool = BulletFx::new();
        for _ in 0..SMOKE_MAX_PER_VIEW {
            assert!(pool.push_muzzle_flash(shot(2.0)));
        }
        pool.advance(SMOKE_LIFE - 0.041);
        assert!(pool.push_muzzle_flash(shot(5.0)));
        pool.advance(FLASH_DEFAULT_LIFE + 0.04);
        assert_eq!(pool.flashes().len(), SMOKE_MAX_PER_VIEW + 1);
        let mut out = Vec::new();
        assert_eq!(pool.build_vertices(&mut out, [0.0; 3]), 1);
        assert_eq!(out[9], KIND_SMOKE);
    }

    #[test]
    fn smoke_shares_depth_order_with_dust_and_is_bounded_per_view() {
        let mut pool = BulletFx::new();
        let shot = |z| MuzzleFlash::new([0.0, 0.0, z], [1.0, 0.0, 0.0]);
        for z in [40.0, -2.0, 4.0, 2.0] {
            assert!(pool.push_muzzle_flash(shot(z)));
        }
        pool.advance(0.10);
        let dust = ImpactFx::new([0.0, 0.0, 3.0], [0.0, 1.0, 0.0], [1.0; 3]);
        let mut out = Vec::new();
        let axis = [0.0, 0.0, 1.0];
        let n = 4 * BULLET_FX_VERTEX_FLOATS;
        let counts = build_batches(&mut out, &[], pool.flashes(), &[dust], true, [0.0; 3], Some(axis), [0.0; 3], false);
        assert_eq!(counts, (3, 3), "omit distant and behind-camera smoke");
        assert_eq!([out[9], out[n + 9], out[2 * n + 9]], [KIND_SMOKE, KIND_IMPACT, KIND_SMOKE]);

        pool.clear();
        for i in 0..FLASH_MAX {
            assert!(pool.push_muzzle_flash(shot(1.0 + i as f32 * 0.25)));
        }
        pool.advance(0.10);
        assert!(pool.push_muzzle_flash(shot(25.0)));
        let count = pool.build_vertices(&mut out, [0.0; 3]);
        assert_eq!(count as usize, 1 + SMOKE_MAX_PER_VIEW);
        assert_eq!(out[9], KIND_FLASH, "a new flash takes priority over smoke");
        for (i, q) in out[n..].chunks_exact(n).enumerate() {
            let z = (q[2] + q[3 * BULLET_FX_VERTEX_FLOATS + 2]) * 0.5;
            let expected = 1.0 + (SMOKE_MAX_PER_VIEW - i) as f32 * 0.25;
            assert!((z - expected).abs() < 1e-5, "nearest smoke, far to near");
        }
        pool.set_settings(BulletFxSettings { max_flashes: 0, ..BulletFxSettings::default() });
        assert!(pool.is_empty());
    }

    #[test]
    fn dust_follows_additive_hits_and_sorts_by_view_depth_with_stable_ties() {
        let dust = |x, z, tint| ImpactFx::new([x, 0.0, z], [0.0, 1.0, 0.0], [tint, 0.0, 0.0]);
        let impacts = [
            dust(8.0, 2.0, 0.1),
            ImpactFx { kind: ImpactKind::Sparks, ..dust(3.0, 3.0, 1.0) },
            dust(4.0, 5.0, 0.2),
            dust(3.0, 5.0, 0.3),
        ];
        let mut out = Vec::new();
        for (axis, expected) in [
            ([0.0, 0.0, 1.0], [1.0, 0.2, 0.3, 0.1]),
            ([1.0, 0.0, 0.0], [1.0, 0.1, 0.2, 0.3]),
        ] {
            let counts = build_batches(&mut out, &[], &[], &impacts, true, [0.0; 3], Some(axis), [0.0; 3], false);
            assert_eq!(counts, (4, 3));
            for (index, q) in out.chunks_exact(4 * BULLET_FX_VERTEX_FLOATS).enumerate() {
                assert_eq!(q[5], expected[index]);
                assert_eq!(q[10], if index == 0 { 1.0 } else { 0.0 });
            }
        }
        let overflow = [impacts[0]; BULLET_FX_MAX_QUADS + 1];
        let counts = build_batches(&mut out, &[], &[], &overflow, true, [0.0; 3], None, [0.0; 3], false);
        assert_eq!(counts, (BULLET_FX_MAX_QUADS as u32, BULLET_FX_MAX_QUADS as u32));
    }

    #[test]
    fn dust_expands_away_from_contact_rises_and_fades_near_the_eye() {
        let mut dust = ImpactFx::new([0.0; 3], [1.0, 0.0, 0.0], IMPACT_DEFAULT_COLOR);
        let mut out = Vec::new();
        let mut sample = |dust: ImpactFx, cam| {
            assert_eq!(build_bullet_fx_vertices(&mut out, &[], &[], &[dust], true, cam), 1);
            let vertex = |k: usize| {
                let v = &out[k * BULLET_FX_VERTEX_FLOATS..];
                [v[0], v[1], v[2]]
            };
            let center = scale3(add(vertex(0), vertex(3)), 0.5);
            let width = length(sub(vertex(0), vertex(1)));
            (center, width, out[8])
        };
        let eye = [0.0, 0.0, 2.0];
        let (start, width, alpha) = sample(dust, eye);
        dust.age = dust.life * 0.5;
        let (mid, wider, faded) = sample(dust, eye);
        assert!(mid[0] > start[0] && mid[1] > start[1]);
        assert!(wider > width && faded > 0.0 && faded < alpha);
        assert_eq!(build_bullet_fx_vertices(&mut out, &[], &[], &[dust], true, mid), 0);
        assert!(out.is_empty(), "a fully faded near-eye quad must not be rasterized");
    }

    #[test]
    fn axial_tracer_has_projected_area_and_respects_contact_depth() {
        let mut fx = BulletFx::new();
        assert!(fx.push_tracer(Tracer {
            start: [0.0, 0.0, -1.0],
            end: [0.0, 0.0, -101.0],
            speed: 350.0,
            life: 0.08,
            max_range: 12.0,
            ..sample_tracer()
        }));
        let mut out = Vec::new();
        for _ in 0..4 {
            fx.advance(1.0 / 60.0);
            assert_eq!(fx.build_vertices(&mut out, [0.0; 3]), 1);
            let mut corners = out.chunks_exact(BULLET_FX_VERTEX_FLOATS).map(|p| {
                assert!((-13.0..-1.0).contains(&p[2]));
                [p[0] / -p[2], p[1] / -p[2]]
            });
            let a = corners.next().unwrap();
            let b = corners.next().unwrap();
            let c = corners.next().unwrap();
            let area = (b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1]);
            assert!(area.abs() > 1e-8);
        }
        fx.advance(1.0 / 60.0);
        assert_eq!(fx.build_vertices(&mut out, [0.0; 3]), 0);
    }

    #[test]
    fn max_range_and_trail_clamp_in_build() {
        let mut p = BulletFx::new();
        let mut t = sample_tracer();
        t.speed = 1000.0;
        t.age = 0.05;
        t.max_range = 2.0;
        t.trail = 0.5;
        assert!(p.push_tracer(t));
        let mut out = Vec::new();
        assert_eq!(p.build_vertices(&mut out, [0.0, 0.0, 20.0]), 1);
        let xs: Vec<f32> = out.chunks_exact(BULLET_FX_VERTEX_FLOATS).map(|v| v[0]).collect();
        let min = xs.iter().cloned().fold(f32::INFINITY, f32::min);
        let max = xs.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        assert!((min - 1.5).abs() < 1e-4, "tail at 1.5 m, got {min}");
        assert!((max - 2.0).abs() < 1e-4, "head at 2 m, got {max}");
    }

    #[test]
    fn pools_and_staging_reuse_capacity_without_growth() {
        let mut p = BulletFx::new();
        assert_eq!(
            (p.tracers.capacity(), p.flashes.capacity(), p.impacts.capacity()),
            (TRACER_MAX, FLASH_MAX, IMPACT_MAX)
        );
        let t_ptr = p.tracers.as_ptr();
        let mut out = Vec::new();
        for i in 0..TRACER_MAX {
            let mut t = sample_tracer();
            t.start = [i as f32, 0.0, 0.0];
            t.end = [i as f32 + 1.0, 0.0, 0.0];
            t.age = 0.05;
            assert!(p.push_tracer(t));
        }
        for i in 0..FLASH_MAX {
            let mut f = MuzzleFlash::new([i as f32, 1.0, 0.0], [0.0, 0.0, 1.0]);
            f.age = 0.001;
            assert!(p.push_muzzle_flash(f));
        }
        for i in 0..IMPACT_MAX {
            let mut fx = ImpactFx::new([i as f32, 2.0, 0.0], [0.0, 1.0, 0.0], [1.0, 1.0, 1.0]);
            fx.age = 0.01;
            assert!(p.push_impact(fx));
        }
        let q = p.build_vertices(&mut out, [0.0, 0.0, 20.0]);
        assert_eq!(q as usize, BULLET_FX_MAX_QUADS);
        assert_eq!(out.len(), BULLET_FX_MAX_QUADS * 4 * BULLET_FX_VERTEX_FLOATS);
        let staging_cap = out.capacity();
        for _ in 0..50 {
            p.advance(0.001);
            for _ in 0..4 {
                let mut t = sample_tracer();
                t.age = 0.05;
                p.push_tracer(t);
                p.push_muzzle_flash(MuzzleFlash::new([1.0, 1.0, 1.0], [0.0, 0.0, 1.0]));
                p.push_impact(ImpactFx::new([1.0, 1.0, 1.0], [0.0, 1.0, 0.0], [1.0, 1.0, 1.0]));
            }
            p.build_vertices(&mut out, [0.0, 0.0, 20.0]);
            assert_eq!(out.capacity(), staging_cap, "staging never grows after warm-up");
        }
        assert_eq!(
            (p.tracers.capacity(), p.flashes.capacity(), p.impacts.capacity()),
            (TRACER_MAX, FLASH_MAX, IMPACT_MAX)
        );
        assert_eq!(p.tracers.as_ptr(), t_ptr, "pool storage never reallocates");
        p.clear();
        assert_eq!(p.tracers.as_ptr(), t_ptr);
        let mut cold = BulletFx::new();
        let mut out2 = Vec::new();
        cold.clear();
        assert_eq!(cold.build_vertices(&mut out2, [0.0, 0.0, 0.0]), 0);
        assert!(out2.is_empty());
    }
}
