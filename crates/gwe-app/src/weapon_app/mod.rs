//! Local player weapon for the app (`--weapon <section>`, first wave):
//! stats + visual from the real item configs (`gwe-items`), a standalone
//! [`ShotManager`] (separate from `WorldSim`, which only exists under
//! `--sim`), input (`Action::Fire` single shot per press, `Action::Reload`),
//! hitscan against the app's physics world, bullet FX through the existing
//! renderer `bullet_fx` pools and the existing `shot` sound via `audio_app`.
//!
//! # Behaviour
//!
//! * **Config** — [`config::resolve_setup`] maps the `ItemDef` of the
//!   section (loaded from the item registry `items_app` already built) to
//!   `gwe_headless::sim::ShotWeaponConfig`: `mag_size`/`hit_power`/`rpm`
//!   mapping, reserve = magazine x3, `ammo_class`/`fire_modes` parsed for
//!   later. `--weapon` needs an existing weapon section (an error otherwise);
//!   without the flag [`WeaponApp::from_flag`] returns `None` before any work
//!   — no `ShotManager`, no FX records, bit-identical frames.
//! * **Visual** — `--viewmodel` still wins; otherwise the item `visual` is
//!   used with a trivial sibling `*_hud.ogf` preference when the file
//!   exists (see [`config::resolve_viewmodel_model`]); first-person HUD model
//!   reload animations are out of scope.
//! * **Clock** — a local 60 Hz fixed-step accumulator (at most
//!   [`MAX_TICKS_PER_FRAME`] steps per frame); each tick calls
//!   [`ShotManager::step_standalone`] (shared `resolve_fire` / reload / jam /
//!   wear state machines) against the player's physics world with the
//!   player's own capsule excluded. Only static geometry (and other character
//!   capsules when `--sim` shares the physics world) stops the bullet: NPCs
//!   are not damageable targets in this wave (`ActorHit` with target `None`
//!   and no damage; decorative NPCs have no physics).
//! * **FX / audio** — `ShotFired` spawns a muzzle flash at the HUD viewmodel
//!   `muzzle` bone (camera offset fallback, [`muzzle`]) and plays the `shot`
//!   sound; `BulletImpact` spawns a tracer from the muzzle to the hit or
//!   range end plus an impact billboard at a hit (no dynamic lights).
//!   Click/reload sounds use the `weapon_empty` / `weapon_reload` bank roles
//!   when present, otherwise they are skipped with one log note.
//! * **Scope** — single shots only (`Action::Fire` edge; `fire_modes` not
//!   applied). A matching equipped instance owns its persistent magazine.
//!   The three-magazine synthetic reserve is for unbound demos only.
//!   No network intents or automatic transfer from inventory ammo boxes.

pub mod config;
pub mod muzzle;
#[cfg(test)]
mod tests;

pub(crate) fn contact_fx(
    point: [f32; 3],
    fallback: [f32; 3],
    normal: Option<[f32; 3]>,
    surface: Option<gwe_physics::ImpactSurface>,
    kind: BulletKind,
) -> ImpactFx {
    use gwe_physics::ImpactSurface::*;
    let normal = normal.filter(|v| {
        let len2 = v.iter().map(|x| x * x).sum::<f32>();
        len2.is_finite() && len2 > 1e-8
    });
    let mut fx = ImpactFx::new(point, normal.unwrap_or(fallback), IMPACT_DEFAULT_COLOR);
    if kind == BulletKind::ActorHit {
        fx.kind = ImpactKind::Sparks;
        return fx;
    }
    if kind == BulletKind::LevelImpact && normal.is_some() {
        use gwe_render::bullet_fx::MarkMaterial as Mark;
        fx.mark = Some(match surface {
            Some(Metal) => Mark::Metal,
            Some(Glass) => Mark::Glass,
            Some(Wood) => Mark::Wood,
            Some(Soil) => Mark::Soil,
            Some(Masonry) | None => Mark::Masonry,
        });
    }
    let Some(surface) = surface else { return fx };
    let (variant, tint, size, life) = match surface {
        Metal => (ImpactKind::Sparks, [1.0, 0.62, 0.19], 0.26, 0.11),
        Glass => (ImpactKind::Sparks, [0.58, 0.83, 1.0], 0.18, 0.08),
        Wood => (ImpactKind::Dust, [0.67, 0.38, 0.16], 0.21, 0.22),
        Masonry => (ImpactKind::Dust, [0.61, 0.59, 0.55], 0.29, 0.29),
        Soil => (ImpactKind::Dust, [0.44, 0.31, 0.17], 0.38, 0.38),
    };
    fx.kind = variant;
    fx.color = tint;
    fx.size = size;
    fx.life = life;
    fx
}

use gwe_core::fixed_clock::{FixedClock, FrameSchedule, PausePolicy};
use gwe_headless::sim::{
    BulletKind, ShotCommand, ShotEvent, ShotManager, ShotReject, NO_TICK,
};
use gwe_items::attachment::{
    silencer_node, AddonKind, AttachmentRegistries, Ort, SocketPath, WeaponAttachmentState,
    MOUNT_LEGACY_SILENCER,
};
use gwe_items::ItemRegistry;
use gwe_physics::{CharacterId, PhysicsWorld};
use gwe_render::{
    ImpactFx, ImpactKind, MuzzleFlash, Renderer, Tracer, IMPACT_DEFAULT_COLOR,
};
use crate::audio_app::AudioApp;

use config::{resolve_setup, WeaponSetup, WEAPON_HZ};
use crate::fire_feedback::{Profile, ShotClass, ShotWindow};
pub use config::WeaponError;
pub use muzzle::{camera_muzzle_fallback, muzzle_from_viewmodel};

/// Maximum weapon clock steps executed in one frame (spike guard).
pub const MAX_TICKS_PER_FRAME: u32 = 4;
/// Volume of the local player's `shot` voice (world-space at the muzzle).
pub const PLAYER_SHOT_VOLUME: f32 = 0.9;
/// Audio bank role tried for dry / jam / click events.
pub const CLICK_SOUND_ROLE: &str = "weapon_empty";
/// Audio bank role tried for reload events.
pub const RELOAD_SOUND_ROLE: &str = "weapon_reload";

