//! Sound director: turns game events (player footsteps, NPC shots, ambient
//! loops, UI clicks) into voices on an [`AudioEngine`].
//!
//! * The listener follows the player camera: eye position (`feet + eye_height`)
//!   and the look direction of `(yaw, pitch)` (`yaw = 0` looks down `-Z`, the
//!   GlobalWar/X-Ray convention).
//! * The ambient bed keeps a slot. NPC shots and footsteps have separate
//!   concurrency limits. A full table may give a slot to a higher-priority
//!   voice, with oldest-first eviction among equal-priority victims.
//! * Anti-spam: footsteps follow a speed-dependent cooldown (standing = silent,
//!   walk ~2/s, run ~3/s) and NPC shots are rate-limited per update. Every
//!   NPC shot is positional at the shooter and attenuated from
//!   `max_shot_distance`; the simulation shot counter alone never plays a
//!   voice in the listener's head.
//! * [`SoundDirector::poll_events`] drains `VoiceFinished` / `VoiceRejected`
//!   events from the engine and frees those voice slots.

use std::collections::HashMap;
use std::sync::Arc;

use gwe_audio::{
    Attenuation, AudioEngine, AudioEvent, ListenerPose, SoundId, VoiceDesc, VoiceId, VoiceIdGen,
};

use crate::bank::{SoundBank, SoundBankStats};

/// Mixer priority of the looping ambient bed (protected by the director).
pub const PRIORITY_AMBIENT: i32 = 1;
const PRIORITY_STEP_LAYER: i32 = 2;
const PRIORITY_NPC_STEP: i32 = 3;
const SECONDARY_VOICE_HEADROOM: usize = 4;
pub const DEFAULT_NPC_SHOT_VOICES: usize = 12;
pub const DEFAULT_NPC_STEP_VOICES: usize = 6;
/// Priority of NPC/gunfire shots.
pub const PRIORITY_SHOT: i32 = 6;
/// Priority of the local player's own weapon: strictly above NPC shots so a
/// full slot table of NPC fire still lets the player's shot in (plan 73 A3).
pub const PRIORITY_PLAYER_SHOT: i32 = 7;
/// Priority of player footsteps.
pub const PRIORITY_STEP: i32 = 8;
/// Priority of UI one-shots.
pub const PRIORITY_UI: i32 = 9;

/// Player movement/camera state of one frame (world units in metres).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayerState {
    /// Feet position (capsule bottom).
    pub position: [f32; 3],
    /// Linear velocity (m/s).
    pub velocity: [f32; 3],
    /// Whether the player rests on walkable ground.
    pub grounded: bool,
    /// Yaw in radians (`0` looks down `-Z`, counter-clockwise around `+Y`).
    pub yaw: f32,
    /// Pitch in radians (positive looks up).
    pub pitch: f32,
    /// Eye height above the feet (m).
    pub eye_height: f32,
}

impl PlayerState {
    /// Horizontal (XZ) speed in m/s.
    pub fn horizontal_speed(&self) -> f32 {
        (self.velocity[0] * self.velocity[0] + self.velocity[2] * self.velocity[2]).sqrt()
    }

    /// Listener pose of the player camera: eye position and look direction.
    pub fn listener_pose(&self) -> ListenerPose {
        let (sy, cy) = self.yaw.sin_cos();
        let (sp, cp) = self.pitch.sin_cos();
        ListenerPose {
            position: [
                self.position[0],
                self.position[1] + self.eye_height,
                self.position[2],
            ],
            forward: [-sy * cp, sp, -cy * cp],
        }
    }
}

/// Simulation counters relevant to sound (`--sim` with `--combat`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SimSnapshot {
    /// Cumulative number of shots fired by the simulation (`WorldSim::counters.shots`).
    /// Only used to detect a counter reset; it never starts a voice by itself.
    pub shots: u64,
}

/// One shot fired during the last frame, positioned at the shooter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PositionalShot {
    /// Shooter position (eye/muzzle), metres.
    pub position: [f32; 3],
    /// Volume multiplier before distance attenuation (`1.0` = full shot).
    pub volume: f32,
}

