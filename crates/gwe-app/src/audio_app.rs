//! Application-level sound of the windowed app.
//!
//! [`AudioApp`] owns the `cpal`/symphonia backend (`gwe-audio-cpal`), the sound
//! bank built from [`Config::root`]'s `gamedata/sounds` (`gwe-sound`) and the
//! per-frame [`SoundDirector`] update:
//!
//! * listener pose from the player camera (`PlayerSystem`: feet + eye height,
//!   look direction of `yaw`/`pitch`);
//! * material-specific footsteps at visible, confirmed half-cycle contacts;
//! * NPC combat shots from the simulation's `ShotEvent::ShotFired` events
//!   (`--sim --combat`), played positionally at the shooter (never as a
//!   non-spatial voice in the listener's head);
//! * one looping ambient sound for the level.
//!
//! Missing audio hardware is not an error: `CpalAudio::start` falls back to the
//! null backend (logged) and a start failure only logs a warning — the app
//! keeps running silently.
//!
//! The `shot` role only accepts real weapon samples; a voice phrase is never a
//! fallback. When no weapon sample exists (the light test root), a synthesized
//! gunshot placeholder is registered instead.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use gwe_assets_xray::footsteps::{actor_steps, ActorSteps};
use gwe_audio::{AudioEngine, ListenerPose, SoundId, VoiceId};
use gwe_audio_cpal::{AudioConfig, CpalAudio};
use gwe_sound::{
    synth, BankConfig, DirectorConfig, PlayerState, PositionalShot, SimSnapshot, SoundBank,
    SoundDirector, StepMix, VoiceKind, DEFAULT_NPC_SHOT_VOICES, DEFAULT_NPC_STEP_VOICES,
};

use crate::player::PlayerSystem;
use crate::world_view::{WorldView, NPC_STEP_RADIUS};

/// Maximum number of simultaneous voices (matches the audio engine budget).
pub const MAX_VOICES: usize = 32;

/// Sounds larger than this are skipped (keeps huge ambient tracks out of the
/// start-up decode).
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Upper bound of decoded PCM memory kept in the bank.
const MAX_TOTAL_PCM_BYTES: usize = 64 * 1024 * 1024;

/// Logical sound role -> candidate files relative to the game root. The first
/// existing file wins: full GlobalWar data first, then the light test root
/// (`D:\Games\GlobalWarRust`) placeholder files.
const ROLE_CANDIDATES: &[(&str, &[&str])] = &[
    (
        "footstep_a",
        &[
            "gamedata/sounds/material/human/step/asphalt1.ogg",
        ],
    ),
    (
        "footstep_b",
        &[
            "gamedata/sounds/material/human/step/asphalt2.ogg",
        ],
    ),
    (
        // Real gunshot samples only (`sounds/weapons/...`); a voice phrase is
        // never a shot fallback. Without a sample the synthetic placeholder is
        // registered below.
        "shot",
        &[
            "gamedata/sounds/weapons/ak/ak_shoot1.ogg",
            "gamedata/sounds/weapons/ak/ak_shoot.ogg",
        ],
    ),
    ("detector_beep", &["gamedata/sounds/detectors/art_beep1.ogg"]),
    ("swim_enter", &[
        "gamedata/sounds/material/water/walk/f_inwater.ogg",
        "gamedata/sounds/material/actor/step/n_water_1.ogg",
    ]),
    ("swim_left", &[
        "gamedata/sounds/material/water/walk/f_lwading.ogg",
        "gamedata/sounds/material/actor/step/n_water_2.ogg",
    ]),
    ("swim_right", &[
        "gamedata/sounds/material/water/walk/f_rwading.ogg",
        "gamedata/sounds/material/actor/step/n_water_3.ogg",
    ]),
    ("swim_exit", &[
        "gamedata/sounds/material/water/walk/f_outwater.ogg",
        "gamedata/sounds/material/actor/step/n_water_4.ogg",
    ]),
    (
        "ambient",
        &[
            "gamedata/sounds/ambient/background/marsh_bkg_1.ogg",
            "gamedata/sounds/intro_music_1.ogg",
        ],
    ),
];

/// Player snapshot for the sound director, taken from the play-mode system.
pub fn player_state(player: &PlayerSystem) -> PlayerState {
    let p = &player.controller.player;
    PlayerState {
        position: [p.position.x, p.position.y, p.position.z],
        velocity: [p.velocity.x, p.velocity.y, p.velocity.z],
        grounded: p.grounded,
        yaw: p.yaw,
        pitch: p.pitch,
        eye_height: player.controller.cfg.eye_height,
    }
}

pub(crate) fn listener_position(player: &PlayerSystem) -> [f32; 3] {
    player_state(player).listener_pose().position
}

#[derive(Default)]
struct FootstepCursor {
    contact: Option<(u64, u64)>,
}

impl FootstepCursor {
    fn crossed(&mut self, gait_cycles: Option<(u64, f64)>, paused: bool) -> bool {
        let contact = gait_cycles.map(|(epoch, cycles)| (epoch, (cycles * 2.0) as u64));
        let previous = std::mem::replace(&mut self.contact, contact);
        // A late frame consumes the newest contact once. Entering a level,
        // rewinding prediction or unpausing must not replay old voices.
        !paused && previous.zip(contact).is_some_and(|((old, before), (new, after))| {
            old == new && before < after
        })
    }
}

const NPC_STEPS_PER_FRAME: usize = 4;

const SWIM_STROKE_DISTANCE: f32 = 1.15;

#[derive(Clone, Copy)]
struct SwimSample {
    epoch: u64,
    swimming: bool,
    position: glam::Vec3,
}

#[derive(Debug, PartialEq, Eq)]
enum SwimCue {
    Enter,
    Left,
    Right,
    Exit,
}

#[derive(Default)]
struct SwimCursor {
    sample: Option<SwimSample>,
    distance: f32,
    right: bool,
}