/// Per-frame weapon input of the gameplay frame (`just_pressed` edges):
/// single shot per press, reload on press.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WeaponInput {
    /// `Action::Fire` just pressed.
    pub fire: bool,
    /// `Action::Reload` just pressed.
    pub reload: bool,
    /// Aiming presentation state for this update.
    pub aiming: bool,
}

/// Aim/fire ray of the local player: eye position and look direction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WeaponAim {
    /// Eye position in world space (hitscan origin).
    pub origin: [f32; 3],
    /// Look direction (normalised inside the shot manager).
    pub direction: [f32; 3],
}

/// Builds the fire ray from the first-person player state (eye + yaw/pitch,
/// the same look direction the player camera uses).
pub fn aim_from_player(player: &gwe_net_session::player::PlayerSystem) -> WeaponAim {
    let eye = player.controller.eye();
    let dir = gwe_net_session::player::look_dir(
        player.controller.player.yaw,
        player.controller.player.pitch,
    );
    WeaponAim {
        origin: eye.to_array(),
        direction: dir.to_array(),
    }
}

/// Sink of the bullet visual FX records (tracer / muzzle flash / impact):
/// implemented by the renderer in the app ([`RendererFx`]) and by a
/// recording sink in unit tests. Every call names the tick of the fact that
/// produced it (`plan 98 E1`); `true` means accepted, `false` means the sink
/// refused the record (full capacity) and the refusal is counted, never a
/// silent loss.
pub trait WeaponFxSink {
    /// Deferred playback for the local world owner. The normal renderer
    /// passes AudioApp directly and leaves these hooks inactive. Returns
    /// `true` when the deferred playback request was accepted.
    fn defer_shot(&mut self, _tick: u64, _origin: [f32; 3], _seed: u32, _suppressed: bool) -> bool {
        false
    }
    /// Deferred click/reload playback request; `true` when accepted.
    fn defer_click(&mut self, _tick: u64, _role: &'static str) -> bool {
        false
    }
    /// Advances the FX clocks by `dt` seconds.
    fn advance(&mut self, dt: f32);
    /// Spawns one muzzle flash; returns `true` when accepted.
    fn muzzle_flash(&mut self, tick: u64, flash: MuzzleFlash) -> bool;
    /// Spawns one tracer; returns `true` when accepted.
    fn tracer(&mut self, tick: u64, tracer: Tracer) -> bool;
    /// Spawns one impact billboard; returns `true` when accepted.
    fn impact(&mut self, tick: u64, impact: ImpactFx) -> bool;
}

/// [`WeaponFxSink`] over the existing renderer `bullet_fx` pools
/// (`push_muzzle_flash` / `push_tracer` / `push_bullet_impact` /
/// `advance_bullet_fx`). No dynamic lights are touched.
pub struct RendererFx<'a> {
    renderer: &'a mut Renderer,
}

impl<'a> RendererFx<'a> {
    /// Wraps the renderer for one weapon update.
    pub fn new(renderer: &'a mut Renderer) -> Self {
        Self { renderer }
    }
}

impl WeaponFxSink for RendererFx<'_> {
    fn advance(&mut self, dt: f32) {
        self.renderer.advance_bullet_fx(dt);
    }

    fn muzzle_flash(&mut self, _tick: u64, flash: MuzzleFlash) -> bool {
        self.renderer.push_muzzle_flash(flash)
    }

    fn tracer(&mut self, _tick: u64, tracer: Tracer) -> bool {
        self.renderer.push_tracer(tracer)
    }

    fn impact(&mut self, _tick: u64, impact: ImpactFx) -> bool {
        self.renderer.push_bullet_impact(impact)
    }
}

// Standalone hitscan emits adjacent events in one drain. Do not retain
// muzzle data across drains or borrow another shooter's hit on overflow.
fn shot_flash(
    muzzle: [f32; 3],
    direction: [f32; 3],
    class: ShotClass,
    aiming: bool,
    suppressed: bool,
) -> MuzzleFlash {
    let mut flash = MuzzleFlash::new(muzzle, direction);
    // Keep the strongest flash within the established light and smoke budget.
    let (size, life) = match class {
        ShotClass::Pistol => (0.50, 0.65),
        ShotClass::LargePistol => (0.58, 0.70),
        ShotClass::LightRifle => (0.72, 0.80),
        ShotClass::IntermediateRifle => (0.80, 0.85),
        ShotClass::FullPowerRifle => (0.88, 0.90),
        ShotClass::HeavyIntermediate | ShotClass::Shotgun => (0.94, 0.95),
        ShotClass::Unknown | ShotClass::HeavyRifle | ShotClass::Bmg => (1.0, 1.0),
    };
    flash.size *= size;
    flash.life *= life;
    if aiming {
        flash.size *= 0.60;
        flash.life *= 0.75;
    }
    if suppressed {
        flash.size *= 0.40;
        flash.life *= 0.65;
    }
    flash
}

fn paired_contact(next: Option<&ShotEvent>, tick: u64, shooter: u32, id: u64) -> Option<(u64, [f32; 3])> {
    match next {
        Some(ShotEvent::BulletImpact { tick: t, shooter: s, bullet, point, .. })
            if *bullet == id && (*t, *s) == (tick, shooter) => Some((*bullet, *point)),
        _ => None,
    }
}

