//! Sound director: turns game events (player footsteps, NPC shots, ambient
//! loops, UI clicks) into voices on an [`AudioEngine`].
//!
//! * The listener follows the player camera: eye position (`feet + eye_height`)
//!   and the look direction of `(yaw, pitch)` (`yaw = 0` looks down `-Z`, the
//!   GlobalWar/X-Ray convention).
//! * Voices carry priorities: UI and footsteps outrank shots and the looping
//!   ambient bed. When the director's own voice budget is full, the lowest
//!   priority (oldest on ties) voice is stolen; a new voice whose priority is
//!   not strictly higher than the victim's is rejected instead.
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

/// Priority of the looping ambient bed (lowest: stolen first).
pub const PRIORITY_AMBIENT: i32 = 1;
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
    /// Total voices started.
    pub voices_started: u64,
    /// Footsteps played.
    pub footsteps: u64,
    /// Shot voices played.
    pub shots: u64,
    /// NPC shots skipped by the per-update budget.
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
}

struct ActiveVoice {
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
    /// Ambient bed the caller wants playing (`play_ambient`); re-armed after a
    /// steal/finish so the level background never disappears for good (73 A3).
    ambient_desired: Option<String>,
    last_shots: u64,
    shot_order: Vec<(usize, f32)>,
    stats: SoundStats,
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
        }
    }

    /// Director tuning.
    pub fn config(&self) -> &DirectorConfig {
        &self.cfg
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
        footstep(self);
        if let Some(snap) = sim {
            // The counter tracks the simulation, not playback: a higher value
            // is fine (positions arrive separately), a lower one is a reset.
            self.last_shots = snap.shots;
        }
        self.play_positional_shots(shots);
        self.poll_events();
        // Plan 73 A3: bring the wanted ambient bed back as soon as a slot is
        // free (it is stolen first by any shot, being the lowest priority).
        self.rearm_ambient();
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
                continue;
            }
            order.push((index, dist_sq));
        }
        order.sort_by(|a, b| a.1.total_cmp(&b.1));
        let budget = self.cfg.max_shots_per_update;
        for (rank, &(index, _)) in order.iter().enumerate() {
            if rank >= budget {
                self.stats.shots_dropped += 1;
                continue;
            }
            let shot = shots[index];
            let volume = self.cfg.shot_volume * shot.volume.max(0.0);
            if !self.play_shot(shot.position, volume) {
                self.stats.shots_dropped += 1;
            }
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
        if self.start_voice(voice(first, gain, PRIORITY_STEP)).is_none() {
            return false;
        }
        self.stats.footsteps += 1;
        if let Some((sound, weight)) = second.filter(|&(_, w)| w > 0.05) {
            self.start_voice(voice(sound, weight, PRIORITY_STEP - 1));
        }
        true
    }

    /// Starts one positional shot voice at the shooter `position`, attenuated
    /// from [`DirectorConfig::max_shot_distance`]. There is no non-spatial
    /// variant: a shot without a known shooter position is never played.
    pub fn play_shot(&mut self, position: [f32; 3], volume: f32) -> bool {
        self.play_shot_with_priority(position, volume, PRIORITY_SHOT, None)
    }

    /// Starts the local player's own weapon shot: same positional shot, but
    /// with [`PRIORITY_PLAYER_SHOT`] so a full table of NPC shots (priority 6)
    /// cannot reject it (plan 73 A3: the oldest NPC shot is stolen instead).
    pub fn play_player_shot(&mut self, position: [f32; 3], volume: f32) -> bool {
        self.play_shot_with_priority(position, volume, PRIORITY_PLAYER_SHOT, None)
    }

    /// Starts a local weapon-specific sample, falling back to the shared shot.
    pub fn play_player_shot_role(&mut self, position: [f32; 3], volume: f32, role: &str) -> bool {
        self.play_shot_with_priority(position, volume, PRIORITY_PLAYER_SHOT, Some(role))
    }

    fn play_shot_with_priority(
        &mut self,
        position: [f32; 3],
        volume: f32,
        priority: i32,
        role: Option<&str>,
    ) -> bool {
        let sound = role.and_then(|role| self.bank.sound(role))
            .or_else(|| self.bank.sound(&self.cfg.shot_name));
        let Some(sound) = sound else {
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
        if self.start_voice(desc).is_some() {
            self.stats.shots += 1;
            true
        } else {
            false
        }
    }

    /// Starts the looping ambient bed under `name` (replacing a previous
    /// ambient voice) and remembers it as the wanted bed: if the voice is
    /// later stolen or finishes, [`Self::update`] re-arms it as soon as a
    /// slot is free (plan 73 A3). Returns `false` when the sound is missing or
    /// the voice budget is full of higher-priority voices (the bed is still
    /// remembered and retried).
    pub fn play_ambient(&mut self, name: &str) -> bool {
        let Some(sound) = self.bank.sound(name) else {
            self.stats.missing_sounds += 1;
            return false;
        };
        self.ambient_desired = Some(name.to_owned());
        self.start_ambient_voice(sound, true)
    }

    /// Stops the ambient bed and forgets the wanted one (level switch, mute).
    pub fn stop_ambient(&mut self) {
        self.ambient_desired = None;
        if let Some(old) = self.ambient_voice.take() {
            let _ = self.engine.stop_voice(old);
            self.active.remove(&old);
        }
    }

    /// (Re)starts the ambient voice for `sound`; `steal` allows displacing a
    /// voice when the budget is full (explicit `play_ambient`), while the
    /// per-frame re-arm waits for a free slot without touching other voices.
    fn start_ambient_voice(&mut self, sound: gwe_audio::SoundId, steal: bool) -> bool {
        if let Some(old) = self.ambient_voice.take() {
            let _ = self.engine.stop_voice(old);
            self.active.remove(&old);
        }
        if !steal && self.active.len() >= self.cfg.max_voices {
            return false;
        }
        let desc = VoiceDesc::new(VoiceId(0), sound)
            .with_volume(self.cfg.ambient_volume)
            .with_looping(true)
            .with_priority(PRIORITY_AMBIENT);
        match self.start_voice(desc) {
            Some(voice) => {
                self.ambient_voice = Some(voice);
                self.stats.ambient_started += 1;
                true
            }
            None => false,
        }
    }

    /// Re-arms the remembered ambient bed after a steal/finish when a slot is
    /// free; costs nothing when the bed is playing or none was requested.
    fn rearm_ambient(&mut self) {
        if self.ambient_voice.is_some() || self.active.len() >= self.cfg.max_voices {
            return;
        }
        let Some(name) = self.ambient_desired.clone() else {
            return;
        };
        if let Some(sound) = self.bank.sound(&name) {
            self.start_ambient_voice(sound, false);
        }
    }

    pub fn play_flyby(&mut self, position: [f32; 3], variant: u64, volume: f32) -> bool {
        const PRIORITY_FLYBY: i32 = 7;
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
        if let Some(voice) = self.start_voice(desc) {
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
            .with_priority(8);
        desc.bypass_muffle = true;
        self.start_voice(desc).is_some()
    }

    pub fn blast_muffle(&self, exposure: f32) {
        let _ = self.engine.send_command(gwe_audio::AudioCommand::BlastMuffle(exposure));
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
        if self.start_voice(desc).is_some() {
            self.stats.ui_started += 1;
            true
        } else {
            false
        }
    }

    /// Starts `desc` under the voice budget: when full, the lowest-priority
    /// (oldest on ties) voice is stolen if its priority is strictly lower than
    /// the new voice's; otherwise the new voice is rejected.
    fn start_voice(&mut self, mut desc: VoiceDesc) -> Option<VoiceId> {
        if self.cfg.max_voices == 0 {
            self.stats.rejected += 1;
            return None;
        }
        if self.active.len() >= self.cfg.max_voices {
            // Plan 73 A2: a voice that already finished in the engine must not
            // block a new request (direct weapon/UI calls arrive between
            // updates), so drain the finished/rejected events before stealing
            // or rejecting.
            self.poll_events();
        }
        while self.active.len() >= self.cfg.max_voices {
            let victim = self
                .active
                .iter()
                .min_by(|a, b| {
                    a.1.priority
                        .cmp(&b.1.priority)
                        .then(a.1.seq.cmp(&b.1.seq))
                })
                .map(|(id, v)| (*id, v.priority));
            match victim {
                Some((voice, priority)) if priority < desc.priority => {
                    let _ = self.engine.stop_voice(voice);
                    self.active.remove(&voice);
                    if self.ambient_voice == Some(voice) {
                        self.ambient_voice = None;
                    }
                    self.stats.stolen += 1;
                }
                _ => {
                    self.stats.rejected += 1;
                    return None;
                }
            }
        }
        let voice = self.voices.next();
        desc.voice = voice;
        match self.engine.play_voice(desc) {
            Ok(()) => {
                self.seq += 1;
                self.active.insert(
                    voice,
                    ActiveVoice {
                        flyby: false,
                        priority: desc.priority,
                        seq: self.seq,
                    },
                );
                self.stats.voices_started += 1;
                Some(voice)
            }
            Err(err) => {
                log::debug!("sound: play_voice failed: {err}");
                self.stats.rejected += 1;
                None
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
            if self.active.remove(&voice).is_some() {
                if finished {
                    self.stats.finished += 1;
                } else {
                    self.stats.rejected += 1;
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
