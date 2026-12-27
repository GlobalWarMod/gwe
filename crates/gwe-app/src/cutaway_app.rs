//! Cutaway occlusion application layer (plan 39 phase 2): cutaway cvars,
//! target selection (`--cutaway-entity` / `cutaway_all_npcs`), world
//! ray-casts and the throttled recast into the renderer
//! (`Renderer::set_cutaway_settings` / `Renderer::set_cutaway_points`).
//!
//! Targets are indexed as `player`, `npc:<i>` (decorative ring actor index),
//! `agent:<i>` (simulation agent index) or a bare `<i>`: a simulation agent
//! when `--sim` is active, otherwise a decorative NPC. Each target casts up to
//! two rays from chest height (`TARGET_ORIGIN_HEIGHT` above the feet) against
//! the level geometry only (`PhysicsWorld::cast_ray_world`): straight up
//! (`cutaway_max_height`, roofs / ceilings) and towards the Primary camera
//! (`CAMERA_RAY_MARGIN` before the camera). Hits become cut spheres of
//! `cutaway_radius` metres, capped by `cutaway_max_targets` /
//! `cutaway_max_points`. Recasts happen on the `cutaway_recast_ms` timer, on
//! a target move of more than [`TARGET_MOVE_EPS`] metres, or when the ray /
//! radius / budget settings change. With `cutaway = 0` no ray is cast and the
//! renderer receives a disabled settings snapshot + empty point list: the
//! frame stays bit-identical to the pre-cutaway path.

use std::time::Instant;

use glam::Vec3;
use gwe_core::{CVars, SharedCVars};
use gwe_physics::{PhysicsWorld, Vec3 as PVec3};
use gwe_render::{
    CutawayCasts, CutawayMode, CutawaySettings, CutPoint, Renderer, CUTAWAY_MAX_POINTS,
    CUTAWAY_MAX_TARGETS,
};

use crate::cvars_app;
use crate::npc::NpcSystem;
use crate::player::{PlayerSystem, CAPSULE_CENTER};
use crate::world_view::WorldView;

/// Ray origin height above the target's feet (chest / head), metres.
pub const TARGET_ORIGIN_HEIGHT: f32 = 1.0;
/// The camera ray stops this far before the Primary camera, metres.
pub const CAMERA_RAY_MARGIN: f32 = 0.1;
/// A target moving farther than this since the last recast forces a recast, m.
pub const TARGET_MOVE_EPS: f32 = 0.25;
/// Targets closer than this are treated as the same target, metres.
pub const TARGET_DUPLICATE_EPS: f32 = 0.05;
/// Hits closer than this collapse into one cut point, metres.
pub const POINT_DUPLICATE_EPS: f32 = 0.05;
/// Upper bound of live NPCs / agents considered by `cutaway_all_npcs` per recast.
pub const MAX_TARGETS: usize = CUTAWAY_MAX_TARGETS as usize;

/// One selected cutaway target (`--cutaway-entity` / `cutaway_all_npcs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CutawayEntity {
    /// The first-person player (`--play`).
    Player,
    /// Decorative NPC ring actor index (`--npcs`), feet position.
    Npc(u32),
    /// World-simulation agent index (`--sim`), capsule center position.
    Agent(u32),
    /// Bare index: a simulation agent when `--sim` is active, otherwise a
    /// decorative NPC.
    Index(u32),
}

impl CutawayEntity {
    /// Human-readable label for logs.
    pub fn label(self) -> String {
        match self {
            CutawayEntity::Player => "player".to_owned(),
            CutawayEntity::Npc(i) => format!("npc:{i}"),
            CutawayEntity::Agent(i) => format!("agent:{i}"),
            CutawayEntity::Index(i) => i.to_string(),
        }
    }
}

/// Parses one `--cutaway-entity` value: a comma-separated list of `player`,
/// `npc:<index>`, `agent:<index>` (also `sim:<index>`) or a bare `<index>`
/// (resolved to an agent under `--sim`, otherwise to a decorative NPC).
/// Duplicates are dropped; empty entries and unknown kinds are errors.
pub fn parse_entity_ids(spec: &str) -> Result<Vec<CutawayEntity>, String> {
    let mut out: Vec<CutawayEntity> = Vec::new();
    for part in spec.split(',') {
        let token = part.trim();
        if token.is_empty() {
            return Err(format!("bad --cutaway-entity '{spec}': empty entry"));
        }
        let lower = token.to_ascii_lowercase();
        let entity = if lower == "player" {
            CutawayEntity::Player
        } else if let Some(rest) = lower.strip_prefix("npc:") {
            CutawayEntity::Npc(parse_index(rest, spec)?)
        } else if let Some(rest) = lower
            .strip_prefix("agent:")
            .or_else(|| lower.strip_prefix("sim:"))
        {
            CutawayEntity::Agent(parse_index(rest, spec)?)
        } else if let Ok(index) = lower.parse::<u32>() {
            CutawayEntity::Index(index)
        } else {
            return Err(format!(
                "bad --cutaway-entity '{spec}': expected player, npc:<index>, agent:<index> or an index"
            ));
        };
        if !out.contains(&entity) {
            out.push(entity);
        }
    }
    Ok(out)
}