/// Latest confirmed local weapon actions for presentation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct WeaponVisualFrame {
    pub tick: u64,
    pub fraction: f32,
    pub tick_seconds: f32,
    pub epoch: u64,
    pub shot_tick: Option<u64>,
    pub instance: Option<u64>,
    pub shots: ShotWindow,
    pub reload: Option<VisualReload>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReloadAnimation {
    Standard,
    Open,
    Insert,
    Close,
    ClearJam,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VisualReload {
    pub started: u64,
    pub ends: u64,
    pub empty: bool,
    pub animation: ReloadAnimation,
}

impl WeaponVisualFrame {
    pub fn seconds_since(self, tick: u64) -> Option<f32> {
        Some((self.tick.checked_sub(tick)? as f32 + self.fraction) * self.tick_seconds)
    }
}

/// Local player weapon state of the app (`--weapon <section>`).
///
/// The weapon owns the same [`FixedClock`] owner as the world (plan 62 §4 T1):
/// when a world clock drives the frame ([`WeaponApp::apply_schedule`]) it runs
/// exactly the world's tick numbers, and standalone (`--weapon` without
/// `--sim`, [`WeaponApp::update`]) its private owner keeps the fractional
/// remainder instead of zeroing the catch-up backlog.
pub struct WeaponApp {
    inventory: Option<(gwe_lua_api::SharedInventory, String)>,
    inventory_revision: Option<u64>,
    equipped: Option<u64>,
    setup: WeaponSetup,
    manager: ShotManager,
    shooter: u32,
    tick: u64,
    clock: FixedClock,
    auto_every: u64,
    events: Vec<ShotEvent>,
    visual_epoch: u64,
    visual_shot_tick: Option<u64>,
    feedback_profile: Profile,
    shot_class: ShotClass,
    aiming: bool,
    suppressed: bool,
    suppressor: Option<DetachableSuppressor>,
    shot_samples: [Vec<String>; 2],
    feedback_shots: ShotWindow,
    visual_reload: Option<VisualReload>,
    reload_started_empty: bool,
    shots_fired: u64,
    reloads_done: u64,
    dry_fires: u64,
    rejected: u64,
    events_drained: u64,
    /// FX / deferred playback requests refused by the sink (full channel).
    fx_refused: u64,
    tracers_spawned: u64,
    flashes_spawned: u64,
    impacts_spawned: u64,
    sounds_played: u64,
    clicks_played: u64,
    clicks_skipped: u64,
    click_notes: [bool; 2],
}

struct DetachableSuppressor {
    regs: AttachmentRegistries,
    state: WeaponAttachmentState,
    section: String,
    cvars: gwe_core::SharedCVars,
    requested_attached: bool,
}

impl DetachableSuppressor {
    fn new(
        regs: AttachmentRegistries,
        state: WeaponAttachmentState,
        section: &str,
        cvars: gwe_core::SharedCVars,
    ) -> Result<Self, String> {
        let addon = regs.attachment(section)
            .filter(|addon| addon.kind == AddonKind::Silencer)
            .ok_or_else(|| format!("{section} is not a configured suppressor"))?;
        if silencer_node(&regs, &state.tree).is_some_and(|id| {
            state.find(section).map(|node| node.id) != Some(id)
        }) {
            return Err(format!("{} already has a suppressor", state.weapon));
        }
        if addon.mount == MOUNT_LEGACY_SILENCER {
            let legacy = &regs.weapon(&state.weapon).ok_or("missing weapon sockets")?.legacy_weapon;
            if legacy.silencer_status != Some(2) || legacy.silencer_name.as_deref() != Some(section) {
                return Err(format!("{section} is not the detachable suppressor for {}", state.weapon));
            }
        }
        let mut controller = Self {
            regs,
            state,
            section: section.to_owned(),
            cvars,
            requested_attached: true,
        };
        controller.set_attached(true)?;
        let mut initial = controller.state.clone();
        let id = initial.find(section).ok_or("missing installed suppressor")?.id;
        initial.detach(&controller.regs, id).map_err(|why| why.code().to_owned())?;
        Ok(controller)
    }

    fn set_attached(&mut self, attach: bool) -> Result<(), String> {
        let installed = self.state.find(&self.section).map(|node| node.id);
        match (attach, installed) {
            (false, Some(id)) => {
                self.state.detach(&self.regs, id).map_err(|why| why.code().to_owned())?;
            }
            (true, None) => {
                let addon = self.regs.attachment(&self.section).ok_or("missing suppressor")?;
                if addon.mount == MOUNT_LEGACY_SILENCER {
                    self.state.attach(&self.regs, &self.section, &SocketPath::root("silencer"), Ort::Left)
                } else {
                    self.state.attach_auto(&self.regs, &self.section, Ort::Left)
                }.map_err(|why| why.code().to_owned())?;
            }
            _ => {}
        }
        Ok(())
    }

    fn sync(&mut self) -> bool {
        let attach = crate::cvars_app::lock(&self.cvars)
            .get_bool("weapon_suppressor_attached")
            .unwrap_or(true);
        if attach != self.requested_attached {
            self.requested_attached = attach;
            if let Err(why) = self.set_attached(attach) {
                log::warn!("weapon: suppressor '{}' update failed: {why}", self.section);
            }
        }
        self.state.find(&self.section).is_some()
    }
}

impl WeaponApp {
    pub(crate) fn bind_inventory(&mut self, bag: gwe_lua_api::SharedInventory) {
        self.inventory = Some((bag, self.setup.section.clone()));
        self.inventory_revision = None;
    }

    pub(crate) fn cancel_input(&mut self) {
        self.manager.cancel_input(self.shooter);
    }

    /// The standalone HUD weapon is outside the save container. Carry over
    /// its existing inventory, wear and random stream, never absolute tick
    /// deadlines, pending commands or impacts from the superseded world.
    pub(crate) fn begin_world(&mut self, tick: u64, remainder: f64) -> Result<(), String> {
        let previous = &self.manager.shooters[self.shooter as usize];
        let mut manager = ShotManager::new(WEAPON_HZ);
        let shooter = manager
            .try_add_shooter_with(previous.id, previous.peer, None, previous.rng, previous.config)
            .map_err(|e| format!("weapon: cannot initialize new world: {e:?}"))?;
        let next = &mut manager.shooters[shooter as usize];
        next.magazine = previous.magazine;
        next.reserve = previous.reserve;
        next.condition = previous.condition;
        next.misfire = previous.misfire;
        next.rng = previous.rng;
        manager.set_standalone_speed(self.manager.standalone_speed());
        self.manager = manager;
        self.shooter = shooter;
        self.events.clear();
        self.visual_epoch = self.visual_epoch.wrapping_add(1);
        self.visual_shot_tick = None;
        self.feedback_shots.clear();
        self.visual_reload = None;
        self.tick = tick;
        self.clock.restore(tick, remainder);
        Ok(())
    }

    // The device lives on the window thread. Count actual playback only
    // after ownership returns, never a request merely entering the queue.
    pub(crate) fn record_playback(&mut self, shots: u64, clicks: u64, skipped: u64) {
        self.sounds_played += shots;
        self.clicks_played += clicks;
        self.clicks_skipped += skipped;
    }

    /// Resolves `--weapon <section>`: `None` when the flag is absent (zero
    /// work — no `ShotManager`, no FX, no audio); an error when the flag is
    /// given but the section cannot be used (unknown / not a weapon / bad
    /// stats / registry missing).
    pub fn from_flag(
        registry: Option<&ItemRegistry>,
        section: Option<&str>,
        root: Option<&str>,
        auto_every: u64,
    ) -> Result<Option<Self>, WeaponError> {
        let Some(section) = section else {
            return Ok(None);
        };
        if section.trim().is_empty() {
            return Err(WeaponError::EmptySection);
        }
        let Some(registry) = registry else {
            return Err(WeaponError::UnknownSection(section.trim().to_owned()));
        };
        Self::from_section(registry, section, root, auto_every).map(Some)
    }

    /// Builds the weapon for an existing weapon `section` of `registry`.
    /// `auto_every` > 0 fires one synthetic shot every N weapon ticks and
    /// reloads when the magazine is empty (`--weapon-auto`, tests/benches).
    pub fn from_section(
        registry: &ItemRegistry,
        section: &str,
        root: Option<&str>,
        auto_every: u64,
    ) -> Result<Self, WeaponError> {
        let setup = resolve_setup(registry, section, root)?;
        let config = config::config_from_registry(registry, &setup.section, WEAPON_HZ)?;
        let shot_class = ShotClass::from_ammo(&setup.ammo_class);
        let feedback_profile = registry.configs()
            .and_then(|db| db.value(&setup.section, "gwe_shot_camera"))
            .and_then(|value| Profile::parse(value).or_else(|| {
                log::warn!("weapon: [{}] invalid gwe_shot_camera value {:?}", setup.section, value);
                None
            }))
            .unwrap_or_else(|| shot_class.camera_profile());
        let suppressed = registry.configs()
            .and_then(|db| db.value(&setup.section, "silencer_status")) == Some("1");
        let shot_samples = [false, true].map(|mode| config::local_shot_samples(registry, &setup.section, mode));
        let mut manager = ShotManager::new(WEAPON_HZ);
        // Deterministic seed (0 derives from id/peer/actor): the local player
        // shooter has no network peer and no agent body.
        let shooter = manager.add_shooter_with(1, 0, None, 0, config);
        if shooter == u32::MAX {
            return Err(WeaponError::BadNumber {
                section: setup.section.clone(),
                field: "shooter",
                reason: "shot manager shooter table is full",
            });
        }
        Ok(Self {
            inventory: None,
            inventory_revision: None,
            equipped: None,
            setup,
            manager,
            shooter,
            tick: 0,
            clock: FixedClock::new(WEAPON_HZ, MAX_TICKS_PER_FRAME),
            auto_every,
            events: Vec::with_capacity(16),
            visual_epoch: 0,
            visual_shot_tick: None,
            feedback_profile,
            shot_class,
            aiming: false,
            suppressed,
            suppressor: None,
            shot_samples,
            feedback_shots: ShotWindow::default(),
            visual_reload: None,
            reload_started_empty: false,
            shots_fired: 0,
            reloads_done: 0,
            dry_fires: 0,
            rejected: 0,
            events_drained: 0,
            fx_refused: 0,
            tracers_spawned: 0,
            flashes_spawned: 0,
            impacts_spawned: 0,
            sounds_played: 0,
            clicks_played: 0,
            clicks_skipped: 0,
            click_notes: [false; 2],
        })
    }

    pub(crate) fn configure_suppressor(
        &mut self,
        root: &str,
        section: &str,
        cvars: gwe_core::SharedCVars,
    ) -> Result<(), String> {
        if self.suppressed {
            return Err(format!("{} has a built-in suppressor", self.setup.section));
        }
        let regs = AttachmentRegistries::from_configs(std::path::Path::new(root));
        let state = WeaponAttachmentState::with_defaults(&regs, &self.setup.section);
        let mut suppressor = DetachableSuppressor::new(regs, state, section, cvars)?;
        self.suppressed = suppressor.sync();
        self.suppressor = Some(suppressor);
        Ok(())
    }

    pub(crate) fn shot_samples(&self) -> &[Vec<String>; 2] {
        &self.shot_samples
    }

    /// Resolved setup (section, mapped stats, model + source).
    #[allow(dead_code)]
    pub fn setup(&self) -> &WeaponSetup {
        &self.setup
    }

    /// HUD viewmodel model resolved from the item visual (used when
    /// `--viewmodel` is not given).
    pub fn viewmodel_model(&self) -> Option<&str> {
        self.setup.viewmodel_model.as_deref()
    }

    /// One-line weapon summary (section, damage, rpm, mag, model, source;
    /// deferred `fire_modes` / `ammo_class`).
    pub fn summary_line(&self) -> String {
        let s = &self.setup;
        let interval = self
            .manager
            .shooters
            .get(self.shooter as usize)
            .map(|sh| sh.config.interval_ticks)
            .unwrap_or(0);
        format!(
            "weapon: section '{}' | damage {:.2} | rpm {:.0} | mag {} (reserve {}) | interval {} ticks @ {} Hz | model '{}' | source {} | fire_modes {:?} | ammo_class {:?} (auto/queue later)",
            s.section,
            s.damage,
            s.rpm,
            s.magazine,
            s.reserve,
            interval,
            WEAPON_HZ,
            s.viewmodel_model.as_deref().unwrap_or("none"),
            s.model_source,
            s.fire_modes,
            s.ammo_class
        )
    }

    /// One-line run summary of shots, FX records, reloads and sound stats.
    pub(crate) fn visual_frame(&self) -> WeaponVisualFrame {
        let step = self.clock.step();
        WeaponVisualFrame {
            tick: self.tick,
            fraction: (self.clock.remainder() / step).clamp(0.0, 1.0) as f32,
            tick_seconds: step as f32,
            epoch: self.visual_epoch,
            shot_tick: self.visual_shot_tick,
            instance: self.equipped,
            shots: self.feedback_shots,
            reload: self.visual_reload,
        }
    }

    pub fn stats_line(&self) -> String {
        let (magazine, reserve) = self.ammo();
        format!(
            "weapon: {} shot(s), {} event(s) | tracers {}, flashes {}, impacts {}, shot sound(s) {} | reloads {} | dry fires {} | rejected {} | click sounds {} played / {} skipped | magazine {}/{} reserve {} | feedback overwrites {}",
            self.shots_fired,
            self.events_drained,
            self.tracers_spawned,
            self.flashes_spawned,
            self.impacts_spawned,
            self.sounds_played,
            self.reloads_done,
            self.dry_fires,
            self.rejected,
            self.clicks_played,
            self.clicks_skipped,
            magazine,
            self.setup.magazine,
            reserve,
            self.feedback_shots.overwritten
        )
    }

    /// Current weapon tick (local 60 Hz clock).
    #[allow(dead_code)]
    pub fn tick(&self) -> u64 {
        self.tick
    }

    pub fn set_projectile_speed(&mut self, speed: u32) -> bool {
        self.manager.set_standalone_speed(speed)
    }

    /// Standalone shot manager (diagnostics / tests).
    #[allow(dead_code)]
    pub fn manager(&self) -> &ShotManager {
        &self.manager
    }

    /// `(magazine, reserve)` of the local shooter.
    pub fn ammo(&self) -> (u32, u32) {
        self.manager
            .shooters
            .get(self.shooter as usize)
            .map(|s| (s.magazine, s.reserve))
            .unwrap_or((0, 0))
    }

    /// Shots fired so far (tests / diagnostics).
    #[allow(dead_code)]
    pub fn shots_fired(&self) -> u64 {
        self.shots_fired
    }

    /// Completed reloads so far.
    #[allow(dead_code)]
    pub fn reloads_done(&self) -> u64 {
        self.reloads_done
    }

    /// Dry fires so far.
    #[allow(dead_code)]
    pub fn dry_fires(&self) -> u64 {
        self.dry_fires
    }

    /// Rejected commands so far.
    #[allow(dead_code)]
    pub fn rejected(&self) -> u64 {
        self.rejected
    }

    /// FX / deferred playback requests refused by the sink (plan 98 A/1).
    pub fn fx_refused(&self) -> u64 {
        self.fx_refused
    }

    /// Standalone weapon driver (`--weapon` without a world clock): schedules
    /// the frame with the weapon's own [`FixedClock`] (rate [`WEAPON_HZ`], cap
    /// [`MAX_TICKS_PER_FRAME`], same rule as the world) and runs exactly those
    /// ticks.
    ///
    /// `raw_dt` is the real frame delta in seconds (the clock clamps it to
    /// [`gwe_core::fixed_clock::MAX_FRAME_DT`] and reports the clipped part);
    /// a non-finite or negative delta contributes no time. `physics` is the
    /// app's physics world and `exclude_character` the player's own capsule;
    /// `muzzle` is the HUD viewmodel muzzle world position of this frame
    /// (camera offset fallback when `None`). Returns the frame schedule.
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        raw_dt: f32,
        input: WeaponInput,
        aim: WeaponAim,
        physics: &dyn PhysicsWorld,
        exclude_character: Option<CharacterId>,
        muzzle: Option<[f32; 3]>,
        fx: &mut dyn WeaponFxSink,
        audio: Option<&mut AudioApp>,
    ) -> FrameSchedule {
        self.update_paused(
            raw_dt,
            false,
            input,
            aim,
            physics,
            exclude_character,
            muzzle,
            fx,
            audio,
        )
    }

    /// Runs one scheduling decision of the world clock (plan 62 §4 T1): the
    /// weapon runs exactly `plan.ticks()` — the same tick numbers as the world
    /// physics of the frame — and keeps its private clock in step with the
    /// world's remainder, so the two never disagree on a later frame.
    ///
    /// The frame's one-shot input (`input.fire` / `input.reload`) is queued
    /// once here, before any catch-up tick; the queued commands are consumed by
    /// the first executed tick only, so a four-step catch-up never fires a
    /// single press four times. `visual_dt` advances the bullet FX clock on its
    /// own (`0` while paused). Returns the number of weapon ticks run.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_schedule(
        &mut self,
        plan: &FrameSchedule,
        visual_dt: f32,
        input: WeaponInput,
        aim: WeaponAim,
        physics: &dyn PhysicsWorld,
        exclude_character: Option<CharacterId>,
        muzzle: Option<[f32; 3]>,
        fx: &mut dyn WeaponFxSink,
        audio: Option<&mut AudioApp>,
    ) -> u32 {
        let _z = gwe_profiler::zone!("weapon/update");
        let dt = if visual_dt.is_finite() {
            visual_dt.clamp(0.0, 0.25)
        } else {
            0.0
        };
        if dt > 0.0 {
            fx.advance(dt);
        }
        self.step_schedule(plan, input, aim, physics, exclude_character, |_| {});
        if plan.steps > 0 {
            self.present_schedule(aim, physics, muzzle, fx, audio);
        }
        plan.steps
    }

    pub(crate) fn step_schedule(
        &mut self,
        plan: &FrameSchedule,
        input: WeaponInput,
        aim: WeaponAim,
        physics: &dyn PhysicsWorld,
        exclude_character: Option<CharacterId>,
        mut on_segments: impl FnMut(&[gwe_headless::sim::FlightSegment]),
    ) {
        self.aiming = input.aiming;
        if let Some(suppressor) = self.suppressor.as_mut() {
            self.suppressed = suppressor.sync();
        }
        // Queue the frame input once, before the first catch-up tick.
        if input.fire {
            self.queue_fire(aim);
        }
        if input.reload {
            self.queue_reload();
        }
        self.clock.restore(plan.last_tick, plan.remainder);
        for tick in plan.ticks() {
            self.step_tick(tick, aim, physics, exclude_character);
            on_segments(self.manager.flight_segments());
        }
    }

    pub(crate) fn standalone_schedule(&mut self, dt: f32, paused: bool) -> FrameSchedule {
        self.clock.schedule(dt, PausePolicy::from_paused(paused))
    }

    pub(crate) fn present_schedule(
        &mut self,
        aim: WeaponAim,
        physics: &dyn PhysicsWorld,
        muzzle: Option<[f32; 3]>,
        fx: &mut dyn WeaponFxSink,
        audio: Option<&mut AudioApp>,
    ) {
        let muzzle = muzzle.or_else(|| Some(camera_muzzle_fallback(aim.origin, aim.direction)));
        self.drain_events(physics, muzzle, fx, audio);
    }

    /// Schedules one frame under an explicit pause policy (standalone driver
    /// with a pause flag): `PausePolicy::Hold` freezes the remainder and alpha
    /// and runs no step.
    #[allow(clippy::too_many_arguments)]
    pub fn update_paused(
        &mut self,
        raw_dt: f32,
        paused: bool,
        input: WeaponInput,
        aim: WeaponAim,
        physics: &dyn PhysicsWorld,
        exclude_character: Option<CharacterId>,
        muzzle: Option<[f32; 3]>,
        fx: &mut dyn WeaponFxSink,
        audio: Option<&mut AudioApp>,
    ) -> FrameSchedule {
        let plan = self.standalone_schedule(raw_dt, paused);
        let visual_dt = if paused || !raw_dt.is_finite() {
            0.0
        } else {
            raw_dt.clamp(0.0, 0.25)
        };
        self.apply_schedule(
            &plan,
            visual_dt,
            input,
            aim,
            physics,
            exclude_character,
            muzzle,
            fx,
            audio,
        );
        plan
    }

    /// Standalone weapon clock remainder (seconds within the current step),
    /// used to carry the weapon clock across a successful load without a
    /// world simulation (plan 101A/S3).
    pub(crate) fn remainder(&self) -> f64 {
        self.clock.remainder()
    }

    /// Current tick number of the weapon (the last executed tick).
    #[allow(dead_code)]
    pub fn tick_counter(&self) -> u64 {
        self.tick
    }

    fn queue_fire(&mut self, aim: WeaponAim) {
        let cmd = ShotCommand::fire(self.shooter, aim.origin, aim.direction);
        if !self.manager.queue_command(cmd, self.tick) {
            log::warn!("weapon: command queue full — fire dropped");
        }
    }

    fn queue_reload(&mut self) {
        let cmd = ShotCommand::reload(self.shooter);
        if !self.manager.queue_command(cmd, self.tick) {
            log::warn!("weapon: command queue full — reload dropped");
        }
    }

    /// Runs one fixed weapon tick numbered `tick` (the schedule's number, the
    /// same the world tick of this frame carries).
    fn step_tick(
        &mut self,
        tick: u64,
        aim: WeaponAim,
        physics: &dyn PhysicsWorld,
        exclude: Option<CharacterId>,
    ) {
        // The simulation owner also uses this path. Never lock the inventory
        // during audio, rendering or Lua dispatch. Bare --weapon benchmarks
        // skip the lookup after the first miss until inventory changes.
        if let Some((bag, _)) = self.inventory.as_ref() {
            let revision = bag.revision();
            let may_consume = self.manager.pending_commands() != 0
                || (self.auto_every > 0 && tick % self.auto_every == 0);
            if self.inventory_revision != Some(revision) || may_consume {
                self.inventory_revision = Some(revision);
                let (inventory, section) = self.inventory.take().unwrap();
                let bound = inventory.equipped_shot_tick(&section, |id, rounds| {
                    let shooter = &mut self.manager.shooters[self.shooter as usize];
                    if self.equipped != Some(id) {
                        shooter.reload_stage = gwe_headless::sim::ShotReloadStage::None;
                        shooter.reload_end_tick = NO_TICK;
                        shooter.reload_stage_end_tick = NO_TICK;
                        shooter.reload_rounds_left = 0;
                        shooter.reload_clear_jam = false;
                        shooter.misfire = false;
                        self.visual_reload = None;
                        self.visual_shot_tick = None;
                        self.feedback_shots.clear();
                        self.visual_epoch = self.visual_epoch.wrapping_add(1);
                    }
                    self.equipped = Some(id);
                    shooter.magazine = u32::from(rounds);
                    // Synthetic bench reserve must never refill a persistent copy.
                    shooter.reserve = 0;
                    self.step_manager(tick, aim, physics, exclude);
                    rounds.saturating_sub(self.ammo().0 as u16)
                });
                self.inventory = Some((inventory, section));
                if bound {
                    return;
                }
                if self.equipped.is_some() {
                    self.feedback_shots.clear();
                    let shooter = &mut self.manager.shooters[self.shooter as usize];
                    shooter.magazine = 0;
                    shooter.reserve = 0;
                }
            }
        }
        self.step_manager(tick, aim, physics, exclude);
    }

    fn step_manager(&mut self, tick: u64, aim: WeaponAim, physics: &dyn PhysicsWorld, exclude: Option<CharacterId>) {
        self.tick = tick;
        if self.auto_every > 0 && self.tick % self.auto_every == 0 {
            self.auto_fire(aim);
        }
        let first_event = self.manager.events().len();
        self.manager.step_standalone(physics, self.tick, exclude);
        if self.manager.events().len() != first_event {
            self.capture_visual_events(first_event);
        }
    }

    /// Read the events of this tick while their stage deadlines and ammo are
    /// current. The later FX drain can span several weapon ticks.
    fn capture_visual_events(&mut self, first_event: usize) {
        use gwe_headless::sim::ShotReloadStage;
        let shooter = &self.manager.shooters[self.shooter as usize];
        for &event in &self.manager.events()[first_event..] {
            match event {
                ShotEvent::ShotFired { tick, bullet, shooter, .. } if shooter == self.shooter => {
                    self.visual_shot_tick = Some(tick);
                    self.feedback_shots.push(bullet, tick, self.feedback_profile, self.clock.step() as f32);
                }
                ShotEvent::ReloadStarted { tick, .. } => {
                    self.visual_shot_tick = None;
                    self.reload_started_empty = shooter.magazine == 0;
                    let animation = if shooter.reload_clear_jam {
                        ReloadAnimation::ClearJam
                    } else if shooter.config.tri_state_reload {
                        ReloadAnimation::Open
                    } else {
                        ReloadAnimation::Standard
                    };
                    self.visual_reload = Some(VisualReload {
                        started: tick,
                        ends: shooter.reload_stage_end_tick,
                        empty: self.reload_started_empty,
                        animation,
                    });
                }
                ShotEvent::ReloadStage { tick, stage, .. } => {
                    let (animation, empty) = match stage {
                        ShotReloadStage::Mid => (ReloadAnimation::Insert, shooter.magazine == 0),
                        ShotReloadStage::End => (ReloadAnimation::Close, self.reload_started_empty),
                        _ => continue,
                    };
                    self.visual_reload = Some(VisualReload {
                        started: tick,
                        ends: shooter.reload_stage_end_tick,
                        empty,
                        animation,
                    });
                }
                ShotEvent::Reloaded { .. } | ShotEvent::ReloadCancelled { .. }
                | ShotEvent::JamCleared { .. } => self.visual_reload = None,
                ShotEvent::Misfire { .. } => self.visual_shot_tick = None,
                _ => {}
            }
        }
    }

    /// Synthetic benchmark/test firing (`--weapon-auto`): one fire per
    /// `auto_every` ticks, with automatic reloads and jam clearing.
    fn auto_fire(&mut self, aim: WeaponAim) {
        let Some(s) = self.manager.shooters.get(self.shooter as usize) else {
            return;
        };
        if s.reload_end_tick != NO_TICK {
            return;
        }
        if s.misfire || s.magazine == 0 {
            if s.magazine == 0 && s.reserve == 0 {
                return;
            }
            let cmd = ShotCommand::reload(self.shooter);
            let _ = self.manager.queue_command(cmd, self.tick);
        } else {
            let cmd = ShotCommand::fire(self.shooter, aim.origin, aim.direction);
            let _ = self.manager.queue_command(cmd, self.tick);
        }
    }

    fn drain_events(
        &mut self,
        physics: &dyn PhysicsWorld,
        muzzle: Option<[f32; 3]>,
        fx: &mut dyn WeaponFxSink,
        mut audio: Option<&mut AudioApp>,
    ) {
        if self.manager.events().is_empty() {
            return;
        }
        self.events.clear();
        self.events.extend_from_slice(self.manager.events());
        self.manager.clear_events();
        self.events_drained += self.events.len() as u64;
        for i in 0..self.events.len() {
            self.handle_event(i, physics, muzzle, fx, audio.as_deref_mut());
        }
    }

    fn handle_event(
        &mut self,
        index: usize,
        physics: &dyn PhysicsWorld,
        muzzle: Option<[f32; 3]>,
        fx: &mut dyn WeaponFxSink,
        mut audio: Option<&mut AudioApp>,
    ) {
        match self.events[index] {
            ShotEvent::ShotFired {
                bullet,
                tick,
                shooter,
                origin,
                direction,
                seed,
                ammo,
                ..
            } => {
                // Standalone hitscan emits the contact immediately after the
                // shot. Never use another tick's impact if the queue was cut.
                let pair = paired_contact(self.events.get(index + 1), tick, shooter, bullet);
                let contact = pair.map(|(_, point)| point);
                let muzzle_pos = muzzle::clip_to_cover(
                    physics,
                    origin,
                    muzzle.unwrap_or_else(|| camera_muzzle_fallback(origin, direction)),
                    contact,
                );
                let flash = shot_flash(muzzle_pos, direction, self.shot_class, self.aiming, self.suppressed);
                if fx.muzzle_flash(tick, flash) {
                    self.flashes_spawned += 1;
                } else {
                    self.fx_refused += 1;
                }
                if let Some(a) = audio.as_deref_mut() {
                    if a.play_weapon_shot(muzzle_pos, PLAYER_SHOT_VOLUME, seed, self.suppressed) {
                        self.sounds_played += 1;
                    }
                } else if !fx.defer_shot(tick, muzzle_pos, seed, self.suppressed) {
                    self.fx_refused += 1;
                }
                if let Some((bullet, point)) = pair {
                    let start = muzzle::tracer_start(physics, origin, muzzle_pos, point);
                    if fx.tracer(tick, Tracer::new(start, point)) {
                        self.tracers_spawned += 1;
                    } else {
                        self.fx_refused += 1;
                    }
                    log::trace!("weapon: tracer bullet {bullet} seed {seed:#010x}");
                }
                self.shots_fired += 1;
                log::info!(
                    "weapon: shot #{} tick {} shooter {} seed {:#010x} ammo {} | muzzle ({:.2}, {:.2}, {:.2})",
                    self.shots_fired,
                    tick,
                    shooter,
                    seed,
                    ammo,
                    muzzle_pos[0],
                    muzzle_pos[1],
                    muzzle_pos[2]
                );
            }
            ShotEvent::BulletImpact {
                tick,
                bullet,
                shooter,
                kind,
                point,
                normal: contact_normal,
                surface,
                ..
            } => {
                let normal = match index.checked_sub(1).and_then(|i| self.events.get(i)) {
                    Some(ShotEvent::ShotFired { direction, tick: t, shooter: s, bullet: id, .. })
                        if *id == bullet && (*t, *s) == (tick, shooter) => [-direction[0], -direction[1], -direction[2]],
                    _ => [0.0, 1.0, 0.0],
                };
                if self.manager.standalone_speed() != 0 && !matches!(
                    index.checked_sub(1).and_then(|i| self.events.get(i)),
                    Some(ShotEvent::ShotFired { bullet: id, .. }) if *id == bullet
                ) {
                    if let Some(record) = self.manager.bullets().find(|r| r.id == bullet) {
                        if fx.tracer(tick, Tracer::new(record.origin, point)) {
                            self.tracers_spawned += 1;
                        } else {
                            self.fx_refused += 1;
                        }
                    }
                }
                let mut impact_ok = false;
                if kind != BulletKind::Miss {
                    let impact = contact_fx(point, normal, contact_normal, surface, kind);
                    impact_ok = fx.impact(tick, impact);
                    if impact_ok {
                        self.impacts_spawned += 1;
                    } else {
                        self.fx_refused += 1;
                    }
                }
                log::info!(
                    "weapon: impact bullet {} tick {} {:?} at ({:.2}, {:.2}, {:.2}) | material {surface:?} | impact {}",
                    bullet,
                    tick,
                    kind,
                    point[0],
                    point[1],
                    point[2],
                    if kind == BulletKind::Miss {
                        "none (miss)"
                    } else if impact_ok {
                        "on"
                    } else {
                        "off"
                    }
                );
            }
            ShotEvent::DryFire { tick, .. } => {
                self.dry_fires += 1;
                self.try_click(tick, audio, CLICK_SOUND_ROLE, 0, fx);
                log::info!("weapon: dry fire tick {tick} (magazine empty)");
            }
            ShotEvent::Jammed { tick, .. } => {
                self.try_click(tick, audio, CLICK_SOUND_ROLE, 0, fx);
                log::info!("weapon: jammed click tick {tick} (reload to clear the jam)");
            }
            ShotEvent::Misfire {
                tick,
                condition,
                probability,
                ..
            } => {
                self.try_click(tick, audio, CLICK_SOUND_ROLE, 0, fx);
                log::info!(
                    "weapon: misfire tick {tick} (jammed, condition {condition:.3}, probability {probability:.3})"
                );
            }
            ShotEvent::ReloadStarted {
                tick,
                reload_end_tick,
                ..
            } => {
                self.try_click(tick, audio.as_deref_mut(), RELOAD_SOUND_ROLE, 1, fx);
                log::info!("weapon: reload started tick {tick}, ends at tick {reload_end_tick}");
            }
            ShotEvent::Reloaded {
                tick,
                magazine,
                reserve,
                ..
            } => {
                self.reloads_done += 1;
                log::info!(
                    "weapon: reloaded tick {tick} | magazine {magazine} reserve {reserve}"
                );
            }
            ShotEvent::ReloadStage {
                tick,
                stage,
                reload_end_tick,
                ..
            } => {
                log::debug!(
                    "weapon: reload stage {stage:?} tick {tick}, ends at tick {reload_end_tick}"
                );
            }
            ShotEvent::ReloadCancelled { tick, stage, .. } => {
                log::info!("weapon: reload cancelled tick {tick} at stage {stage:?}");
            }
            ShotEvent::JamCleared {
                tick,
                magazine,
                reserve,
                ..
            } => {
                log::info!(
                    "weapon: jam cleared tick {tick} | magazine {magazine} reserve {reserve}"
                );
            }
            ShotEvent::Rejected { tick, reason, .. } => {
                self.rejected += 1;
                match reason {
                    ShotReject::Cooldown
                    | ShotReject::Reloading
                    | ShotReject::NotReloading => {
                        log::debug!("weapon: command rejected at tick {tick}: {reason:?}");
                    }
                    ShotReject::NothingToReload => {
                        self.try_click(tick, audio, CLICK_SOUND_ROLE, 0, fx);
                        log::info!(
                            "weapon: nothing to reload at tick {tick} (magazine full or reserve empty)"
                        );
                    }
                    other => {
                        log::warn!("weapon: command rejected at tick {tick}: {other:?}");
                    }
                }
            }
            ShotEvent::ConditionChanged {
                condition_before,
                condition_after,
                ..
            } => {
                log::debug!(
                    "weapon: condition {condition_before:.3} -> {condition_after:.3}"
                );
            }
            ShotEvent::Damage { amount, target, .. } => {
                log::debug!("weapon: damage event (target {target}, amount {amount:.2})");
            }
        }

    }

    /// Plays a bank role for a click/reload event when loaded; otherwise
    /// counts it skipped and logs one note per role. `tick` is the tick of
    /// the fact that requested the sound; a refused deferred request is
    /// counted on the sink side.
    fn try_click(
        &mut self,
        tick: u64,
        audio: Option<&mut AudioApp>,
        role: &'static str,
        note_index: usize,
        fx: &mut dyn WeaponFxSink,
    ) {
        if audio.is_none() && fx.defer_click(tick, role) {
            return;
        }
        if let Some(a) = audio {
            if a.has_sound(role) && a.play_click(role) {
                self.clicks_played += 1;
                return;
            }
        }
        self.clicks_skipped += 1;
        if !self.click_notes[note_index] {
            self.click_notes[note_index] = true;
            log::info!(
                "weapon: sound role '{role}' is not in the audio bank — matching click/reload sounds skipped"
            );
        }
    }
}