impl SwimCursor {
    fn advance(&mut self, sample: Option<SwimSample>, paused: bool) -> Option<SwimCue> {
        let previous = std::mem::replace(&mut self.sample, sample);
        let (Some(previous), Some(sample)) = (previous, sample) else {
            self.distance = 0.;
            self.right = false;
            return None;
        };
        let delta = sample.position.distance(previous.position);
        let continuous = previous.epoch == sample.epoch && delta.is_finite() && delta <= 3.;
        if paused || !continuous || previous.swimming != sample.swimming {
            self.distance = 0.;
            self.right = false;
            if !paused && continuous {
                return match (previous.swimming, sample.swimming) {
                    (false, true) => Some(SwimCue::Enter),
                    (true, false) => Some(SwimCue::Exit),
                    _ => None,
                };
            }
            return None;
        }
        if !sample.swimming {
            return None;
        }
        self.distance += delta;
        if self.distance < SWIM_STROKE_DISTANCE {
            return None;
        }
        // A delayed frame plays at most one stroke.
        self.distance %= SWIM_STROKE_DISTANCE;
        self.right = !self.right;
        Some(if self.right { SwimCue::Left } else { SwimCue::Right })
    }
}

#[derive(Clone, Copy)]
struct NpcStep {
    support: Option<[f32; 3]>,
    position: [f32; 3],
    distance_sq: f32,
    speed: f32,
    tick: u64,
    material: Option<u16>,
}

fn nearby_npc_steps(
    world: &WorldView,
    after_tick: u64,
    listener: [f32; 3],
) -> ([NpcStep; NPC_STEPS_PER_FRAME], u64) {
    let mut steps = [NpcStep {
        support: None,
        position: [0.; 3],
        distance_sq: f32::INFINITY,
        speed: 0.,
        tick: 0,
        material: None,
    }; NPC_STEPS_PER_FRAME];
    let listener = glam::Vec3::from_array(listener);
    let mut audible = 0u64;
    for contact in world.npc_contacts() {
        if contact.tick <= after_tick {
            continue;
        }
        let Some(distance_sq) = contact.audible_distance_sq(listener) else {
            continue;
        };
        audible += 1;
        let rank = steps.partition_point(|step| step.distance_sq <= distance_sq);
        if rank < steps.len() {
            steps.copy_within(rank..NPC_STEPS_PER_FRAME - 1, rank + 1);
            steps[rank] = NpcStep {
                support: contact.feet,
                position: contact.position,
                distance_sq,
                speed: contact.speed,
                tick: contact.tick,
                material: contact.material,
            };
        }
    }
    (steps, audible.saturating_sub(NPC_STEPS_PER_FRAME as u64))
}

fn new_npc_step_tick(cursor: &mut Option<(u64, u64)>, world: Option<&WorldView>) -> Option<u64> {
    let stamp = world.map(|world| {
        let header = world.header();
        (header.epoch, header.tick)
    });
    let previous = std::mem::replace(cursor, stamp);
    previous.zip(stamp).and_then(|((old_epoch, old_tick), (epoch, tick))| {
        (epoch == old_epoch && tick > old_tick).then_some(old_tick)
    })
}

/// Parse and register once, after the base roles so they retain budget priority.
/// Repeated paths in the material table map to one bank entry.
// These shipped materials share the generic actor list despite having
// dedicated recordings. Keep explicit mod lists and inherited fallbacks.
fn dedicated_steps(list: &ActorSteps) -> Option<[String; 4]> {
    if list.samples.is_empty() || !list.samples.iter()
        .all(|p| p.starts_with("material/actor/step/n_default_")) {
        return None;
    }
    let stem = match list.name.to_ascii_lowercase().replace('\\', "/").as_str() {
        "materials/asphalt" => "asphalt",
        "materials/flooring_tile" => "floortile",
        _ => return None,
    };
    // Shipped asphalt variants 1 and 2 have identical PCM.
    Some([1, 3, 2, 4].map(|i| format!("material/actor/step/{stem}{i}.ogg")))
}

fn register_steps(root: &Path, bank: &mut SoundBank) -> HashMap<u16, ActorSteps> {
    let path = root.join("gamedata/gamemtl.xr");
    let Some(lists) = std::fs::read(path).ok().and_then(|bytes| actor_steps(&bytes).ok()) else {
        return HashMap::new();
    };
    let mut steps = HashMap::new();
    for list in lists {
        for sample in dedicated_steps(&list).into_iter().flatten() {
            let path = format!("gamedata/sounds/{sample}");
            if root.join(&path).is_file() {
                bank.register(&sample, path);
            }
        }
        for sample in &list.samples {
            bank.register(sample, format!("gamedata/sounds/{sample}"));
        }
        steps.insert(list.material, list);
    }
    steps
}

/// Choose from preloaded samples in table order. Do not repeat the last
/// audible variant after a missed frame or a transition to a shared list.
fn step_sample<'a>(
    list: &'a ActorSteps,
    bank: &SoundBank,
    contact: u64,
    previous: Option<SoundId>,
) -> Option<(SoundId, &'a str)> {
    let count = list.samples.len();
    if count == 0 { return None }
    let first = contact.wrapping_sub(1) as usize % count;
    for offset in 0..count {
        let path = &list.samples[(first + offset) % count];
        let id = bank.sound(path)?;
        if Some(id) != previous || count == 1 {
            return Some((id, path));
        }
    }
    None
}

const SNOW_STEPS: [[&str; 3]; 2] = [
    ["material/snow/walk/f_llsnow.ogg", "material/snow/walk/f_mlsnow.ogg", "material/snow/walk/f_rlsnow.ogg"],
    ["material/snow/walk/f_lhsnow.ogg", "material/snow/walk/f_mhsnow.ogg", "material/snow/walk/f_rhsnow.ogg"],
];

pub struct StepSurfaces<'a> {
    pub materials: [Option<u16>; 2],
    pub snow: [gwe_render::snow_tracks::SnowFooting; 2],
    pub climate: &'a crate::climate::ClimateRuntime,
}

/// Thin cover lets the substrate through. A compressed bed is shallower
/// and uses the brighter crunch. Deep powder muffles the underlying ground.
fn snow_sample(
    bank: &SoundBank,
    footing: gwe_render::snow_tracks::SnowFooting,
    gain: f32,
    contact: u64,
    previous: Option<SoundId>,
) -> Option<(SoundId, f32, &'static str)> {
    let t = ((footing.depth_cm - 0.15) / 10.).clamp(0., 1.);
    let power = gain * t * (2. - t);
    if power < 0.003 { return None; }
    let powder = (footing.depth_cm > 4. && footing.packed_fraction < 0.35) as usize;
    let mut fallback = None;
    for group in [powder, 1 - powder] {
        for offset in 0..3 {
            let path = SNOW_STEPS[group][(contact % 3 + offset) as usize % 3];
            if let Some(id) = bank.sound(path) {
                let found = Some((id, power, path));
                if Some(id) != previous { return found; }
                fallback = found;
            }
        }
        if fallback.is_some() { break; }
    }
    fallback
}