fn parse_index(text: &str, spec: &str) -> Result<u32, String> {
    text.parse::<u32>()
        .map_err(|_| format!("bad --cutaway-entity '{spec}': bad index '{text}'"))
}

/// Resolves a bare [`CutawayEntity::Index`] target: an agent under `--sim`,
/// otherwise a decorative NPC.
pub fn resolve_entity(entity: CutawayEntity, sim_active: bool) -> CutawayEntity {
    match entity {
        CutawayEntity::Index(i) if sim_active => CutawayEntity::Agent(i),
        CutawayEntity::Index(i) => CutawayEntity::Npc(i),
        other => other,
    }
}

/// Simulation agent feet: `WorldSim::agent_position` is the capsule center.
pub fn sim_agent_feet(center: Vec3) -> Vec3 {
    Vec3::new(center.x, center.y - CAPSULE_CENTER, center.z)
}

/// Cutaway options read from the cvar registry (`cutaway*`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CutawayOptions {
    /// Renderer settings (`Default` = disabled).
    pub settings: CutawaySettings,
    /// `cutaway_all_npcs`: also target the live NPCs / agents nearest to the camera.
    pub all_npcs: bool,
}

impl CutawayOptions {
    /// Whether a cut can affect the rendered image.
    /// Automatic targets need a presentation path for simulated actors.
    pub(crate) fn with_sim_models(mut self, has_sim: bool, has_sim_models: bool) -> Self {
        self.all_npcs &= !has_sim || has_sim_models;
        self
    }

    fn active(self) -> bool {
        self.settings.active()
            && self.settings.max_targets > 0
            && (self.settings.mode == CutawayMode::Hide || self.settings.alpha > 0.0)
    }
}

impl Default for CutawayOptions {
    fn default() -> Self {
        Self {
            settings: CutawaySettings::default(),
            all_npcs: false,
        }
    }
}

/// Reads the cutaway cvars into [`CutawayOptions`] (missing cvars fall back to
/// [`CutawaySettings::default`]; the result is sanitized).
pub fn options_from_cvars(reg: &CVars) -> CutawayOptions {
    let d = CutawaySettings::default();
    let b = |name: &str| reg.get_bool(name).unwrap_or(false);
    let settings = CutawaySettings {
        enabled: b("cutaway"),
        mode: reg
            .get_enum("cutaway_mode")
            .and_then(CutawayMode::parse)
            .unwrap_or(d.mode),
        alpha: reg.get_f32("cutaway_alpha").unwrap_or(d.alpha),
        radius: reg.get_f32("cutaway_radius").unwrap_or(d.radius),
        casts: reg
            .get_enum("cutaway_rays")
            .and_then(CutawayCasts::parse)
            .unwrap_or(d.casts),
        recast_ms: reg
            .get_i32("cutaway_recast_ms")
            .unwrap_or(d.recast_ms as i32)
            .max(0) as u32,
        max_targets: reg
            .get_i32("cutaway_max_targets")
            .unwrap_or(d.max_targets as i32)
            .max(0) as u32,
        max_points: reg
            .get_i32("cutaway_max_points")
            .unwrap_or(d.max_points as i32)
            .max(0) as u32,
        max_height: reg.get_f32("cutaway_max_height").unwrap_or(d.max_height),
    }
    .sanitized();
    CutawayOptions {
        settings,
        all_npcs: b("cutaway_all_npcs"),
    }
}

/// Minimal world ray-cast contract used by the cutaway caster (blanket
/// implemented for every [`PhysicsWorld`]; tests use a scripted mock).
pub trait CutawayWorld {
    /// Casts a ray against the world geometry only and returns the first hit
    /// point, or `None` on a miss / non-finite input.
    fn cast_cutaway_ray(&self, origin: Vec3, direction: Vec3, max_distance: f32) -> Option<Vec3>;
}

impl<T: PhysicsWorld + ?Sized> CutawayWorld for T {
    fn cast_cutaway_ray(&self, origin: Vec3, direction: Vec3, max_distance: f32) -> Option<Vec3> {
        if !origin.is_finite()
            || !direction.is_finite()
            || !max_distance.is_finite()
            || max_distance <= 0.0
        {
            return None;
        }
        let hit = self.cast_ray_world(
            PVec3::new(origin.x, origin.y, origin.z),
            PVec3::new(direction.x, direction.y, direction.z),
            max_distance,
        );
        if !hit.hit {
            return None;
        }
        let point = Vec3::new(hit.point.x, hit.point.y, hit.point.z);
        point.is_finite().then_some(point)
    }
}