/// Tuning of the [`SoundDirector`].
#[derive(Clone, Debug, PartialEq)]
pub struct DirectorConfig {
    /// Maximum number of simultaneous voices the director keeps alive.
    pub max_voices: usize,
    /// Below this horizontal speed (m/s) the player makes no footstep sounds.
    pub step_min_speed: f32,
    /// At or above this speed (m/s) footsteps use the running interval.
    pub step_run_speed: f32,
    /// Interval between footsteps while walking (s).
    pub step_walk_interval: f32,
    /// Interval between footsteps while running (s).
    pub step_run_interval: f32,
    /// Footstep voice volume multiplier.
    pub step_volume: f32,
    /// Maximum number of NPC shots started by one [`SoundDirector::update`].
    pub max_shots_per_update: usize,
    /// NPC shot volume multiplier, applied before the distance attenuation.
    pub shot_volume: f32,
    /// Ambient loop volume multiplier.
    pub ambient_volume: f32,
    /// UI one-shot volume multiplier.
    pub ui_volume: f32,
    /// Distance (m) at which a positional shot becomes inaudible.
    pub max_shot_distance: f32,
    /// Footstep sound names in the bank, alternated round-robin.
    pub footstep_names: Vec<String>,
    /// Shot sound name in the bank.
    pub shot_name: String,
    /// Ambient loop sound name in the bank.
    pub ambient_name: String,
}

impl Default for DirectorConfig {
    fn default() -> Self {
        Self {
            max_voices: 32,
            step_min_speed: 0.5,
            step_run_speed: 4.5,
            step_walk_interval: 0.5,
            step_run_interval: 0.32,
            step_volume: 0.6,
            max_shots_per_update: 2,
            shot_volume: 0.35,
            ambient_volume: 0.25,
            ui_volume: 0.8,
            max_shot_distance: 80.0,
            footstep_names: vec!["footstep_a".to_owned(), "footstep_b".to_owned()],
            shot_name: "shot".to_owned(),
            ambient_name: "ambient".to_owned(),
        }
    }
}