/// Running sound of the app: engine + bank + director.
pub struct AudioApp {
    director: SoundDirector,
    local_shot_roles: [Vec<String>; 2],
    listener: ListenerPose,
    footstep_cursor: FootstepCursor,
    swim_cursor: SwimCursor,
    npc_step_tick: Option<(u64, u64)>,
    campfire_voice: Option<((u64, u32), VoiceId)>,
    npc_steps_frame_skipped: u64,
    callback_frames_at_start: u64,
    detach_pending: bool,
    flyby_volume: f32,
    flyby_scale: f32,
    muffle_enabled: bool,
    blast_muffle: bool,
    blast_listener_alive: bool,
    last_flyby: [Option<Instant>; 4],
    steps: HashMap<u16, ActorSteps>,
    previous_step: Option<SoundId>,
    previous_snow: [Option<SoundId>; 2],
    previous_npc_step: Option<SoundId>,
    trace_steps: bool,
    trace_swim: bool,
    /// Chosen role -> file lines (logged at start, repeated in the summary).
    role_lines: Vec<String>,
    fallback: bool,
    device_name: String,
    backend: String,
    sample_rate: u32,
    channels: u16,
}

impl AudioApp {
    /// Starts the audio engine and loads the sound bank. Returns `None` when
    /// sound is disabled (`--no-audio`) or the engine failed to start (a
    /// warning is logged; the app runs silently).
    pub fn start(root: &str, enabled: bool, master_volume: f32, shot_samples: Option<&[Vec<String>; 2]>) -> Option<Self> {
        if !enabled {
            log::info!("audio: disabled (--no-audio)");
            println!("audio: disabled (--no-audio)");
            return None;
        }
        Self::open(root, master_volume, false, shot_samples)
    }

    /// Opt-in headless diagnostic. Identical asset loading, contact cursor
    /// and voice selection, without opening a device or a window.
    pub fn headless_trace(root: &str, no_audio: bool, shot_samples: Option<&[Vec<String>; 2]>) -> Option<Self> {
        if no_audio || !(Self::trace_enabled() || Self::swim_trace_enabled()) { return None }
        Self::open(root, 0.0, true, shot_samples)
    }

    fn trace_enabled() -> bool {
        std::env::var("GWE_TRACE_STEPS").as_deref() == Ok("1")
    }

    fn swim_trace_enabled() -> bool {
        std::env::var("GWE_TRACE_SWIM").as_deref() == Ok("1")
    }