/// Gives every target's line of sight a chance before checking ceilings.
fn cast_cuts<W: CutawayWorld + ?Sized>(
    world: &W,
    targets: &[Vec3],
    camera_pos: Vec3,
    settings: &CutawaySettings,
    out: &mut Vec<CutPoint>,
    max_points: usize,
) -> u32 {
    if !settings.enabled {
        return 0;
    }
    let cap = max_points.min(settings.max_points as usize);
    let mut casts = 0;
    for toward_camera in [true, false] {
        let enabled = if toward_camera {
            settings.casts.uses_camera()
        } else {
            settings.casts.uses_up()
        };
        if !enabled {
            continue;
        }
        for &feet in targets {
            if out.len() >= cap {
                return casts;
            }
            if !feet.is_finite() {
                continue;
            }
            let origin = feet + Vec3::Y * TARGET_ORIGIN_HEIGHT;
            let (direction, length) = if toward_camera {
                let to_camera = camera_pos - origin;
                let distance = to_camera.length();
                if !distance.is_finite() || distance <= CAMERA_RAY_MARGIN + 0.05 {
                    continue;
                }
                (to_camera / distance, distance - CAMERA_RAY_MARGIN)
            } else {
                (Vec3::Y, settings.max_height)
            };
            casts += 1;
            if let Some(hit) = world.cast_cutaway_ray(origin, direction, length) {
                if hit.is_finite()
                    && !out.iter().any(|point| point.center.distance(hit) <= POINT_DUPLICATE_EPS)
                {
                    out.push(CutPoint::new(hit, settings.radius));
                }
            }
        }
    }
    casts
}

/// Settings that change the ray-cast result (a change forces a recast).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecastKey {
    enabled: bool,
    all_npcs: bool,
    radius: u32,
    casts: u8,
    max_height: u32,
    max_targets: u32,
    max_points: u32,
}

impl RecastKey {
    /// Builds the recast signature of `settings` (+ `all_npcs`).
    pub fn new(settings: &CutawaySettings, all_npcs: bool) -> Self {
        Self {
            enabled: settings.enabled,
            all_npcs,
            radius: settings.radius.to_bits(),
            casts: (settings.casts.uses_up() as u8) | ((settings.casts.uses_camera() as u8) << 1),
            max_height: settings.max_height.to_bits(),
            max_targets: settings.max_targets,
            max_points: settings.max_points,
        }
    }
}

/// `true` when at least one target moved farther than `eps` or the target
/// count changed between the last recast and now.
pub fn targets_moved(last: &[Vec3], now: &[Vec3], eps: f32) -> bool {
    last.len() != now.len()
        || last
            .iter()
            .zip(now.iter())
            .any(|(a, b)| a.distance(*b) > eps)
}

/// Recast decision: first cast, timer elapsed (`>= recast_ms`, `0` = every
/// frame), settings signature changed or a target moved.
pub fn recast_due(
    last_ms: Option<f32>,
    now_ms: f32,
    recast_ms: u32,
    key_changed: bool,
    moved: bool,
) -> bool {
    if key_changed || moved {
        return true;
    }
    match last_ms {
        None => true,
        Some(last) => {
            if !now_ms.is_finite() || !last.is_finite() || now_ms < last {
                return true;
            }
            now_ms - last >= recast_ms as f32
        }
    }
}

/// Cutaway runtime counters (diagnostics / logs).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CutawayStats {
    /// Cutaway enabled on the last frame.
    pub enabled: bool,
    /// Targets used by the last recast (explicit + `cutaway_all_npcs`).
    pub targets: u32,
    /// Cut spheres currently uploaded.
    pub points: u32,
    /// Number of recasts performed.
    pub recasts: u64,
    /// Total world rays cast.
    pub casts: u64,
    /// Duration of the last recast on the CPU, microseconds.
    pub last_recast_us: f32,
}

/// A bounded result of world queries, with no reference back to physics.
pub(crate) struct CutFrame {
    revision: u64,
    points: Vec<CutPoint>,
    options: CutawayOptions,
    stats: CutawayStats,
}

/// Per-frame cutaway scheduler and uploader.
pub struct CutawayApp {
    entities: Vec<CutawayEntity>,
    /// Explicit target feet of the current frame (reused buffer).
    feet: Vec<Vec3>,
    /// Explicit target feet of the last recast (drift check).
    last_feet: Vec<Vec3>,
    /// Current cut spheres (reused buffer, at most 32).
    points: Vec<CutPoint>,
    uploaded_points: Vec<CutPoint>,
    uploaded_settings: Option<CutawaySettings>,
    options: CutawayOptions,
    last_key: Option<RecastKey>,
    last_recast_ms: Option<f32>,
    last_camera: Option<Vec3>,
    last_epoch: Option<u64>,
    revision: u64,
    stats: CutawayStats,
    enabled_logged: bool,
    reported_points: u32,
}

impl CutawayApp {
    /// Creates the scheduler for the selected `--cutaway-entity` targets.
    pub fn new(entities: Vec<CutawayEntity>) -> Self {
        Self {
            entities,
            feet: Vec::with_capacity(MAX_TARGETS),
            last_feet: Vec::with_capacity(MAX_TARGETS),
            points: Vec::with_capacity(CUTAWAY_MAX_POINTS),
            uploaded_points: Vec::with_capacity(CUTAWAY_MAX_POINTS),
            uploaded_settings: None,
            options: CutawayOptions::default(),
            last_key: None,
            last_recast_ms: None,
            last_camera: None,
            last_epoch: None,
            revision: 0,
            stats: CutawayStats::default(),
            enabled_logged: false,
            reported_points: 0,
        }
    }