/// Runtime statistics of the director (cumulative since creation).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SoundStats {
    /// Voices currently alive (started and not yet finished/stolen).
    pub voices_active: usize,
    /// Highest number of tracked voices at any point in the run.
    pub voices_peak: usize,
    /// Total voices started.
    pub voices_started: u64,
    /// Footsteps played.
    pub footsteps: u64,
    /// Shot voices played.
    pub shots: u64,
    /// NPC shots skipped before submission (including inaudible shots).
    pub shots_dropped: u64,
    /// Ambient loops started.
    pub ambient_started: u64,
    /// UI one-shots played.
    pub ui_started: u64,
    /// Voices stolen to make room for a higher-priority voice.
    pub stolen: u64,
    /// `VoiceFinished` events that released an active voice.
    pub finished: u64,
    /// Voices rejected (budget full of higher/equal priority or engine error).
    pub rejected: u64,
    /// Events that asked for a sound missing from the bank.
    pub missing_sounds: u64,
    /// Rejections returned by the audio backend after submission.
    pub backend_rejected: u64,
    /// Requests discarded by the concurrent NPC or secondary layer budgets.
    pub budget_skipped: u64,
    /// Audio command failures.
    pub command_errors: u64,
    /// Whether the desired background loop occupies its reserved slot.
    pub ambient_active: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VoiceStats {
    pub active: usize,
    /// Play commands accepted by the audio engine queue.
    pub started: u64,
    /// Requests discarded before submission or refused by the command queue.
    pub skipped: u64,
    /// Submitted voices refused by the backend while still tracked.
    pub backend_rejected: u64,
    pub stolen: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum VoiceKind {
    NpcShot,
    NpcStep,
    PlayerShot,
    PlayerStep,
    NpcStepLayer,
    PlayerStepLayer,
    Ambient,
    Other,
}

impl VoiceKind {
    const COUNT: usize = Self::Other as usize + 1;

    fn is_step_layer(self) -> bool {
        matches!(self, Self::NpcStepLayer | Self::PlayerStepLayer)
    }
}

struct ActiveVoice {
    kind: VoiceKind,
    flyby: bool,
    priority: i32,
    seq: u64,
}

/// High-level sound events driver over an [`AudioEngine`].
pub struct SoundDirector {
    engine: Arc<dyn AudioEngine>,
    bank: SoundBank,
    cfg: DirectorConfig,
    voices: VoiceIdGen,
    active: HashMap<VoiceId, ActiveVoice>,
    seq: u64,
    listener: ListenerPose,
    step_clock: f32,
    step_variant: usize,
    default_steps: Vec<SoundId>,
    ambient_voice: Option<VoiceId>,
    /// Ambient bed the caller wants playing, re-armed on loss or world change.
    ambient_desired: Option<String>,
    last_shots: u64,
    shot_order: Vec<(usize, f32)>,
    stats: SoundStats,
    voice_stats: [VoiceStats; VoiceKind::COUNT],
    npc_shot_limit: usize,
    npc_step_limit: usize,
}

impl SoundDirector {
    /// Creates the director and submits every loaded bank sound to `engine`.
    pub fn new(engine: Arc<dyn AudioEngine>, bank: SoundBank, cfg: DirectorConfig) -> Self {
        bank.submit_to(&*engine);
        let default_steps = cfg.footstep_names.iter().filter_map(|name| bank.sound(name)).collect();
        Self {
            engine,
            bank,
            cfg,
            voices: VoiceIdGen::new(),
            active: HashMap::new(),
            seq: 0,
            listener: ListenerPose::default(),
            step_clock: 0.0,
            step_variant: 0,
            default_steps,
            ambient_voice: None,
            ambient_desired: None,
            last_shots: 0,
            shot_order: Vec::new(),
            stats: SoundStats::default(),
            voice_stats: [VoiceStats::default(); VoiceKind::COUNT],
            npc_shot_limit: DEFAULT_NPC_SHOT_VOICES,
            npc_step_limit: DEFAULT_NPC_STEP_VOICES,
        }
    }

    /// Director tuning.
    pub fn config(&self) -> &DirectorConfig {
        &self.cfg
    }

    /// Concurrent NPC shots and step voices (including secondary step layers).
    /// Lowering a limit takes effect on new requests; active voices can finish.
    pub fn set_npc_voice_limits(&mut self, shots: usize, steps: usize) {
        self.npc_shot_limit = shots;
        self.npc_step_limit = steps;
    }

    pub fn npc_voice_limits(&self) -> (usize, usize) {
        (self.npc_shot_limit, self.npc_step_limit)
    }

    /// Loaded sound bank.
    pub fn bank(&self) -> &SoundBank {
        &self.bank
    }

    /// Bank stats of the last load.
    pub fn bank_stats(&self) -> SoundBankStats {
        self.bank.stats()
    }

    /// Snapshot of the audio callback timing counters of the engine.
    pub fn engine_stats(&self) -> gwe_audio::CallbackStatsSnapshot {
        self.engine.stats()
    }

    /// Current listener pose (eye position + look direction).
    pub fn listener(&self) -> ListenerPose {
        self.listener
    }

    /// Sets the master volume on the engine and remembers it.
    pub fn set_master_volume(&mut self, volume: f32) {
        if let Err(err) = self.engine.set_master_volume(volume) {
            log::warn!("sound: set_master_volume failed: {err}");
        }
    }

    /// Per-frame update: listener, footsteps from the player state, positional
    /// NPC shots fired since the previous frame, then event polling.
    ///
    /// Every entry of `shots` is played at its shooter position (attenuated
    /// from [`DirectorConfig::max_shot_distance`]) within the per-update
    /// budget [`DirectorConfig::max_shots_per_update`]; shots beyond the
    /// audible distance or over the budget are counted in
    /// [`SoundStats::shots_dropped`]. The simulation counter in `sim` only
    /// detects a reset — it never starts a voice without a shooter position.
    pub fn update(
        &mut self,
        dt: f32,
        listener: ListenerPose,
        player: Option<&PlayerState>,
        sim: Option<SimSnapshot>,
        shots: &[PositionalShot],
    ) {
        let dt = if dt.is_finite() {
            dt.clamp(0.0, 0.25)
        } else {
            0.0
        };
        self.update_frame(listener, sim, shots, |director| match player {
            Some(p) => director.update_footsteps(dt, p),
            None => director.step_clock = director.cfg.step_walk_interval,
        });
    }

    /// Updates the listener and voices with an optional confirmed player contact.
    /// The caller owns footstep timing in this path.
    pub fn update_with_footstep(
        &mut self,
        listener: ListenerPose,
        footstep: Option<f32>,
        sim: Option<SimSnapshot>,
        shots: &[PositionalShot],
    ) {
        self.update_with_step_sound(listener, footstep.map(|speed| (speed, None)), sim, shots);
    }

    /// Like `update_with_footstep`, with an optional bank sample for this contact.
    /// Missing samples keep the configured default rotation.
    pub fn update_with_step_sound(
        &mut self,
        listener: ListenerPose,
        footstep: Option<(f32, Option<SoundId>)>,
        sim: Option<SimSnapshot>,
        shots: &[PositionalShot],
    ) {
        self.update_frame(listener, sim, shots, |director| {
            if let Some((speed, sample)) = footstep {
                director.play_step_sound(speed, sample);
            }
        });
    }

    /// Deliver the weather-aware contact after polling completed voices.
    pub fn update_with_step_mix(
        &mut self,
        listener: ListenerPose,
        footstep: Option<(f32, StepMix)>,
        sim: Option<SimSnapshot>,
        shots: &[PositionalShot],
    ) {
        self.update_frame(listener, sim, shots, |director| {
            if let Some((speed, mix)) = footstep {
                director.play_layered_step(speed, mix, None);
            }
        });
    }

    fn update_frame(
        &mut self,
        listener: ListenerPose,
        sim: Option<SimSnapshot>,
        shots: &[PositionalShot],
        footstep: impl FnOnce(&mut Self),
    ) {
        if listener != self.listener {
            if let Err(err) = self.engine.set_listener(listener) {
                log::debug!("sound: set_listener failed: {err}");
            }
            self.listener = listener;
        }
        // Plan 73 A2: free voices the engine already reported as finished
        // before the new frame's footsteps/shots compete for the slots.
        self.poll_events();
        self.rearm_ambient();
        footstep(self);
        if let Some(snap) = sim {
            // The counter tracks the simulation, not playback: a higher value
            // is fine (positions arrive separately), a lower one is a reset.
            self.last_shots = snap.shots;
        }
        self.play_positional_shots(shots);
        self.poll_events();
    }

    /// Plays the positional shots of one frame, nearest-first within the
    /// per-update budget and only inside `max_shot_distance`.
    fn play_positional_shots(&mut self, shots: &[PositionalShot]) {
        if shots.is_empty() {
            return;
        }
        let max_dist = self.cfg.max_shot_distance.max(0.0);
        let max_dist_sq = max_dist * max_dist;
        // Reuse the order buffer so a frame with shots never allocates once
        // the capacity has grown to the largest shot burst seen so far.
        let mut order = std::mem::take(&mut self.shot_order);
        order.clear();
        for (index, shot) in shots.iter().enumerate() {
            let d = [
                shot.position[0] - self.listener.position[0],
                shot.position[1] - self.listener.position[1],
                shot.position[2] - self.listener.position[2],
            ];
            let dist_sq = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
            if !dist_sq.is_finite() || dist_sq > max_dist_sq {
                self.stats.shots_dropped += 1;
                self.voice_stats[VoiceKind::NpcShot as usize].skipped += 1;
                continue;
            }
            order.push((index, dist_sq));
        }
        order.sort_by(|a, b| a.1.total_cmp(&b.1));
        let budget = self.cfg.max_shots_per_update;
        for (rank, &(index, _)) in order.iter().enumerate() {
            if rank >= budget {
                self.stats.shots_dropped += 1;
                self.voice_stats[VoiceKind::NpcShot as usize].skipped += 1;
                continue;
            }
            let shot = shots[index];
            let volume = self.cfg.shot_volume * shot.volume.max(0.0);
            self.play_shot(shot.position, volume);
        }
        self.shot_order = order;
    }

    fn update_footsteps(&mut self, dt: f32, player: &PlayerState) {
        let speed = player.horizontal_speed();
        if !player.grounded || speed < self.cfg.step_min_speed {
            // Ready to step on the first moving frame.
            self.step_clock = self.cfg.step_walk_interval;
            return;
        }
        let interval = if speed >= self.cfg.step_run_speed {
            self.cfg.step_run_interval
        } else {
            self.cfg.step_walk_interval
        };
        self.step_clock = self.step_clock.min(interval) + dt;
        if self.step_clock + 1e-4 >= interval {
            self.step_clock = (self.step_clock - interval).max(0.0);
            if self.step_clock > interval {
                self.step_clock = 0.0;
            }
            self.play_footstep(speed);
        }
    }

    /// Starts one footstep voice (alternating the footstep variants that
    /// exist in the bank). Returns `false` when no footstep sound is loaded.
    pub fn play_footstep(&mut self, speed: f32) -> bool {
        self.play_step_sound(speed, None)
    }

    fn play_step_sound(&mut self, speed: f32, sample: Option<SoundId>) -> bool {
        self.play_step(speed, sample, None)
    }

    /// Plays an NPC contact using the default footstep rotation and positional attenuation.
    pub fn play_positional_footstep(&mut self, speed: f32, position: [f32; 3], radius: f32) -> bool {
        self.play_positional_step_sound(speed, position, radius, None)
    }

    /// Plays an NPC contact using the chosen sample, or the default steps when unavailable.
    pub fn play_positional_step_sound(
        &mut self,
        speed: f32,
        position: [f32; 3],
        radius: f32,
        sample: Option<SoundId>,
    ) -> bool {
        self.play_step(speed, sample, Some((position, radius)))
    }

    fn play_step(&mut self, speed: f32, sample: Option<SoundId>, spatial: Option<([f32; 3], f32)>) -> bool {
        self.play_layered_step(speed, StepMix { ground: sample, snow: None }, spatial)
    }

    /// Keep a single logical footfall. A partial layer may use a quieter
    /// secondary voice, always lower priority than the main impact.
    pub fn play_layered_step(
        &mut self,
        speed: f32,
        mix: StepMix,
        spatial: Option<([f32; 3], f32)>,
    ) -> bool {
        let (kind, layer_kind, priority) = if spatial.is_some() {
            (VoiceKind::NpcStep, VoiceKind::NpcStepLayer, PRIORITY_NPC_STEP)
        } else {
            (VoiceKind::PlayerStep, VoiceKind::PlayerStepLayer, PRIORITY_STEP)
        };
        let ground = mix.ground.filter(|&id| self.bank.audio(id).is_some()).or_else(|| {
            if self.default_steps.is_empty() {
                return None;
            }
            let sound = self.default_steps[self.step_variant % self.default_steps.len()];
            self.step_variant = self.step_variant.wrapping_add(1);
            Some(sound)
        });
        let snow = mix.snow.filter(|&(id, w)| w.is_finite() && w > 0. && self.bank.audio(id).is_some());
        let (first, gain, second) = match (ground, snow) {
            (Some(base), Some((top, w))) if w < 1. => {
                if w < 0.5 {
                    (base, (1. - w).sqrt(), Some((top, w.sqrt())))
                } else {
                    (top, w.sqrt(), Some((base, (1. - w).sqrt())))
                }
            }
            (_, Some((id, _))) | (Some(id), None) => (id, 1., None),
            (None, None) => {
                self.stats.missing_sounds += 1;
                self.voice_stats[kind as usize].skipped += 1;
                return false;
            }
        };
        let faster = ((speed - self.cfg.step_min_speed)
            / (self.cfg.step_run_speed - self.cfg.step_min_speed).max(0.1))
        .clamp(0.0, 1.0);
        let volume = self.cfg.step_volume * (0.85 + 0.15 * faster);
        let voice = |sound, weight, priority| {
            let mut desc = VoiceDesc::new(VoiceId(0), sound)
                .with_volume(volume * weight)
                .with_priority(priority);
            if let Some((position, radius)) = spatial {
                desc = desc.with_spatial(position, Attenuation {
                    min_distance: 1.0,
                    max_distance: radius,
                    rolloff: 1.5,
                });
            }
            desc
        };
        if self.start_voice(voice(first, gain, priority), kind).is_none() {
            return false;
        }
        self.stats.footsteps += 1;
        if let Some((sound, weight)) = second.filter(|&(_, w)| w > 0.05) {
            self.start_voice(voice(sound, weight, PRIORITY_STEP_LAYER), layer_kind);
        }
        true
    }

    /// Starts one positional shot voice at the shooter `position`, attenuated
    /// from [`DirectorConfig::max_shot_distance`]. There is no non-spatial
    /// variant: a shot without a known shooter position is never played.
    pub fn play_shot(&mut self, position: [f32; 3], volume: f32) -> bool {
        let played = self.play_shot_with_priority(position, volume, VoiceKind::NpcShot, PRIORITY_SHOT, None);
        self.stats.shots_dropped += u64::from(!played);
        played
    }

    /// Starts the local player's own weapon shot: same positional shot, but
    /// with [`PRIORITY_PLAYER_SHOT`] so a full table of NPC shots (priority 6)
    /// cannot reject it (plan 73 A3: the oldest NPC shot is stolen instead).
    pub fn play_player_shot(&mut self, position: [f32; 3], volume: f32) -> bool {
        self.play_shot_with_priority(position, volume, VoiceKind::PlayerShot, PRIORITY_PLAYER_SHOT, None)
    }

    /// Starts a local weapon-specific sample, falling back to the shared shot.
    pub fn play_player_shot_role(&mut self, position: [f32; 3], volume: f32, role: &str) -> bool {
        self.play_shot_with_priority(position, volume, VoiceKind::PlayerShot, PRIORITY_PLAYER_SHOT, Some(role))
    }

    fn play_shot_with_priority(
        &mut self,
        position: [f32; 3],
        volume: f32,
        kind: VoiceKind,
        priority: i32,
        role: Option<&str>,
    ) -> bool {
        let sound = role.and_then(|role| self.bank.sound(role))
            .or_else(|| self.bank.sound(&self.cfg.shot_name));
        let Some(sound) = sound else {
            self.voice_stats[kind as usize].skipped += 1;
            self.stats.missing_sounds += 1;
            return false;
        };
        let desc = VoiceDesc::new(VoiceId(0), sound)
            .with_volume(volume.max(0.0))
            .with_priority(priority)
            .with_spatial(
                position,
                Attenuation {
                    min_distance: 4.0,
                    max_distance: self.cfg.max_shot_distance,
                    rolloff: 1.5,
                },
            );
        if self.start_voice(desc, kind).is_some() {
            self.stats.shots += 1;
            true
        } else {
            false
        }
    }

    /// Replaces the looping ambient bed and remembers the requested sample.
    /// The director retries a lost voice on the next update.
    pub fn play_ambient(&mut self, name: &str) -> bool {
        let Some(sound) = self.bank.sound(name) else {
            self.stats.missing_sounds += 1;
            return false;
        };
        if !self.release_ambient() {
            return false;
        }
        self.ambient_desired = Some(name.to_owned());
        self.start_ambient_voice(sound)
    }

    /// Stops the ambient bed and releases its reserved slot.
    pub fn stop_ambient(&mut self) {
        self.ambient_desired = None;
        self.release_ambient();
    }

    fn release_ambient(&mut self) -> bool {
        if let Some(old) = self.ambient_voice {
            if self.engine.stop_voice(old).is_err() {
                self.stats.command_errors += 1;
                return false;
            }
            self.ambient_voice = None;
            self.active.remove(&old);
        }
        true
    }

    fn start_ambient_voice(&mut self, sound: SoundId) -> bool {
        let desc = VoiceDesc::new(VoiceId(0), sound)
            .with_volume(self.cfg.ambient_volume)
            .with_looping(true)
            .with_priority(PRIORITY_AMBIENT);
        self.ambient_voice = self.start_voice(desc, VoiceKind::Ambient);
        self.stats.ambient_started += u64::from(self.ambient_voice.is_some());
        self.ambient_voice.is_some()
    }

    fn rearm_ambient(&mut self) {
        if self.ambient_voice.is_some() {
            if self.ambient_desired.is_none() {
                self.release_ambient();
            }
            return;
        }
        if let Some(sound) = self.ambient_desired.as_deref().and_then(|name| self.bank.sound(name)) {
            self.start_ambient_voice(sound);
        }
    }

    pub fn play_flyby(&mut self, position: [f32; 3], variant: u64, volume: f32) -> bool {
        const PRIORITY_FLYBY: i32 = 5;
        self.poll_events();
        if self.active.values().filter(|voice| voice.flyby).count() >= 2 {
            return false;
        }
        let role = if variant % 2 == 0 { "flyby_a" } else { "flyby_b" };
        let Some(sound) = self.bank.sound(role) else { return false };
        let desc = VoiceDesc::new(VoiceId(0), sound)
            .with_volume(0.65 * volume.clamp(0., 1.))
            .with_spatial(position, Attenuation { min_distance: 0.65, max_distance: 3., rolloff: 1. })
            .with_priority(PRIORITY_FLYBY);
        if let Some(voice) = self.start_voice(desc, VoiceKind::Other) {
            self.active.get_mut(&voice).expect("started voice").flyby = true;
            return true;
        }
        false
    }

    pub fn play_blast(&mut self, position: [f32; 3], blocked: bool) -> bool {
        let Some(sound) = self.bank.sound("blast") else { return false };
        let mut desc = VoiceDesc::new(VoiceId(0), sound)
            .with_volume(if blocked { 0.25 } else { 0.85 })
            .with_spatial(position, Attenuation { min_distance: 3., max_distance: 70., rolloff: 1. })
            .with_priority(PRIORITY_SHOT);
        desc.bypass_muffle = true;
        self.start_voice(desc, VoiceKind::Other).is_some()
    }

    /// Reconcile the closest lit campfire with the positional voice budget.
    pub fn reconcile_campfire(
        &mut self,
        current: Option<VoiceId>,
        position: Option<[f32; 3]>,
        changed: bool,
    ) -> Option<VoiceId> {
        if let Some(id) = current.filter(|id| self.active.contains_key(id)) {
            if !changed {
                return Some(id);
            }
            if self.engine.stop_voice(id).is_err() {
                self.stats.command_errors += 1;
                return Some(id);
            }
            self.active.remove(&id);
        }
        let sound = self.bank.sound("campfire")?;
        let desc = VoiceDesc::new(VoiceId(0), sound)
            .with_volume(0.35)
            .with_looping(true)
            .with_spatial(position?, Attenuation {
                min_distance: 1.0,
                max_distance: 16.0,
                rolloff: 1.2,
            })
            .with_priority(PRIORITY_AMBIENT);
        self.start_voice(desc, VoiceKind::Other)
    }

    pub fn blast_muffle(&self, exposure: f32) {
        let _ = self.engine.send_command(gwe_audio::AudioCommand::BlastMuffle(exposure));
    }

    /// Starts a local swimming sound with the same priority as player footsteps.
    pub fn play_swim(&mut self, role: &str, volume: f32) -> bool {
        if !volume.is_finite() || volume <= 0. {
            return false;
        }
        let Some(sound) = self.bank.sound(role) else {
            self.stats.missing_sounds += 1;
            return false;
        };
        let desc = VoiceDesc::new(VoiceId(0), sound)
            .with_volume(volume.clamp(0., 1.))
            .with_priority(PRIORITY_STEP);
        self.start_voice(desc, VoiceKind::Other).is_some()
    }

    /// Starts a non-spatial UI one-shot.
    pub fn play_ui(&mut self, name: &str) -> bool {
        let Some(sound) = self.bank.sound(name) else {
            self.stats.missing_sounds += 1;
            return false;
        };
        let mut desc = VoiceDesc::new(VoiceId(0), sound)
            .with_volume(self.cfg.ui_volume)
            .with_priority(PRIORITY_UI);
        desc.bypass_muffle = true;
        if self.start_voice(desc, VoiceKind::Other).is_some() {
            self.stats.ui_started += 1;
            true
        } else {
            false
        }
    }

    fn npc_budget(&self, kind: VoiceKind) -> (usize, usize) {
        match kind {
            VoiceKind::NpcShot => (
                self.active.values().filter(|v| v.kind == VoiceKind::NpcShot).count(),
                self.npc_shot_limit,
            ),
            VoiceKind::NpcStep | VoiceKind::NpcStepLayer => (
                self.active.values().filter(|v| matches!(v.kind, VoiceKind::NpcStep | VoiceKind::NpcStepLayer)).count(),
                self.npc_step_limit,
            ),
            _ => (0, usize::MAX),
        }
    }

    fn skip_budget_voice(&mut self, kind: VoiceKind) -> Option<VoiceId> {
        self.stats.budget_skipped += 1;
        self.voice_stats[kind as usize].skipped += 1;
        None
    }

    fn reject_voice(&mut self, kind: VoiceKind) -> Option<VoiceId> {
        self.stats.rejected += 1;
        self.voice_stats[kind as usize].skipped += 1;
        None
    }

    fn start_voice(&mut self, mut desc: VoiceDesc, kind: VoiceKind) -> Option<VoiceId> {
        let (mut npc_voices, mut npc_limit) = self.npc_budget(kind);
        if self.active.len() >= self.cfg.max_voices || npc_voices >= npc_limit || kind.is_step_layer() {
            self.poll_events();
            (npc_voices, npc_limit) = self.npc_budget(kind);
        }
        let needs_ambient_slot = kind != VoiceKind::Ambient
            && self.ambient_voice.is_none() && self.ambient_desired.is_some();
        let limit = self.cfg.max_voices.saturating_sub(usize::from(needs_ambient_slot));
        if limit == 0 {
            return self.reject_voice(kind);
        }

        // Optional layers never evict a voice. Keep headroom for sounds
        // arriving later in the frame (typically combat and UI).
        let npc_limited = npc_voices >= npc_limit;
        let can_replace_step_layer = kind == VoiceKind::NpcStep && npc_voices == npc_limit;
        if (npc_limited && !can_replace_step_layer)
            || (kind.is_step_layer() && self.active.len() >= limit.saturating_sub(SECONDARY_VOICE_HEADROOM))
        {
            return self.skip_budget_voice(kind);
        }

        if npc_limited || self.active.len() >= limit {
            let victim = self.active.iter()
                .filter(|(_, v)| v.kind != VoiceKind::Ambient)
                .filter(|(_, v)| !npc_limited || v.kind == VoiceKind::NpcStepLayer)
                .min_by_key(|(_, v)| (v.priority, v.seq))
                .map(|(id, v)| (*id, v.priority, v.kind));
            let Some((id, priority, victim_kind)) = victim else {
                if npc_limited {
                    return self.skip_budget_voice(kind);
                }
                return self.reject_voice(kind);
            };
            if kind != VoiceKind::Ambient && priority >= desc.priority {
                return self.reject_voice(kind);
            }
            if self.engine.stop_voice(id).is_err() {
                self.stats.command_errors += 1;
                return self.reject_voice(kind);
            }
            self.active.remove(&id);
            self.stats.stolen += 1;
            self.voice_stats[victim_kind as usize].stolen += 1;
        }
        let voice = self.voices.next();
        desc.voice = voice;
        match self.engine.play_voice(desc) {
            Ok(()) => {
                self.seq += 1;
                self.active.insert(
                    voice,
                    ActiveVoice {
                        kind,
                        flyby: false,
                        priority: desc.priority,
                        seq: self.seq,
                    },
                );
                self.stats.voices_started += 1;
                self.stats.voices_peak = self.stats.voices_peak.max(self.active.len());
                self.voice_stats[kind as usize].started += 1;
                Some(voice)
            }
            Err(err) => {
                log::debug!("sound: play_voice failed: {err}");
                self.stats.command_errors += 1;
                self.reject_voice(kind)
            }
        }
    }

    /// Drains pending engine events and frees finished/rejected voice slots.
    /// Returns the number of events processed.
    pub fn poll_events(&mut self) -> usize {
        let mut processed = 0;
        while let Some(event) = self.engine.poll_event() {
            processed += 1;
            let (voice, finished) = match event {
                AudioEvent::VoiceFinished { voice } => (voice, true),
                AudioEvent::VoiceRejected { voice } => (voice, false),
            };
            let active = self.active.remove(&voice);
            if finished {
                self.stats.finished += u64::from(active.is_some());
            } else {
                self.stats.backend_rejected += 1;
                self.stats.rejected += 1;
                if let Some(active) = active {
                    self.voice_stats[active.kind as usize].backend_rejected += 1;
                }
            }
            if self.ambient_voice == Some(voice) {
                self.ambient_voice = None;
            }
        }
        processed
    }

    /// Number of voices currently tracked as active.
    pub fn active_voices(&self) -> usize {
        self.active.len()
    }

    /// Cumulative director statistics.
    pub fn stats(&self) -> SoundStats {
        let mut stats = self.stats;
        stats.voices_active = self.active.len();
        stats.ambient_active = self.ambient_voice.is_some();
        stats
    }

    /// Voice counts for one source and sound type.
    pub fn voice_stats(&self, kind: VoiceKind) -> VoiceStats {
        let mut stats = self.voice_stats[kind as usize];
        stats.active = self.active.values().filter(|v| v.kind == kind).count();
        stats
    }

    /// Drop the old world's voices without unloading the bank or reusing
    /// voice IDs. A late completion cannot release a new world's voice.
    /// The desired ambient bed will be restarted on the next update.
    pub fn detach_sources(&mut self) -> bool {
        if self.engine.stop_all().is_err() {
            return false;
        }
        self.active.clear();
        self.ambient_voice = None;
        self.step_clock = 0.0;
        self.step_variant = 0;
        self.last_shots = 0;
        self.shot_order.clear();
        true
    }

    /// Stops every voice and shuts the audio engine down.
    pub fn shutdown(&self) {
        let _ = self.engine.stop_all();
        self.engine.shutdown();
    }
}

/// Surface sample and optional snow overlay. Weight is the snow share of
/// acoustic power, so the two gains preserve the overall footstep level.
#[derive(Clone, Copy, Debug, Default)]
pub struct StepMix {
    pub ground: Option<SoundId>,
    pub snow: Option<(SoundId, f32)>,
}