    fn open(root: &str, master_volume: f32, force_null: bool, shot_samples: Option<&[Vec<String>; 2]>) -> Option<Self> {
        let started = Instant::now();
        let engine = match CpalAudio::start(AudioConfig {
            max_voices: MAX_VOICES,
            master_volume,
            force_null,
            device_name: None,
        }) {
            Ok(engine) => engine,
            Err(err) => {
                log::warn!("audio: engine start failed ({err}); continuing without sound");
                println!("audio: disabled (engine start failed: {err})");
                return None;
            }
        };
        let device = engine.device_info().clone();
        let fallback = engine.is_fallback();

        let root_path = Path::new(root);
        let mut bank = SoundBank::with_config(BankConfig {
            max_file_bytes: MAX_FILE_BYTES,
            max_total_pcm_bytes: MAX_TOTAL_PCM_BYTES,
            ..BankConfig::default()
        });
        let mut role_lines = Vec::new();
        for (role, candidates) in ROLE_CANDIDATES {
            let chosen = candidates
                .iter()
                .find(|rel| root_path.join(rel).is_file());
            match chosen {
                Some(rel) => {
                    bank.register(*role, *rel);
                    role_lines.push(format!("audio: sound '{role}' <- {rel}"));
                }
                None if *role == "shot" => {
                    let sr = if device.sample_rate == 0 {
                        synth::SYNTH_SAMPLE_RATE
                    } else {
                        device.sample_rate
                    };
                    bank.register_decoded(
                        "shot",
                        Arc::new(synth::gunshot(sr, 0)),
                    );
                    let line = format!(
                        "audio: sound 'shot' <- synthetic gunshot placeholder ({} Hz, no weapon sample of {candidates:?} in the root)",
                        sr
                    );
                    log::warn!("{line}");
                    println!("{line}");
                    role_lines.push(line);
                }
                None => {
                    let line = format!(
                        "audio: sound '{role}' missing (no candidate of {candidates:?}); role stays silent"
                    );
                    log::warn!("{line}");
                    println!("{line}");
                }
            }
        }
        for (role, pcm) in [("flyby_a", synth::flyby(0)), ("flyby_b", synth::flyby(1)), ("blast", synth::blast())] {
            bank.register_decoded(role, Arc::new(pcm));
            role_lines.push(format!("audio: sound '{role}' <- procedural effect"));
        }
        let shot_roles = [0, 1].map(|mode| {
            shot_samples.into_iter().flat_map(|samples| &samples[mode]).enumerate()
                .filter(|(_, path)| root_path.join(path).is_file())
                .map(|(index, path)| {
                    let role = format!("local_weapon_shot_{mode}_{index}");
                    bank.register(&role, path);
                    (role, path)
                })
                .collect::<Vec<_>>()
        });
        let mut steps = register_steps(root_path, &mut bank);
        for path in SNOW_STEPS.into_iter().flatten() {
            let relative = format!("gamedata/sounds/{path}");
            if root_path.join(&relative).is_file() {
                bank.register(path, relative);
            }
        }
        let campfire_sample = "gamedata/sounds/ambient/fire2.ogg";
        if root_path.join(campfire_sample).is_file() {
            bank.register("campfire", campfire_sample);
        }
        let bank_stats = bank.load(root_path);
        let local_shot_roles = shot_roles.map(|roles| {
            roles.into_iter().filter_map(|(role, path)| {
                if !bank.has(&role) {
                    return None;
                }
                role_lines.push(format!("audio: sound '{role}' <- {path}"));
                Some(role)
            }).collect()
        });
        for list in steps.values_mut() {
            if let Some(paths) = dedicated_steps(list) {
                let clips: Vec<_> = paths.into_iter().filter(|s| bank.has(s)).collect();
                if !clips.is_empty() {
                    list.samples = clips;
                    continue;
                }
            }
            list.samples.retain(|sample| bank.has(sample));
        }
        let count = steps.values().filter(|list| !list.samples.is_empty()).count();
        role_lines.push(format!("audio: {count} materials with actor footsteps"));
        for err in bank.errors() {
            log::warn!("audio: bank: {err}");
        }
        let engine: Arc<dyn AudioEngine> = Arc::new(engine);
        let cfg = DirectorConfig::default();
        let mut director = SoundDirector::new(engine, bank, cfg.clone());
        let ambient_started = director.play_ambient(&cfg.ambient_name);
        if !ambient_started && director.bank().has(&cfg.ambient_name) {
            log::warn!("audio: ambient voice rejected by the voice budget");
        }

        let summary = format!(
            "audio: backend {:?} device '{}' ({} Hz, {} ch) fallback {} | sounds {} ({:.2} MB, errors {}) in {:.1} ms | voices max {}",
            device.backend,
            device.name,
            device.sample_rate,
            device.channels,
            fallback,
            bank_stats.sounds,
            bank_stats.bytes as f64 / (1024.0 * 1024.0),
            bank_stats.failed,
            bank_stats.load_ms,
            MAX_VOICES
        );
        log::info!("{summary}");
        println!("{summary}");
        for line in &role_lines {
            log::info!("{line}");
            println!("{line}");
        }
        let ambient_line = format!(
            "audio: ambient {} | start {:.1} ms (master volume {:.2})",
            if ambient_started {
                "looping"
            } else {
                "silent (no file or budget)"
            },
            started.elapsed().as_secs_f64() * 1000.0,
            master_volume
        );
        log::info!("{ambient_line}");
        println!("{ambient_line}");

        let callback_frames_at_start = director.engine_stats().frames;
        Some(Self {
            director,
            local_shot_roles,
            listener: ListenerPose::default(),
            footstep_cursor: FootstepCursor::default(),
            swim_cursor: SwimCursor::default(),
            npc_step_tick: None,
            campfire_voice: None,
            npc_steps_frame_skipped: 0,
            callback_frames_at_start,
            detach_pending: false,
            flyby_scale: 1.0,
            muffle_enabled: true,
            flyby_volume: std::env::var("GWE_FLYBY_VOLUME").ok()
                .and_then(|value| value.parse::<f32>().ok())
                .filter(|value| value.is_finite()).unwrap_or(1.).clamp(0., 1.),
            blast_muffle: std::env::var("GWE_BLAST_MUFFLE").as_deref() != Ok("0"),
            last_flyby: [None; 4],
            blast_listener_alive: true,
            steps,
            previous_step: None,
            previous_snow: [None; 2],
            previous_npc_step: None,
            trace_steps: Self::trace_enabled(),
            trace_swim: Self::swim_trace_enabled(),
            role_lines,
            fallback,
            device_name: device.name.clone(),
            backend: format!("{:?}", device.backend),
            sample_rate: device.sample_rate,
            channels: device.channels,
        })
    }

    pub(crate) fn play_blast(&mut self, position: [f32; 3], exposure: f32, blocked: bool) {
        self.director.play_blast(position, blocked);
        if self.blast_listener_alive && self.muffle_enabled && self.blast_muffle
            && !blocked && exposure.is_finite() && exposure > 0. {
            self.director.blast_muffle(exposure.min(1.));
        }
    }

    pub(crate) fn apply_combat_settings(&mut self, vars: &gwe_core::SharedCVars) {
        let (volume, enabled, npc_shots, npc_steps) = {
            let vars = crate::cvars_app::lock(vars);
            (
                vars.get_i32("audio_flyby_volume").unwrap_or(100),
                vars.get_bool("audio_blast_muffle").unwrap_or(true),
                vars.get_i32("audio_npc_shot_voices").unwrap_or(DEFAULT_NPC_SHOT_VOICES as i32),
                vars.get_i32("audio_npc_step_voices").unwrap_or(DEFAULT_NPC_STEP_VOICES as i32),
            )
        };
        self.director.set_npc_voice_limits(npc_shots as usize, npc_steps as usize);
        self.flyby_scale = volume as f32 * 0.01;
        if std::mem::replace(&mut self.muffle_enabled, enabled) && !enabled {
            self.clear_blast_muffle();
        }
    }

    pub(crate) fn update_blast_listener(&mut self, alive: bool) {
        if std::mem::replace(&mut self.blast_listener_alive, alive) && !alive {
            self.clear_blast_muffle();
        }
    }

    pub(crate) fn update_swim(
        &mut self,
        vars: &gwe_core::SharedCVars,
        paused: bool,
        player: Option<PlayerState>,
        swimming: bool,
        epoch: u64,
    ) {
        let (enabled, volume) = {
            let vars = crate::cvars_app::lock(vars);
            (
                vars.get_bool("g_swim").unwrap_or(false)
                    && vars.get_bool("g_swim_sound").unwrap_or(true),
                vars.get_f32("g_swim_sound_volume").unwrap_or(1.),
            )
        };
        let sample = player.filter(|_| enabled).map(|p| SwimSample {
            epoch,
            swimming,
            position: glam::Vec3::from_array(p.position),
        });
        let Some(cue) = self.swim_cursor.advance(sample, paused || self.detach_pending) else {
            return;
        };
        let (role, gain) = match cue {
            SwimCue::Enter => ("swim_enter", 0.8),
            SwimCue::Left => ("swim_left", 0.55),
            SwimCue::Right => ("swim_right", 0.55),
            SwimCue::Exit => ("swim_exit", 0.75),
        };
        let played = self.director.play_swim(role, gain * volume);
        if self.trace_swim {
            println!("audio swim: cue={role} epoch={epoch} played={played} volume={volume:.2}");
        }
    }