    /// Current runtime counters.
    pub fn stats(&self) -> CutawayStats {
        self.stats
    }

    /// One frame: reads the `cutaway*` cvars, gathers targets, recasts when
    /// due and uploads settings / points to the renderer on change. No heap
    /// allocation once the buffers are warm; no ray cast and no renderer
    /// state change while disabled and already disabled.
    #[allow(clippy::too_many_arguments)]
    pub fn frame(
        &mut self,
        renderer: &mut Renderer,
        cvars: &SharedCVars,
        sim: Option<&WorldView>,
        sim_physics: Option<&dyn PhysicsWorld>,
        has_sim_models: bool,
        npcs: Option<&NpcSystem>,
        player: Option<&PlayerSystem>,
        camera_pos: Vec3,
        time_ms: f32,
    ) {
        let _z = gwe_profiler::zone!("cutaway/frame");
        let options = options_from_cvars(&cvars_app::lock(cvars))
            .with_sim_models(sim.is_some(), has_sim_models);
        let world = sim_physics.or_else(|| player?.physics_world(None).map(|w| w as &dyn PhysicsWorld));
        let feet = player.map(|p| p.controller.player.position);
        self.compute(options, sim, world, npcs, feet, camera_pos, time_ms);
        self.upload(renderer);
    }

    pub(crate) fn requested(&self, options: CutawayOptions) -> bool {
        options.active() && (!self.entities.is_empty() || options.all_npcs)
    }

    pub(crate) fn for_owner(&self) -> Self {
        Self::new(self.entities.clone())
    }

    pub(crate) fn result(&self) -> CutFrame {
        CutFrame {
            revision: self.revision,
            points: self.points.clone(),
            options: self.options,
            stats: self.stats,
        }
    }

    pub(crate) fn request_revision(&self, options: CutawayOptions) -> u64 {
        self.revision + u64::from(self.options != options)
    }

    pub(crate) fn apply_request_revision(&mut self, revision: u64) {
        if self.revision != revision {
            self.last_key = None;
            self.last_recast_ms = None;
            self.revision = revision;
        }
    }

    pub(crate) fn present(
        &mut self,
        frame: Option<&CutFrame>,
        options: CutawayOptions,
        renderer: &mut Renderer,
    ) {
        self.update_presentation(frame, options);
        self.upload(renderer);
    }