    fn clear_blast_muffle(&self) {
        self.director.blast_muffle(0.);
    }

    pub(crate) fn play_flybys(&mut self, flybys: &[crate::sim_app::Flyby]) {
        if self.flyby_scale == 0. || self.flyby_volume == 0. || self.detach_pending {
            return;
        }
        let forward = glam::Vec3::from_array(self.listener.forward);
        let right = glam::Vec3::Y.cross(forward);
        let eye = glam::Vec3::from_array(self.listener.position);
        let now = Instant::now();
        let mut played = 0;
        let mut skipped = 0;
        for flyby in flybys {
            if played == 2 {
                break;
            }
            let delta = glam::Vec3::from_array(flyby.position) - eye;
            let sector = usize::from(delta.dot(forward) >= 0.) * 2 + usize::from(delta.dot(right) >= 0.);
            let recent = self.last_flyby[sector]
                .is_some_and(|then| now.duration_since(then).as_millis() < 80);
            if !recent && self.director.play_flyby(flyby.position, flyby.bullet, self.flyby_volume * self.flyby_scale) {
                self.last_flyby[sector] = Some(now);
                played += 1;
            } else {
                skipped += 1;
            }
        }
        gwe_profiler::plot("audio/flyby_played", played as f64);
        gwe_profiler::plot("audio/flyby_voice_dropped", (flybys.len() - played) as f64);
        gwe_profiler::plot("audio/flyby_voice_refused", skipped as f64);
    }

    pub fn detach_sources(&mut self) {
        self.clear_blast_muffle();
        self.last_flyby = [None; 4];
        self.footstep_cursor = FootstepCursor::default();
        self.swim_cursor = SwimCursor::default();
        self.npc_step_tick = None;
        self.campfire_voice = None;
        self.previous_step = None;
        self.previous_snow = [None; 2];
        self.previous_npc_step = None;
        self.listener = ListenerPose::default();
        self.detach_pending = !self.director.detach_sources();
    }

    /// Per-frame listener, footsteps, committed NPC shots and voice updates.
    /// The simulation snapshot is only a counter. A voice always requires an
    /// explicit shooter position in this delivery.
    pub fn frame(
        &mut self,
        paused: bool,
        player: Option<PlayerState>,
        gait_cycles: Option<(u64, f64)>,
        surfaces: StepSurfaces<'_>,
        sim_shots: Option<(SimSnapshot, &[PositionalShot])>,
        world: Option<&WorldView>,
        remote_camps: Option<(u64, &[gwe_headless::sim::CampfireView])>,
    ) {
        let crossed = self.footstep_cursor.crossed(gait_cycles, paused);
        let footstep = if let (true, Some(p), Some((_, contact))) =
            (crossed, player.as_ref(), self.footstep_cursor.contact)
        {
            let side = contact as usize & 1;
            let material = surfaces.materials[side];
            let footing = surfaces.snow[side];
            let snow = snow_sample(self.director.bank(), footing, surfaces.climate.step_gain(),
                contact, self.previous_snow[0]);
            self.previous_snow[0] = snow.map(|s| s.0);
            let list = material.and_then(|id| self.steps.get(&id));
            let sample = list.and_then(|list| {
                step_sample(list, self.director.bank(), contact, self.previous_step)
            });
            if self.trace_steps {
                println!(
                    "audio: step {contact} material {material:?} {} sample {} snow {} power {:.3} depth_cm {:.2} packed {:.2}",
                    list.map_or("unknown", |l| l.name.as_str()),
                    sample.map_or("fallback", |(_, path)| path),
                    snow.map_or("off", |s| s.2), snow.map_or(0., |s| s.1),
                    footing.depth_cm, footing.packed_fraction,
                );
            }
            self.previous_step = sample.map(|(id, _)| id);
            Some((p.horizontal_speed(), StepMix {
                ground: self.previous_step,
                snow: snow.map(|(id, weight, _)| (id, weight)),
            }))
        } else {
            None
        };
        let has_listener = player.is_some();
        self.present(player, footstep, sim_shots);
        let camps = remote_camps.or_else(|| {
            world.map(|view| (view.header().epoch, view.lit_campfires()))
        });
        let nearest = camps.filter(|_| !paused && has_listener && !self.detach_pending)
            .and_then(|(epoch, camps)| {
                let listener = glam::Vec3::from_array(self.listener.position);
                camps.iter()
                    .map(|fire| (fire, listener.distance_squared(glam::Vec3::from_array(fire.position))))
                    .filter(|(_, distance)| *distance < 16.0 * 16.0)
                    .min_by(|(_, a), (_, b)| a.total_cmp(b))
                    .map(|(fire, _)| ((epoch, fire.id), fire.position))
            });
        let previous = self.campfire_voice;
        let key = nearest.map(|(key, _)| key);
        let changed = previous.map(|(key, _)| key) != key;
        let voice = self.director.reconcile_campfire(
            previous.map(|(_, voice)| voice), nearest.map(|(_, position)| position), changed,
        );
        self.campfire_voice = voice.and_then(|id| {
            if let Some(previous) = previous.filter(|(_, old)| *old == id) {
                Some(previous)
            } else {
                key.map(|key| (key, id))
            }
        });
        let after_tick = new_npc_step_tick(&mut self.npc_step_tick, world);
        if let Some((world, after_tick)) = world.zip(after_tick).filter(|_| !paused && !self.detach_pending) {
            let (steps, frame_skipped) = nearby_npc_steps(world, after_tick, self.listener.position);
            self.npc_steps_frame_skipped += frame_skipped;
            for step in steps {
                if step.distance_sq.is_finite() {
                    let sample = step.material
                        .and_then(|material| self.steps.get(&material))
                        .and_then(|list| {
                            step_sample(list, self.director.bank(), step.tick, self.previous_npc_step)
                        })
                        .map(|(id, _)| id);
                    let layer = if surfaces.climate.step_gain() > 0. {
                        snow_sample(self.director.bank(), step.support.map(|p| surfaces.climate.tracks.footing(p)).unwrap_or_default(),
                            surfaces.climate.step_gain(), step.tick, self.previous_snow[1])
                    } else { None };
                    let mix = StepMix { ground: sample, snow: layer.map(|s| (s.0, s.1)) };
                    if self.director.play_layered_step(
                        step.speed, mix, Some((step.position, NPC_STEP_RADIUS)),
                    ) {
                        self.previous_snow[1] = layer.map(|s| s.0);
                        self.previous_npc_step = sample;
                    }
                }
            }
        }
    }