    fn update_presentation(&mut self, frame: Option<&CutFrame>, options: CutawayOptions) {
        self.apply_request_revision(self.request_revision(options));
        self.options = options;
        if let Some(frame) = frame {
            self.stats = frame.stats;
        }
        let active = self.requested(options);
        if let Some(frame) = frame.filter(|frame| active && frame.revision == self.revision && frame.options == options) {
            self.points.clone_from(&frame.points);
        } else {
            self.points.clear();
            self.stats.targets = 0;
        }
        self.stats.enabled = active;
        self.stats.points = self.points.len() as u32;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn compute(
        &mut self,
        options: CutawayOptions,
        sim: Option<&WorldView>,
        sim_physics: Option<&dyn PhysicsWorld>,
        npcs: Option<&NpcSystem>,
        feet: Option<Vec3>,
        camera_pos: Vec3,
        time_ms: f32,
    ) {
        self.options = options;
        let settings = options.settings;
        self.stats.enabled = self.requested(options) && sim_physics.is_some();
        // Targets are immutable frame data. Ray casts still run on the world owner.
        let world = sim_physics;
        if self.stats.enabled {
            self.gather_explicit(&options, sim, npcs, feet);
            let key = RecastKey::new(&settings, options.all_npcs);
            let epoch = sim.map(|view| view.header().epoch);
            let key_changed = self.last_key != Some(key) || self.last_epoch != epoch;
            let camera_moved = settings.casts.uses_camera()
                && self.last_camera.is_none_or(|last| {
                    last.distance_squared(camera_pos) > TARGET_MOVE_EPS * TARGET_MOVE_EPS
                });
            let moved = targets_moved(&self.last_feet, &self.feet, TARGET_MOVE_EPS);
            if recast_due(
                self.last_recast_ms,
                time_ms,
                settings.recast_ms,
                key_changed,
                moved || camera_moved,
            ) {
                self.recast(world, options, sim, npcs, camera_pos, time_ms);
                self.last_epoch = epoch;
                self.last_camera = Some(camera_pos);
            }
        } else if self.last_key.is_some()
            || self.last_recast_ms.is_some()
            || !self.points.is_empty()
        {
            self.points.clear();
            self.last_feet.clear();
            self.feet.clear();
            self.last_key = None;
            self.last_recast_ms = None;
            self.stats.targets = 0;
            self.enabled_logged = false;
            self.reported_points = 0;
            log::info!("cutaway: off (0 cut points)");
        }
        self.stats.points = self.points.len() as u32;
    }

    /// Gathers the explicit entity targets (feet positions) of this frame,
    /// capped by `cutaway_max_targets`, skipping duplicate / missing targets.
    fn gather_explicit(
        &mut self,
        options: &CutawayOptions,
        sim: Option<&WorldView>,
        npcs: Option<&NpcSystem>,
        feet: Option<Vec3>,
    ) {
        self.feet.clear();
        let max = (options.settings.max_targets as usize).min(MAX_TARGETS);
        if max == 0 || self.entities.is_empty() {
            return;
        }
        let sim_active = sim.is_some();
        for &raw in &self.entities {
            if self.feet.len() >= max {
                break;
            }
            let feet = match resolve_entity(raw, sim_active) {
                CutawayEntity::Player => feet,
                CutawayEntity::Npc(index) => {
                    npcs.and_then(|sys| sys.actor_positions().nth(index as usize))
                }
                CutawayEntity::Agent(index) => sim
                    .and_then(|view| view.agent(index as usize))
                    .filter(|agent| agent.alive)
                    .and_then(|agent| agent.ecs_center)
                    .map(sim_agent_feet),
                CutawayEntity::Index(_) => None,
            };
            if let Some(p) = feet {
                if p.is_finite()
                    && !self
                        .feet
                        .iter()
                        .any(|q| q.distance(p) <= TARGET_DUPLICATE_EPS)
                {
                    self.feet.push(p);
                }
            }
        }
    }

    /// Adds up to the remaining target slots from the live NPCs (decorative
    /// ring) or simulation agents, nearest to the camera first.
    fn append_nearest_live(
        &mut self,
        sim: Option<&WorldView>,
        npcs: Option<&NpcSystem>,
        camera_pos: Vec3,
        max_targets: usize,
    ) {
        let slots = max_targets
            .saturating_sub(self.feet.len())
            .min(MAX_TARGETS);
        if slots == 0 {
            return;
        }
        let mut best: [(f32, Vec3); MAX_TARGETS] = [(f32::INFINITY, Vec3::ZERO); MAX_TARGETS];
        let mut count = 0usize;
        if let Some(view) = sim {
            for center in view.agents().iter().filter(|agent| agent.alive).filter_map(|agent| agent.ecs_center) {
                consider_live(
                    &mut best,
                    &mut count,
                    slots,
                    &self.feet,
                    sim_agent_feet(center),
                    camera_pos,
                );
            }
        } else if let Some(sys) = npcs {
            for feet in sys.actor_positions() {
                consider_live(
                    &mut best,
                    &mut count,
                    slots,
                    &self.feet,
                    feet,
                    camera_pos,
                );
            }
        }
        best[..count].sort_by(|(a, _), (b, _)| a.total_cmp(b));
        for (_, p) in &best[..count] {
            self.feet.push(*p);
        }
    }

    /// Casts the cuts of the current targets and stores the new point list.
    fn recast(
        &mut self,
        world: Option<&dyn PhysicsWorld>,
        options: CutawayOptions,
        sim: Option<&WorldView>,
        npcs: Option<&NpcSystem>,
        camera_pos: Vec3,
        time_ms: f32,
    ) {
        let started = Instant::now();
        let settings = options.settings;
        self.last_feet.clear();
        self.last_feet.extend_from_slice(&self.feet);
        if options.all_npcs {
            self.append_nearest_live(sim, npcs, camera_pos, settings.max_targets as usize);
        }
        self.points.clear();
        let casts = world.map_or(0, |world| {
            cast_cuts(world, &self.feet, camera_pos, &settings, &mut self.points, CUTAWAY_MAX_POINTS)
        }) as u64;
        self.stats.recasts += 1;
        self.stats.casts += casts;
        self.stats.targets = self.feet.len() as u32;
        for p in &self.points {
            log::debug!(
                "cutaway: cut point at ({:.2}, {:.2}, {:.2}) r={:.2} m",
                p.center.x,
                p.center.y,
                p.center.z,
                p.radius
            );
        }
        self.stats.last_recast_us = started.elapsed().as_secs_f64() as f32 * 1e6;
        self.last_recast_ms = Some(time_ms);
        self.last_key = Some(RecastKey::new(&settings, options.all_npcs));
        let points = self.points.len() as u32;
        if !self.enabled_logged {
            log::info!(
                "cutaway: on — mode={} rays={} radius={:.2} m alpha={:.2} | {} target(s) -> {} cut point(s), {} cast(s) in {:.1} us",
                settings.mode.name(),
                settings.casts.name(),
                settings.radius,
                settings.alpha,
                self.feet.len(),
                points,
                casts,
                self.stats.last_recast_us
            );
            self.enabled_logged = true;
            self.reported_points = points;
        } else if points != self.reported_points {
            log::debug!(
                "cutaway: {} target(s) -> {} cut point(s), {} cast(s) in {:.1} us",
                self.feet.len(),
                points,
                casts,
                self.stats.last_recast_us
            );
            self.reported_points = points;
        }
    }

    /// Pushes settings / points to the renderer only when they changed.
    fn upload(&mut self, renderer: &mut Renderer) {
        let effective = if self.stats.enabled {
            self.options.settings
        } else {
            CutawaySettings::default()
        };
        if self.uploaded_settings != Some(effective) {
            renderer.set_cutaway_settings(effective);
            self.uploaded_settings = Some(effective);
        }
        if self.uploaded_points != self.points {
            renderer.set_cutaway_points(&self.points);
            self.uploaded_points.clear();
            self.uploaded_points.extend_from_slice(&self.points);
        }
    }
}

fn consider_live(
    best: &mut [(f32, Vec3); MAX_TARGETS],
    count: &mut usize,
    slots: usize,
    feet: &[Vec3],
    candidate: Vec3,
    camera_pos: Vec3,
) {
    if !candidate.is_finite()
        || feet
            .iter()
            .any(|q| q.distance(candidate) <= TARGET_DUPLICATE_EPS)
        || best[..*count]
            .iter()
            .any(|(_, q)| q.distance(candidate) <= TARGET_DUPLICATE_EPS)
    {
        return;
    }
    let distance = candidate.distance_squared(camera_pos);
    if !distance.is_finite() {
        return;
    }
    if *count < slots {
        best[*count] = (distance, candidate);
        *count += 1;
        return;
    }
    let mut farthest = 0usize;
    for i in 1..*count {
        if best[i].0 > best[farthest].0 {
            farthest = i;
        }
    }
    if best[farthest].0 > distance {
        best[farthest] = (distance, candidate);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Scripted ray-cast world: returns the queued hits in call order and
    /// records every call.
    struct MockWorld {
        hits: Vec<Option<Vec3>>,
        next: RefCell<usize>,
        calls: RefCell<Vec<(Vec3, Vec3, f32)>>,
    }

    impl MockWorld {
        fn new(hits: &[Option<Vec3>]) -> Self {
            Self {
                hits: hits.to_vec(),
                next: RefCell::new(0),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(Vec3, Vec3, f32)> {
            self.calls.borrow().clone()
        }
    }

    impl CutawayWorld for MockWorld {
        fn cast_cutaway_ray(
            &self,
            origin: Vec3,
            direction: Vec3,
            max_distance: f32,
        ) -> Option<Vec3> {
            self.calls.borrow_mut().push((origin, direction, max_distance));
            let mut n = self.next.borrow_mut();
            let hit = self.hits.get(*n).copied().flatten();
            if *n < self.hits.len() {
                *n += 1;
            }
            hit
        }
    }

    fn settings_enabled(casts: CutawayCasts) -> CutawaySettings {
        CutawaySettings {
            enabled: true,
            casts,
            radius: 1.5,
            ..Default::default()
        }
    }

    #[test]
    fn parse_entity_ids_accepts_kinds_lists_and_rejects_bad() {
        assert_eq!(parse_entity_ids("player").unwrap(), vec![CutawayEntity::Player]);
        assert_eq!(parse_entity_ids("npc:2").unwrap(), vec![CutawayEntity::Npc(2)]);
        assert_eq!(parse_entity_ids("agent:5").unwrap(), vec![CutawayEntity::Agent(5)]);
        assert_eq!(parse_entity_ids("sim:3").unwrap(), vec![CutawayEntity::Agent(3)]);
        assert_eq!(
            parse_entity_ids(" 1, 2 ,player, NPC:4 , AGENT:0 ").unwrap(),
            vec![
                CutawayEntity::Index(1),
                CutawayEntity::Index(2),
                CutawayEntity::Player,
                CutawayEntity::Npc(4),
                CutawayEntity::Agent(0),
            ]
        );
        assert_eq!(parse_entity_ids("1,1,1").unwrap(), vec![CutawayEntity::Index(1)]);
        for bad in ["", " ", "npc:", "npc:x", "agent:", "foo", "1,,2", "player:1", "-1"] {
            assert!(parse_entity_ids(bad).is_err(), "'{bad}' must be rejected");
        }
        // Bare indices resolve to agents under `--sim`, otherwise to NPCs.
        assert_eq!(resolve_entity(CutawayEntity::Index(7), true), CutawayEntity::Agent(7));
        assert_eq!(resolve_entity(CutawayEntity::Index(7), false), CutawayEntity::Npc(7));
        assert_eq!(resolve_entity(CutawayEntity::Player, true), CutawayEntity::Player);
        assert_eq!(resolve_entity(CutawayEntity::Npc(1), true), CutawayEntity::Npc(1));
        assert_eq!(CutawayEntity::Agent(2).label(), "agent:2");
    }

    #[test]
    fn options_from_cvars_parse_defaults_and_overrides() {
        let mut reg = CVars::new();
        gwe_core::register_engine_cvars(&mut reg);
        let d = options_from_cvars(&reg);
        assert_eq!(d, CutawayOptions::default());
        assert!(!d.settings.enabled);
        assert_eq!(d.settings.mode, CutawayMode::Dither);
        assert_eq!(d.settings.alpha, 0.75);
        assert_eq!(d.settings.radius, 1.5);
        assert_eq!(d.settings.casts, CutawayCasts::Both);
        assert_eq!(d.settings.recast_ms, 50);
        assert_eq!(d.settings.max_height, 60.0);
        assert_eq!(d.settings.max_targets, 8);
        assert_eq!(d.settings.max_points, 32);
        assert!(!d.all_npcs);

        reg.set("cutaway", "1").unwrap();
        reg.set("cutaway_mode", "hide").unwrap();
        reg.set("cutaway_alpha", "0.5").unwrap();
        reg.set("cutaway_radius", "2.25").unwrap();
        reg.set("cutaway_rays", "up").unwrap();
        reg.set("cutaway_recast_ms", "100").unwrap();
        reg.set("cutaway_max_height", "12").unwrap();
        reg.set("cutaway_max_targets", "3").unwrap();
        reg.set("cutaway_max_points", "8").unwrap();
        reg.set("cutaway_all_npcs", "1").unwrap();
        let o = options_from_cvars(&reg);
        assert!(o.settings.enabled);
        assert_eq!(o.settings.mode, CutawayMode::Hide);
        assert_eq!(o.settings.alpha, 0.5);
        assert_eq!(o.settings.radius, 2.25);
        assert_eq!(o.settings.casts, CutawayCasts::Up);
        assert_eq!(o.settings.recast_ms, 100);
        assert_eq!(o.settings.max_height, 12.0);
        assert_eq!(o.settings.max_targets, 3);
        assert_eq!(o.settings.max_points, 8);
        assert!(o.all_npcs);
    }

    #[test]
    fn casts_camera_and_up_rays_from_the_same_origin() {
        let feet = Vec3::new(0.0, 0.0, 2.0);
        let camera = Vec3::new(10.0, 2.0, 2.0);
        let up_hit = Vec3::new(0.0, 4.0, 2.0);
        let cam_hit = Vec3::new(5.0, 1.5, 2.0);
        let world = MockWorld::new(&[Some(cam_hit), Some(up_hit)]);
        let s = settings_enabled(CutawayCasts::Both);
        let mut out = Vec::new();
        let casts = cast_cuts(&world, &[feet], camera, &s, &mut out, 32);
        assert_eq!(casts, 2);
        let calls = world.calls();
        let origin = Vec3::new(0.0, TARGET_ORIGIN_HEIGHT, 2.0);
        let expected_dir = (camera - origin).normalize();
        let expected_dist = (camera - origin).length() - CAMERA_RAY_MARGIN;
        assert_eq!(calls[0].0, origin);
        assert!((calls[0].1 - expected_dir).length() < 1e-5);
        assert!((calls[0].2 - expected_dist).abs() < 1e-4);
        assert_eq!(calls[1], (origin, Vec3::Y, s.max_height));
        assert_eq!(
            out,
            vec![CutPoint::new(cam_hit, 1.5), CutPoint::new(up_hit, 1.5)]
        );

        // Per-direction switches.
        let world = MockWorld::new(&[Some(up_hit)]);
        let mut out = Vec::new();
        assert_eq!(cast_cuts(&world, &[feet], camera, &settings_enabled(CutawayCasts::Up), &mut out, 32), 1);
        assert_eq!(out, vec![CutPoint::new(up_hit, 1.5)]);
        let world = MockWorld::new(&[Some(cam_hit)]);
        let mut out = Vec::new();
        assert_eq!(cast_cuts(&world, &[feet], camera, &settings_enabled(CutawayCasts::Camera), &mut out, 32), 1);
        assert_eq!(out, vec![CutPoint::new(cam_hit, 1.5)]);
        // Camera at the ray origin: the camera ray is skipped (no zero-length cast).
        let world = MockWorld::new(&[]);
        let mut out = Vec::new();
        let origin = Vec3::new(0.0, TARGET_ORIGIN_HEIGHT, 2.0);
        assert_eq!(cast_cuts(&world, &[feet], origin, &settings_enabled(CutawayCasts::Camera), &mut out, 32), 0);
        assert!(world.calls().is_empty());
        // Disabled settings cast nothing.
        let mut off = settings_enabled(CutawayCasts::Both);
        off.enabled = false;
        assert_eq!(cast_cuts(&world, &[feet], camera, &off, &mut out, 32), 0);
        assert!(world.calls().is_empty());
    }

    #[test]
    fn cuts_respect_the_cap_and_collapse_duplicates() {
        let feet = Vec3::new(0.0, 0.0, 0.0);
        let camera = Vec3::new(0.0, 2.0, 10.0);
        let s = settings_enabled(CutawayCasts::Up);
        // Duplicate hits within 5 cm collapse into one point.
        let world = MockWorld::new(&[Some(Vec3::new(0.0, 3.0, 0.0)), Some(Vec3::new(0.0, 3.02, 0.0))]);
        let mut out = Vec::new();
        cast_cuts(&world, &[feet], camera, &s, &mut out, 32);
        cast_cuts(&world, &[feet], camera, &s, &mut out, 32);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], CutPoint::new(Vec3::new(0.0, 3.0, 0.0), 1.5));
        // Reaching the point cap prevents any further queries.
        let world = MockWorld::new(&[
            Some(Vec3::new(0.0, 3.0, 0.0)),
            Some(Vec3::new(2.0, 3.0, 0.0)),
            Some(Vec3::new(4.0, 3.0, 0.0)),
        ]);
        let mut out = Vec::new();
        cast_cuts(&world, &[feet], camera, &s, &mut out, 2);
        cast_cuts(&world, &[feet], camera, &s, &mut out, 2);
        assert_eq!(cast_cuts(&world, &[feet], camera, &s, &mut out, 2), 0);
        assert_eq!(world.calls().len(), 2);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].center, Vec3::new(2.0, 3.0, 0.0));
    }