    /// Delivers a deferred shot batch without sampling the player contact clock.
    pub fn present(
        &mut self,
        player: Option<PlayerState>,
        footstep: Option<(f32, StepMix)>,
        sim_shots: Option<(SimSnapshot, &[PositionalShot])>,
    ) {
        let _z = gwe_profiler::zone!("audio/frame");
        if self.detach_pending {
            self.detach_pending = !self.director.detach_sources();
            if self.detach_pending {
                return;
            }
        }
        if let Some(p) = player.as_ref() {
            self.listener = p.listener_pose();
        }
        let (sim, shots) = match sim_shots {
            Some((snapshot, shots)) => (Some(snapshot), shots),
            None => (None, &[][..]),
        };
        self.director.update_with_step_mix(self.listener, footstep, sim, shots);
    }

    /// Starts the `shot` bank voice for a local player weapon shot (`--weapon`)
    /// at the muzzle `position`. Returns `false` when the role is missing or
    /// the voice budget rejects it.
    pub fn play_weapon_shot(&mut self, position: [f32; 3], volume: f32, seed: u32, suppressed: bool) -> bool {
        // Player weapon outranks NPC shots (PRIORITY_PLAYER_SHOT > PRIORITY_SHOT,
        // plan 73 A3): a full table of NPC fire cannot reject it.
        if self.detach_pending {
            return false;
        }
        let roles = &self.local_shot_roles[usize::from(suppressed)];
        if roles.is_empty() {
            let volume = if suppressed { volume * 0.6 } else { volume };
            return self.director.play_player_shot(position, volume);
        }
        let role = &roles[seed as usize % roles.len()];
        self.director.play_player_shot_role(position, volume, role)
    }

    /// Starts a one-shot click/reload sound of the named bank role (returns
    /// `false` when the loaded bank has no such role).
    pub fn play_click(&mut self, role: &str) -> bool {
        !self.detach_pending && self.director.play_ui(role)
    }

    /// Whether the loaded sound bank has `role` (click/reload sound checks).
    pub fn has_sound(&self, role: &str) -> bool {
        self.director.bank().has(role)
    }

    /// The null mixer keeps its wall-clock pacing while headless ticks can run
    /// faster. Record all three clocks so voice pressure can be interpreted.
    pub fn report_trace_clock(&mut self, wall_seconds: f64, sim_seconds: f64) {
        self.director.poll_events();
        let frames = self.director.engine_stats().frames.saturating_sub(self.callback_frames_at_start);
        let mixer_seconds = frames as f64 / f64::from(self.sample_rate.max(1));
        println!(
            "audio: headless clock wall_s {wall_seconds:.3} sim_s {sim_seconds:.3} mixer_s {mixer_seconds:.3} (real-time null)"
        );
    }

    /// Diagnostics printed in the final summary (audio backend, bank, voices,
    /// events, audio callback timings).
    pub fn report_lines(&self) -> Vec<String> {
        let stats = self.director.stats();
        let bank = self.director.bank_stats();
        let cb = self.director.engine_stats();
        let mut lines = Vec::new();
        lines.push(format!(
            "audio: backend {} device '{}' ({} Hz, {} ch) fallback {} | sounds {} ({:.2} MB, errors {}) in {:.1} ms | voices max {}",
            self.backend,
            self.device_name,
            self.sample_rate,
            self.channels,
            self.fallback,
            bank.sounds,
            bank.bytes as f64 / (1024.0 * 1024.0),
            bank.failed,
            bank.load_ms,
            MAX_VOICES,
        ));
        lines.extend(self.role_lines.iter().cloned());
        lines.push(format!(
            "audio: voices started {} | active {} | peak {} | footsteps {} | shots {} (dropped {}) | ambient {} | ui {} | stolen {} | finished {} | rejected {} | missing {}",
            stats.voices_started,
            stats.voices_active,
            stats.voices_peak,
            stats.footsteps,
            stats.shots,
            stats.shots_dropped,
            stats.ambient_started,
            stats.ui_started,
            stats.stolen,
            stats.finished,
            stats.rejected,
            stats.missing_sounds,
        ));
        let (npc_shots, npc_steps) = self.director.npc_voice_limits();
        lines.push(format!(
            "audio: budget npc_shot_limit {npc_shots} npc_step_limit {npc_steps} | npc_steps_frame_skipped {} | ambient_active {} | budget_skipped {} | backend_rejected {} | command_errors {}",
            self.npc_steps_frame_skipped, stats.ambient_active, stats.budget_skipped, stats.backend_rejected, stats.command_errors,
        ));
        for (name, kind) in [
            ("npc_shots", VoiceKind::NpcShot),
            ("npc_steps", VoiceKind::NpcStep),
            ("player_shots", VoiceKind::PlayerShot),
            ("player_steps", VoiceKind::PlayerStep),
            ("npc_step_layers", VoiceKind::NpcStepLayer),
            ("player_step_layers", VoiceKind::PlayerStepLayer),
        ] {
            let voice = self.director.voice_stats(kind);
            lines.push(format!(
                "audio: {name} active {} started {} skipped {} stolen {} backend_rejected {}",
                voice.active, voice.started, voice.skipped, voice.stolen, voice.backend_rejected,
            ));
        }
        lines.push(format!(
            "audio: callbacks {} | avg {:.1} us max {:.1} us | overruns {}",
            cb.callbacks,
            cb.avg_us(),
            cb.max_us(),
            cb.overruns,
        ));
        lines
    }