    #[test]
    fn wall_hit_for_second_target_takes_the_only_point_before_ceiling_rays() {
        let targets = [Vec3::ZERO, Vec3::Z];
        let camera = Vec3::new(10.0, 2.0, 0.0);
        let wall = Vec3::new(3.0, 1.5, 0.5);
        let world = MockWorld::new(&[None, Some(wall)]);
        let settings = CutawaySettings { max_points: 1, ..settings_enabled(CutawayCasts::Both) };
        let mut points = Vec::new();

        assert_eq!(cast_cuts(&world, &targets, camera, &settings, &mut points, 32), 2);
        assert_eq!(points, vec![CutPoint::new(wall, settings.radius)]);
        for (call, feet) in world.calls().iter().zip(targets) {
            assert_eq!(call.0, feet + Vec3::Y * TARGET_ORIGIN_HEIGHT);
            assert!(call.1.x > 0.0);
        }
    }

    #[test]
    fn invisible_cuts_do_not_schedule_queries() {
        let options = CutawayOptions {
            settings: CutawaySettings { alpha: 0.0, ..settings_enabled(CutawayCasts::Both) },
            all_npcs: true,
        };
        assert!(!options.active());
        let mut hide = options;
        hide.settings.mode = CutawayMode::Hide;
        assert!(hide.active());
        hide.settings.max_targets = 0;
        assert!(!hide.active());
        hide.settings.max_targets = 8;
        hide.settings.max_points = 0;
        assert!(!hide.active());

        assert!(!options.with_sim_models(true, false).all_npcs);
        assert!(options.with_sim_models(true, true).all_npcs);
        assert!(options.with_sim_models(false, false).all_npcs);
    }