    /// Stops sound playback and shuts the audio engine down (idempotent).
    pub fn shutdown(&self) {
        self.director.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npc_steps_use_committed_path_without_visibility_and_obey_voice_budget() {
        use crate::world_view::{AgentView, WorldViewStore};
        let mut world = WorldViewStore::new(1);
        let mut cursor = None;
        let first = world.publish(9, 0., 0, |_| None);
        assert_eq!(new_npc_step_tick(&mut cursor, Some(first)), None);
        let positions = [9., -2., 4., 1., 5., 30., 0., 0., 0.];
        let view = world.publish(10, 0., positions.len(), |i| {
            let mut row = AgentView {
                index: i as u32,
                identity: (i as u32, 0),
                alive: i != 6,
                grounded: i != 7,
                reload_window: (i == 3).then_some((8, 12)),
                ..Default::default()
            };
            row.pair.actual_speed = 2.;
            row.pair.prev.tick = if i == 8 { 10 } else { 9 };
            row.pair.prev.path = 0.74;
            row.pair.curr.tick = 10;
            row.pair.curr.path = 0.76;
            row.pair.curr.position.x = positions[i];
            Some(row)
        });
        assert_eq!(new_npc_step_tick(&mut cursor, Some(view)), Some(9));
        let (steps, skipped) = nearby_npc_steps(view, 9, [0.; 3]);
        assert_eq!(steps.map(|s| s.position[0]), [1., -2., 4., 5.]);
        assert_eq!(skipped, 1);
        assert_eq!(new_npc_step_tick(&mut cursor, Some(view)), None);
        world.begin_epoch(2);
        let next = world.publish(11, 0., 0, |_| None);
        assert_eq!(new_npc_step_tick(&mut cursor, Some(next)), None);
    }

    #[test]
    fn npc_steps_survive_a_short_publication_gap_and_a_missed_render_frame() {
        use crate::world_view::{AgentView, WorldViewStore};

        let mut world = WorldViewStore::new(1);
        let reader = world.reader();
        let mut cursor = None;
        let row = |index, tick, before, after, motion_epoch| {
            let mut agent = AgentView {
                identity: (index as u32, 0),
                alive: true,
                grounded: true,
                ..Default::default()
            };
            agent.pair.actual_speed = 2.;
            agent.pair.epoch = motion_epoch;
            agent.pair.prev.tick = tick - 1;
            agent.pair.prev.path = before;
            agent.pair.curr.tick = tick;
            agent.pair.curr.path = after;
            Some(agent)
        };
        world.publish(8, 0., 2, |i| row(i, 8, 0.70, 0.71, 0));
        let first = reader.pin(1).unwrap();
        world.publish(9, 0., 2, |i| row(i, 9, 0.71, 0.72, 0));
        let second = reader.pin(1).unwrap();
        let view = world.publish(10, 0., 2, |i| row(i, 10, 0.72, 0.74, 0));
        assert_eq!(new_npc_step_tick(&mut cursor, Some(view)), None);
        // Both reusable slots are pinned. The crossing at tick 11 is lost.
        let skipped = world.publish(11, 0., 2, |i| row(i, 11, 0.74, 0.76, 0));
        assert_eq!(skipped.header().tick, 10);
        drop(first);
        drop(second);

        let recovered = world.publish(12, 0., 2, |i| row(i, 12, 0.76, 0.78, i as u32));
        assert_eq!(recovered.npc_contacts().len(), 1, "motion reset cannot inherit a step");
        let missed_frame = world.publish(13, 0., 2, |i| row(i, 13, 0.78, 0.80, i as u32));
        let after = new_npc_step_tick(&mut cursor, Some(missed_frame)).unwrap();
        assert_eq!(after, 10);
        assert_eq!(nearby_npc_steps(missed_frame, after, [0.; 3]).0.iter()
            .filter(|step| step.distance_sq.is_finite()).count(), 1);
        assert_eq!(new_npc_step_tick(&mut cursor, Some(missed_frame)), None);

        let repeated = world.publish(13, 0.5, 2, |i| row(i, 13, 0.78, 0.80, i as u32));
        assert_eq!(repeated.npc_contacts().len(), 1);
        assert_eq!(new_npc_step_tick(&mut cursor, Some(repeated)), None);
        let expired = world.publish(19, 0., 2, |i| row(i, 19, 0.81, 0.82, i as u32));
        assert!(expired.npc_contacts().is_empty());
    }

    #[test]
    fn dedicated_ground_sounds_keep_custom_lists() {
        let mut list = ActorSteps {
            material: 4, name: r"materials\asphalt".into(),
            samples: vec!["material/actor/step/n_default_1.ogg".into()],
        };
        let road = dedicated_steps(&list).unwrap();
        assert!(road[0].ends_with("asphalt1.ogg") && road[1].ends_with("asphalt3.ogg"));
        list.name = "materials/flooring_tile".into();
        assert!(dedicated_steps(&list).unwrap()[0].ends_with("floortile1.ogg"));
        list.samples.push("custom.ogg".into());
        assert!(dedicated_steps(&list).is_none());
    }

    #[test]
    fn snow_steps_mix_physical_cover_rotate_and_fall_back_to_the_ground() {
        use gwe_render::snow_tracks::SnowFooting;
        let mut bank = SoundBank::new();
        let fresh = SnowFooting { depth_cm: 15., packed_fraction: 0. };
        assert!(snow_sample(&bank, fresh, 1., 1, None).is_none());
        for path in SNOW_STEPS.into_iter().flatten() {
            bank.register_decoded(path, Arc::new(synth::gunshot(44100, 0)));
        }
        bank.load(Path::new("."));
        assert!(snow_sample(&bank, fresh, 0., 1, None).is_none());
        assert!(snow_sample(&bank, SnowFooting::default(), 1., 1, None).is_none());
        let (id, w, path) = snow_sample(&bank, fresh, 1., 1, None).unwrap();
        assert_eq!(w, 1.);
        assert!(SNOW_STEPS[1].contains(&path));
        let next = snow_sample(&bank, fresh, 1., 4, Some(id)).unwrap();
        assert_ne!(id, next.0);
        let packed = SnowFooting {depth_cm: 7., packed_fraction: 0.6};
        let thin = SnowFooting {depth_cm: 1., packed_fraction: 0.};
        let (_, weight, sample) = snow_sample(&bank, packed, 1., 2, None).unwrap();
        assert!(SNOW_STEPS[0].contains(&sample));
        assert!(snow_sample(&bank, thin, 1., 3, None).unwrap().1 < weight && weight < 1.);
    }

    #[test]
    fn footstep_samples_rotate_without_repeats_and_allow_missing_roles() {
        let mut bank = SoundBank::new();
        for role in ["a", "b"] {
            bank.register_decoded(role, Arc::new(synth::gunshot(44_100, 0)));
        }
        bank.load(Path::new("."));
        let mut list = ActorSteps {
            material: 2,
            name: "grass".to_owned(),
            samples: vec!["a".to_owned(), "b".to_owned()],
        };
        let (first, _) = step_sample(&list, &bank, 1, None).unwrap();
        assert_eq!(Some(first), bank.sound("a"));
        let (second, _) = step_sample(&list, &bank, 3, Some(first)).unwrap();
        assert_eq!(Some(second), bank.sound("b"));
        list.samples.truncate(1);
        assert!(step_sample(&list, &bank, 4, Some(first)).is_some());
        list.samples[0] = "missing".to_owned();
        assert!(step_sample(&list, &bank, 5, None).is_none());
        list.samples.clear();
        assert!(step_sample(&list, &bank, 6, None).is_none());
    }

    #[test]
    fn only_new_visible_contacts_emit_footsteps() {
        let mut cursor = FootstepCursor::default();
        for (cycles, paused, expected) in [
            (Some(0.0), false, false),
            (Some(0.499), false, false),
            (Some(0.5), false, true),
            (Some(0.51), false, false),
            (Some(2.1), false, true),
            (Some(2.6), true, false),
            (Some(2.6), false, false),
            (Some(0.0), false, false),
            (Some(0.51), false, true),
            (None, false, false),
            (Some(10.0), false, false),
        ] {
            assert_eq!(cursor.crossed(cycles.map(|c| (1, c)), paused), expected, "{cycles:?}");
        }
    }

    #[test]
    fn loaded_world_does_not_replay_contacts() {
        let mut cursor = FootstepCursor::default();
        assert!(!cursor.crossed(Some((1, 0.1)), false));
        assert!(!cursor.crossed(Some((2, 8.3)), false));
        assert!(cursor.crossed(Some((2, 8.5)), false));
    }

    #[test]
    fn swimming_sounds_follow_transitions_and_alternate_with_distance() {
        let mut cursor = SwimCursor::default();
        let mut advance = |swimming, x| cursor.advance(Some(SwimSample {
            epoch: 1,
            swimming,
            position: glam::Vec3::new(x, 0., 0.),
        }), false);
        assert_eq!(advance(false, 0.), None);
        assert_eq!(advance(true, 0.1), Some(SwimCue::Enter));
        assert_eq!(advance(true, 0.1), None);
        assert_eq!(advance(true, 0.7), None);
        assert_eq!(advance(true, 1.3), Some(SwimCue::Left));
        assert_eq!(advance(true, 2.5), Some(SwimCue::Right));
        assert_eq!(advance(true, 2.5), None);
        assert_eq!(advance(false, 2.5), Some(SwimCue::Exit));
        assert_eq!(advance(false, 2.5), None);
    }

    #[test]
    fn swimming_sounds_rebase_after_pause_world_change_and_teleport() {
        let mut cursor = SwimCursor::default();
        let sample = |epoch, swimming, x| Some(SwimSample {
            epoch,
            swimming,
            position: glam::Vec3::new(x, 0., 0.),
        });
        assert_eq!(cursor.advance(sample(1, false, 0.), false), None);
        assert_eq!(cursor.advance(sample(1, true, 0.), true), None);
        assert_eq!(cursor.advance(sample(1, true, 0.), false), None);
        assert_eq!(cursor.advance(sample(2, false, 0.), false), None);
        assert_eq!(cursor.advance(sample(2, true, 20.), false), None);
        assert_eq!(cursor.advance(None, false), None);
        assert_eq!(cursor.advance(sample(2, true, 20.), false), None);
        assert_eq!(cursor.advance(sample(2, true, 21.2), false), Some(SwimCue::Left));
        assert_eq!(cursor.advance(sample(2, false, 21.2), false), Some(SwimCue::Exit));
    }

    #[test]
    fn role_candidates_are_relative_paths() {
        for (role, candidates) in ROLE_CANDIDATES {
            assert!(!candidates.is_empty(), "role {role} has candidates");
            for rel in candidates.iter() {
                assert!(
                    rel.starts_with("gamedata/sounds/"),
                    "role {role} path {rel}"
                );
                assert!(rel.ends_with(".ogg"), "role {role} path {rel}");
            }
        }
        // A `shot` sample is optional: without one the synthetic gunshot
        // placeholder is registered, so the role never falls back to a voice
        // phrase.
        let shot = ROLE_CANDIDATES
            .iter()
            .find(|(role, _)| *role == "shot")
            .expect("shot role");
        for rel in shot.1 {
            assert!(rel.contains("/weapons/"), "shot sample {rel}");
            assert!(
                !rel.contains("real/") && !rel.contains("attack") && !rel.contains("help_"),
                "a voice phrase must never be a shot candidate: {rel}"
            );
        }
        // The light test root fallback exists on the machine (read-only check).
        let root = Path::new(r"D:\Games\GlobalWarRust");
        if root.join("gamedata/sounds").is_dir() {
            for (role, candidates) in ROLE_CANDIDATES {
                if matches!(*role, "shot" | "detector_beep") {
                    continue;
                }
                assert!(
                    candidates.iter().any(|rel| root.join(rel).is_file()),
                    "role {role} has no existing candidate in the test root"
                );
            }
        }
    }

    #[test]
    fn synthetic_shot_placeholder_fills_the_missing_sample() {
        let audio = synth::gunshot(44_100, 0);
        assert_eq!(audio.channels, 1);
        assert!(audio.peak() > 0.5);
        let mut bank = SoundBank::new();
        bank.register_decoded("shot", Arc::new(audio));
        // Preloaded buffers become bank sounds during `load` (no file entries
        // here, so nothing is read from the root).
        let stats = bank.load(Path::new("."));
        assert_eq!(stats.sounds, 1);
        assert_eq!(stats.failed, 0);
        assert!(bank.has("shot"));
        assert!(bank.sound("shot").is_some());
    }

    #[test]
    fn disabled_audio_returns_none() {
        assert!(AudioApp::start(r"D:\Games\GlobalWarRust", false, 1.0, None).is_none());
    }
}