    #[test]
    fn delayed_owner_frame_cannot_restore_cuts_after_toggle() {
        let options = CutawayOptions {
            settings: settings_enabled(CutawayCasts::Both),
            all_npcs: true,
        };
        let mut app = CutawayApp::new(vec![]);
        app.update_presentation(None, options);
        let mut frame = CutFrame {
            revision: app.revision,
            points: vec![CutPoint::new(Vec3::Y, 1.5)],
            options,
            stats: CutawayStats::default(),
        };
        app.update_presentation(Some(&frame), options);
        assert_eq!(app.points.len(), 1);

        app.update_presentation(Some(&frame), CutawayOptions::default());
        assert!(app.points.is_empty());
        app.update_presentation(Some(&frame), options);
        assert!(app.points.is_empty());

        frame.revision = app.revision;
        app.update_presentation(Some(&frame), options);
        assert_eq!(app.points.len(), 1);
    }

    #[test]
    fn recast_timer_and_target_move_rules() {
        // Timer: first cast, elapsed >= recast_ms, recast_ms = 0 casts every frame.
        assert!(recast_due(None, 100.0, 50, false, false));
        assert!(!recast_due(Some(100.0), 120.0, 50, false, false));
        assert!(recast_due(Some(100.0), 150.0, 50, false, false));
        assert!(recast_due(Some(100.0), 100.0, 0, false, false));
        assert!(recast_due(Some(100.0), 90.0, 50, false, false), "time going backwards recasts");
        assert!(recast_due(Some(100.0), f32::NAN, 50, false, false));
        // Key / move changes force a recast regardless of the timer.
        assert!(recast_due(Some(100.0), 101.0, 50, true, false));
        assert!(recast_due(Some(100.0), 101.0, 50, false, true));
        // Target drift threshold 0.25 m; count changes always count as moved.
        let a = [Vec3::new(0.0, 0.0, 0.0)];
        assert!(!targets_moved(&a, &a, TARGET_MOVE_EPS));
        assert!(!targets_moved(&a, &[Vec3::new(0.1, 0.0, 0.0)], TARGET_MOVE_EPS));
        assert!(targets_moved(&a, &[Vec3::new(0.3, 0.0, 0.0)], TARGET_MOVE_EPS));
        assert!(targets_moved(&a, &[a[0], Vec3::new(1.0, 0.0, 0.0)], TARGET_MOVE_EPS));
        assert!(targets_moved(&a, &[], TARGET_MOVE_EPS));
        // Recast signature changes on ray / radius / budget changes only.
        let mut s = settings_enabled(CutawayCasts::Both);
        let k = RecastKey::new(&s, false);
        assert_eq!(k, RecastKey::new(&s, false));
        s.alpha = 0.2;
        s.mode = CutawayMode::Hide;
        s.recast_ms = 999;
        assert_eq!(k, RecastKey::new(&s, false), "mode/alpha/recast do not change cuts");
        s.casts = CutawayCasts::Up;
        assert_ne!(k, RecastKey::new(&s, false));
        s = settings_enabled(CutawayCasts::Both);
        assert_ne!(k, RecastKey::new(&s, true));
        s.max_points = 4;
        assert_ne!(k, RecastKey::new(&s, false));
        assert_eq!(sim_agent_feet(Vec3::new(1.0, 2.0, 3.0)), Vec3::new(1.0, 2.0 - CAPSULE_CENTER, 3.0));
    }
}
