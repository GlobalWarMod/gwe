//! Unit tests of `gwe-sound` on a mock [`AudioEngine`] that records commands.

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};

use gwe_audio::{
    AudioCommand, AudioEngine, AudioError, AudioEvent, BackendKind, CallbackStatsSnapshot,
    Capabilities, DecodedAudio, DeviceInfo, ListenerPose, SoundId, VoiceDesc, VoiceId,
};
use gwe_sound::{
    BankConfig, DirectorConfig, PlayerState, PositionalShot, SimSnapshot, SoundBank, SoundDirector, VoiceKind,
    PRIORITY_AMBIENT, PRIORITY_PLAYER_SHOT, PRIORITY_SHOT, PRIORITY_STEP,
};

/// Test root with real GlobalWar `.ogg` files (tests are skipped when absent).
const TEST_ROOT: &str = r"D:\Games\GlobalWarRust";

#[derive(Default)]
struct MockInner {
    commands: Vec<AudioCommand>,
    events: VecDeque<AudioEvent>,
    started: Vec<VoiceId>,
}

struct MockEngine {
    info: DeviceInfo,
    caps: Capabilities,
    inner: Mutex<MockInner>,
}

impl MockEngine {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            info: DeviceInfo {
                name: "mock".to_owned(),
                sample_rate: 48_000,
                channels: 2,
                backend: BackendKind::Null,
            },
            caps: Capabilities {
                max_voices: 32,
                spatial: true,
                resampling: true,
            },
            inner: Mutex::new(MockInner::default()),
        })
    }

    fn voices(&self) -> Vec<VoiceDesc> {
        self.inner
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter_map(|c| match c {
                AudioCommand::PlayVoice(d) => Some(*d),
                _ => None,
            })
            .collect()
    }

    fn stopped(&self) -> Vec<VoiceId> {
        self.inner
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter_map(|c| match c {
                AudioCommand::StopVoice(v) => Some(*v),
                _ => None,
            })
            .collect()
    }

    fn listeners(&self) -> Vec<ListenerPose> {
        self.inner
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter_map(|c| match c {
                AudioCommand::SetListener(p) => Some(*p),
                _ => None,
            })
            .collect()
    }

    fn master_volumes(&self) -> Vec<f32> {
        self.inner
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter_map(|c| match c {
                AudioCommand::SetMasterVolume(v) => Some(*v),
                _ => None,
            })
            .collect()
    }

    fn registered(&self) -> usize {
        self.inner
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|c| matches!(c, AudioCommand::RegisterSound { .. }))
            .count()
    }

    fn push_event(&self, event: AudioEvent) {
        self.inner.lock().unwrap().events.push_back(event);
    }

    /// Simulates the audio thread finishing every started non-looping voice.
    fn finish_started(&self) {
        let mut inner = self.inner.lock().unwrap();
        let started: Vec<VoiceId> = inner.started.drain(..).collect();
        for voice in started {
            inner.events.push_back(AudioEvent::VoiceFinished { voice });
        }
    }
}

impl AudioEngine for MockEngine {
    fn device_info(&self) -> &DeviceInfo {
        &self.info
    }

    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    fn submit_sound(&self, sound: SoundId, audio: Arc<DecodedAudio>) -> Result<(), AudioError> {
        self.inner
            .lock()
            .unwrap()
            .commands
            .push(AudioCommand::RegisterSound { sound, audio });
        Ok(())
    }

    fn unregister_sound(&self, sound: SoundId) -> Result<(), AudioError> {
        self.inner
            .lock()
            .unwrap()
            .commands
            .push(AudioCommand::UnregisterSound { sound });
        Ok(())
    }

    fn send_command(&self, command: AudioCommand) -> Result<(), AudioError> {
        let mut inner = self.inner.lock().unwrap();
        if let AudioCommand::PlayVoice(desc) = &command {
            inner.started.push(desc.voice);
        }
        inner.commands.push(command);
        Ok(())
    }

    fn poll_event(&self) -> Option<AudioEvent> {
        self.inner.lock().unwrap().events.pop_front()
    }

    fn stats(&self) -> CallbackStatsSnapshot {
        CallbackStatsSnapshot::default()
    }

    fn shutdown(&self) {}
}

fn tone(seconds: f32) -> Arc<DecodedAudio> {
    let rate = 48_000u32;
    let frames = (rate as f32 * seconds) as usize;
    Arc::new(DecodedAudio {
        sample_rate: rate,
        channels: 1,
        samples: vec![0.1; frames],
    })
}

fn bank_with(names: &[&str]) -> SoundBank {
    let mut bank = SoundBank::new();
    for name in names {
        bank.register_decoded(name, tone(0.1));
    }
    bank.load(Path::new("."));
    bank
}

fn listener() -> ListenerPose {
    ListenerPose::default()
}

#[test]
fn bank_loads_real_ogg_with_cache_and_reports_errors() {
    let root = Path::new(TEST_ROOT);
    if !root.join("gamedata/sounds/help_4.ogg").is_file() || !root.join("gamedata/sounds/help_6.ogg").is_file() {
        eprintln!("skip: no test root ogg at {TEST_ROOT}");
        return;
    }
    let mut bank = SoundBank::new();
    bank.register("step_a", "gamedata/sounds/help_4.ogg");
    bank.register("step_b", "gamedata/sounds/help_6.ogg");
    bank.register("step_copy", "gamedata/sounds/help_4.ogg");
    bank.register("missing", "gamedata/sounds/no_such_file_xyz.ogg");
    let stats = bank.load(root);

    assert_eq!(stats.sounds, 3, "three names loaded");
    assert_eq!(stats.failed, 1, "missing file reported");
    assert_eq!(bank.errors().len(), 1);
    assert!(bank.errors()[0].contains("missing"));
    assert!(stats.bytes > 0);
    assert!(stats.load_ms >= 0.0);
    assert!(stats.file_bytes > 0);

    let id_a = bank.sound("step_a").expect("step_a id");
    let id_b = bank.sound("step_b").expect("step_b id");
    let id_copy = bank.sound("step_copy").expect("step_copy id");
    let audio_a = bank.audio(id_a).expect("step_a audio");
    let audio_b = bank.audio(id_b).expect("step_b audio");
    let audio_copy = bank.audio(id_copy).expect("step_copy audio");
    assert!(audio_a.sample_rate > 0 && audio_a.channels > 0);
    assert!(audio_a.duration_secs() > 0.0);
    assert!(!audio_b.is_empty());
    // Path cache: the same file maps to the same shared buffer.
    assert!(Arc::ptr_eq(audio_a, audio_copy), "same path shares the decoded buffer");
    // Unique decoded memory: two files only.
    let unique_bytes = (audio_a.samples.len() * 4 + audio_b.samples.len() * 4) as u64;
    assert_eq!(stats.bytes, unique_bytes, "bytes count unique buffers");
    assert!(bank.duration("step_a").unwrap() > 0.0);
    assert!(bank.has("step_b") && !bank.has("missing"));
}

#[test]
fn bank_rejects_oversized_and_over_budget_files() {
    let root = Path::new(TEST_ROOT);
    if !root.join("gamedata/sounds/help_4.ogg").is_file() {
        eprintln!("skip: no test root ogg");
        return;
    }
    // Per-file size limit.
    let mut bank = SoundBank::with_config(BankConfig {
        max_file_bytes: 100,
        ..BankConfig::default()
    });
    bank.register("big", "gamedata/sounds/help_4.ogg");
    let stats = bank.load(root);
    assert_eq!(stats.sounds, 0);
    assert_eq!(stats.failed, 1);
    assert!(bank.errors()[0].contains("too large"), "errors: {:?}", bank.errors());

    // Total decoded memory limit (one buffer is far larger than 8 bytes).
    let mut bank = SoundBank::with_config(BankConfig {
        max_total_pcm_bytes: 8,
        ..BankConfig::default()
    });
    bank.register("first", "gamedata/sounds/help_4.ogg");
    let stats = bank.load(root);
    assert_eq!(stats.sounds, 0);
    assert_eq!(stats.failed, 1);
    assert!(bank.errors()[0].contains("memory limit"), "errors: {:?}", bank.errors());
}

#[test]
fn director_submits_bank_and_missing_sounds_are_silent() {
    let engine = MockEngine::new();
    let mut bank = SoundBank::new();
    bank.register_decoded("tone", tone(0.05));
    bank.register("missing", "no/such/file.ogg");
    let stats = bank.load(Path::new("."));
    assert_eq!(stats.sounds, 1);
    assert_eq!(stats.failed, 1);

    let mut director = SoundDirector::new(engine.clone(), bank, DirectorConfig::default());
    assert_eq!(engine.registered(), 1, "bank buffers submitted on creation");

    // Empty roles are silent and counted, never a panic.
    assert!(!director.play_footstep(3.0));
    assert!(!director.play_shot([1.0, 2.0, 3.0], 0.3));
    assert!(!director.play_ambient("ambient"));
    assert!(!director.play_ui("click"));
    assert_eq!(director.stats().missing_sounds, 4);
    assert_eq!(director.active_voices(), 0);
    assert!(engine.voices().is_empty());
}

#[test]
fn material_footsteps_keep_priority_and_fall_back_once() {
    let engine = MockEngine::new();
    let bank = bank_with(&["footstep_a", "footstep_b", "wood"]);
    let expected = ["wood", "footstep_a", "footstep_b"].map(|role| bank.sound(role).unwrap());
    let mut director = SoundDirector::new(engine.clone(), bank, DirectorConfig::default());
    for id in [Some(expected[0]), Some(SoundId(u64::MAX)), None] {
        director.update_with_step_sound(ListenerPose::default(), Some((3., id)), None, &[]);
    }
    let voices = engine.voices();
    assert_eq!(voices.iter().map(|v| v.sound).collect::<Vec<_>>(), expected);
    assert!(voices.iter().all(|v| !v.spatial && v.priority == PRIORITY_STEP));
    assert_eq!(director.stats().footsteps, 3);
    assert_eq!(director.stats().missing_sounds, 0);
}

#[test]
fn positional_footsteps_use_the_surface_sample_and_keep_spatial_fallback() {
    let engine = MockEngine::new();
    let bank = bank_with(&["footstep_a", "wood"]);
    let wood = bank.sound("wood").unwrap();
    let fallback = bank.sound("footstep_a").unwrap();
    let mut director = SoundDirector::new(engine.clone(), bank, DirectorConfig::default());
    let position = [1., 2., 3.];
    assert!(director.play_positional_step_sound(3., position, 12., Some(wood)));
    assert!(director.play_positional_step_sound(3., position, 12., Some(SoundId(u64::MAX))));
    let voices = engine.voices();
    assert_eq!(voices.iter().map(|voice| voice.sound).collect::<Vec<_>>(), [wood, fallback]);
    assert!(voices.iter().all(|voice| voice.spatial && voice.priority < PRIORITY_SHOT));
    assert_eq!(director.stats().footsteps, 2);
}

#[test]
fn footsteps_follow_player_speed_and_ground() {
    let engine = MockEngine::new();
    let bank = bank_with(&["footstep_a", "footstep_b"]);
    let mut director = SoundDirector::new(engine.clone(), bank, DirectorConfig::default());
    let mut state = PlayerState {
        position: [1.0, 0.0, 2.0],
        velocity: [0.0, 0.0, 0.0],
        grounded: true,
        yaw: 0.0,
        pitch: 0.0,
        eye_height: 1.7,
    };
    let dt = 1.0 / 60.0;
    let tick = |director: &mut SoundDirector, state: &PlayerState, frames: usize, engine: &MockEngine| {
        for _ in 0..frames {
            director.update(dt, state.listener_pose(), Some(state), None, &[]);
            engine.finish_started();
        }
    };

    // Standing 2 s: silent.
    tick(&mut director, &state, 120, &engine);
    assert_eq!(director.stats().footsteps, 0, "standing makes no steps");

    // Walking 4 s at 3 m/s (~2 steps/s: interval 0.5 s).
    state.velocity = [3.0, 0.0, 0.0];
    tick(&mut director, &state, 240, &engine);
    let walk = director.stats().footsteps;
    assert!((walk as i64 - 8).abs() <= 1, "walking steps in 4 s = {walk}");

    // Airborne: no steps.
    state.grounded = false;
    tick(&mut director, &state, 60, &engine);
    assert_eq!(director.stats().footsteps, walk, "airborne is silent");

    // Running 4 s at 5.5 m/s: visibly more frequent than walking.
    state.grounded = true;
    state.velocity = [5.5, 0.0, 0.0];
    tick(&mut director, &state, 240, &engine);
    let run = director.stats().footsteps - walk;
    assert!(run > walk, "run steps {run} > walk steps {walk}");
    assert!(run >= 10, "running steps in 4 s = {run}");

    // Both footstep variants are used (round-robin).
    let used: HashSet<SoundId> = engine.voices().iter().map(|v| v.sound).collect();
    assert_eq!(used.len(), 2, "both footstep variants played");
    // Footsteps are non-spatial, step priority.
    for voice in engine.voices() {
        assert!(!voice.spatial);
        assert_eq!(voice.priority, PRIORITY_STEP);
        assert!(voice.volume > 0.0 && voice.volume <= 1.0);
    }
    assert_eq!(director.stats().footsteps, walk + run);
}

#[test]
fn combat_voice_budget_keeps_ambient_and_selects_nearest_shots() {
    let engine = MockEngine::new();
    let bank = bank_with(&["ambient", "shot", "footstep_a"]);
    let cfg = DirectorConfig {
        max_voices: 3,
        ..DirectorConfig::default()
    };
    let mut director = SoundDirector::new(engine.clone(), bank, cfg);
    assert!(director.play_ambient("ambient"));
    assert!(engine.voices()[0].looping);
    assert_eq!(engine.voices()[0].priority, PRIORITY_AMBIENT);

    // The counter alone never plays a shot: no shooter position, no voice
    // (plan 72 V3: the director must not put NPC fire in the listener's head).
    director.update(
        1.0 / 60.0,
        listener(),
        None,
        Some(SimSnapshot { shots: 5 }),
        &[],
    );
    assert_eq!(director.stats().shots, 0);
    assert_eq!(director.stats().shots_dropped, 0);
    assert_eq!(engine.voices().len(), 1, "only the ambient voice");

    // 5 positional shots in one update: only the 2 nearest start, 3 are
    // dropped by the per-update budget.
    let shots = [
        PositionalShot { position: [30.0, 0.0, 0.0], volume: 1.0 },
        PositionalShot { position: [10.0, 0.0, 0.0], volume: 1.0 },
        PositionalShot { position: [400.0, 0.0, 0.0], volume: 1.0 }, // beyond max distance
        PositionalShot { position: [12.0, 0.0, 0.0], volume: 0.5 },
        PositionalShot { position: [20.0, 0.0, 0.0], volume: 1.0 },
    ];
    director.update(
        1.0 / 60.0,
        listener(),
        None,
        Some(SimSnapshot { shots: 10 }),
        &shots,
    );
    let stats = director.stats();
    assert_eq!(stats.shots, 2, "per-update shot budget");
    assert_eq!(stats.shots_dropped, 3, "one out of range + two over budget");
    assert_eq!(stats.stolen, 0);
    assert!(engine.stopped().is_empty());
    assert!(stats.ambient_active);
    assert_eq!(director.active_voices(), 3, "voice budget respected");

    // No new shots while the same slice is not offered again.
    director.update(
        1.0 / 60.0,
        listener(),
        None,
        Some(SimSnapshot { shots: 10 }),
        &[],
    );
    assert_eq!(director.stats().shots, 2);

    // Positional NPC shots: spatial at the shooter, attenuated from
    // max_shot_distance, shot priority, volume = shot_volume * shot.volume.
    let voices: Vec<VoiceDesc> = engine
        .voices()
        .into_iter()
        .filter(|v| v.priority == PRIORITY_SHOT)
        .collect();
    assert_eq!(voices.len(), 2);
    let cfg = DirectorConfig::default();
    assert!(voices.iter().all(|v| v.spatial));
    assert_eq!(voices[0].position, [10.0, 0.0, 0.0], "nearest shot first");
    assert_eq!(voices[1].position, [12.0, 0.0, 0.0], "second nearest");
    assert!((voices[0].volume - cfg.shot_volume).abs() < 1e-6);
    assert!((voices[1].volume - cfg.shot_volume * 0.5).abs() < 1e-6);
    assert_eq!(voices[0].attenuation.max_distance, cfg.max_shot_distance);
}

#[test]
fn voice_budget_rejects_equal_or_higher_priority_and_events_free_slots() {
    let engine = MockEngine::new();
    let bank = bank_with(&["footstep_a", "shot"]);
    let cfg = DirectorConfig {
        max_voices: 1,
        ..DirectorConfig::default()
    };
    let mut director = SoundDirector::new(engine.clone(), bank, cfg);
    assert!(director.play_footstep(3.0));
    assert_eq!(director.active_voices(), 1);
    // A shot (lower priority than a step) cannot steal the step.
    assert!(!director.play_shot([2.0, 0.0, 0.0], 0.3));
    assert_eq!(director.stats().shots, 0);
    assert_eq!(director.stats().rejected, 1);
    assert!(engine.stopped().is_empty());

    // VoiceFinished releases the slot.
    let voice = engine.voices()[0].voice;
    engine.push_event(AudioEvent::VoiceFinished { voice });
    assert_eq!(director.poll_events(), 1);
    assert_eq!(director.active_voices(), 0);
    assert_eq!(director.stats().finished, 1);

    // Spatial shot after the slot is free: attenuated from the shooter.
    assert!(director.play_shot([12.0, 3.0, -4.0], 0.4));
    let last = *engine.voices().last().unwrap();
    assert!(last.spatial);
    assert_eq!(last.position, [12.0, 3.0, -4.0]);
    assert_eq!(last.attenuation.max_distance, DirectorConfig::default().max_shot_distance);
    assert_eq!(last.priority, PRIORITY_SHOT);
    assert_eq!(last.volume, 0.4);
    assert_eq!(director.stats().shots, 1);

    // VoiceRejected also frees a tracked voice.
    engine.push_event(AudioEvent::VoiceRejected { voice: last.voice });
    director.poll_events();
    assert_eq!(director.active_voices(), 0);
    assert_eq!(director.stats().rejected, 2);
}

#[test]
fn listener_follows_player_camera_and_master_volume_is_sent() {
    let state = PlayerState {
        position: [10.0, 2.0, -5.0],
        velocity: [0.0, 0.0, 0.0],
        grounded: true,
        yaw: 0.0,
        pitch: 0.0,
        eye_height: 1.7,
    };
    let pose = state.listener_pose();
    assert!((pose.position[0] - 10.0).abs() < 1e-6);
    assert!((pose.position[1] - 3.7).abs() < 1e-6);
    assert!((pose.position[2] + 5.0).abs() < 1e-6);
    // yaw = 0 looks down -Z.
    assert!((pose.forward[0]).abs() < 1e-6);
    assert!((pose.forward[1]).abs() < 1e-6);
    assert!((pose.forward[2] + 1.0).abs() < 1e-6);

    // yaw = +90 deg looks down -X (GlobalWar convention).
    let mut turned = state;
    turned.yaw = std::f32::consts::FRAC_PI_2;
    let pose = turned.listener_pose();
    assert!((pose.forward[0] + 1.0).abs() < 1e-5, "forward = {:?}", pose.forward);
    assert!(pose.forward[1].abs() < 1e-5);
    assert!(pose.forward[2].abs() < 1e-5);

    // pitch > 0 looks up.
    let mut up = state;
    up.pitch = (30.0f32).to_radians();
    let fwd = up.listener_pose().forward;
    assert!((fwd[1] - 0.5).abs() < 1e-3, "forward.y = {}", fwd[1]);

    let engine = MockEngine::new();
    let bank = bank_with(&["shot"]);
    let mut director = SoundDirector::new(engine.clone(), bank, DirectorConfig::default());
    director.update(1.0 / 60.0, pose, Some(&turned), None, &[]);
    let sent = engine.listeners();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0], pose);
    // Unchanged pose is not re-sent.
    director.update(1.0 / 60.0, pose, Some(&turned), None, &[]);
    assert_eq!(engine.listeners().len(), 1);

    director.set_master_volume(0.5);
    assert_eq!(engine.master_volumes(), vec![0.5]);
    director.set_master_volume(0.0);
    assert_eq!(engine.master_volumes(), vec![0.5, 0.0]);
}

#[test]
fn default_director_config_limits() {
    let cfg = DirectorConfig::default();
    assert_eq!(cfg.max_voices, 32);
    assert!(cfg.step_walk_interval > cfg.step_run_interval);
    assert!(cfg.step_min_speed < cfg.step_run_speed);
    assert!(cfg.max_shots_per_update >= 1);
    assert!(PRIORITY_STEP > PRIORITY_AMBIENT && PRIORITY_SHOT > PRIORITY_AMBIENT);
}

/// Plan 73 A2: the director must drain voices the engine already reported as
/// finished before it decides to steal or reject (both at the start of the
/// frame update and on a direct weapon/UI request between updates).
#[test]
fn finished_voice_is_released_before_a_new_request_is_rejected() {
    let engine = MockEngine::new();
    let bank = bank_with(&["shot", "footstep_a"]);
    let cfg = DirectorConfig {
        max_voices: 1,
        ..DirectorConfig::default()
    };
    let mut director = SoundDirector::new(engine.clone(), bank, cfg);

    // Direct call between updates: the slot is occupied by a footstep, the
    // engine reports it finished, then a shot asks for the single slot.
    assert!(director.play_footstep(3.0));
    assert_eq!(director.active_voices(), 1);
    let voice = engine.voices()[0].voice;
    engine.push_event(AudioEvent::VoiceFinished { voice });
    assert!(
        director.play_shot([3.0, 0.0, 0.0], 0.35),
        "a finished voice must not reject the next request"
    );
    assert_eq!(director.stats().finished, 1);
    assert_eq!(director.stats().shots, 1);
    assert_eq!(director.stats().stolen, 0, "nothing had to be stolen");
    assert_eq!(director.stats().rejected, 0);
    assert_eq!(director.active_voices(), 1);

    // Frame path: the finished shot is freed before the next frame's
    // footsteps/shots compete for the slot.
    let shot_voice = engine.voices().last().unwrap().voice;
    engine.push_event(AudioEvent::VoiceFinished { voice: shot_voice });
    let shots = [PositionalShot {
        position: [1.0, 0.0, 0.0],
        volume: 1.0,
    }];
    director.update(
        1.0 / 60.0,
        listener(),
        None,
        Some(SimSnapshot { shots: 1 }),
        &shots,
    );
    assert_eq!(director.stats().finished, 2);
    assert_eq!(
        director.stats().shots,
        2,
        "new shot accepted into the freed slot"
    );
    assert_eq!(director.stats().rejected, 0);
}

/// Plan 73 A3: the player's own shot outranks NPC fire, so a voice table
/// full of NPC shots cannot reject it; the oldest NPC shot is stolen instead.
#[test]
fn player_shot_is_accepted_when_the_table_is_full_of_npc_shots() {
    let engine = MockEngine::new();
    let bank = bank_with(&["shot"]);
    let cfg = DirectorConfig {
        max_voices: 2,
        ..DirectorConfig::default()
    };
    let mut director = SoundDirector::new(engine.clone(), bank, cfg);
    assert!(director.play_shot([5.0, 0.0, 0.0], 0.35));
    assert!(director.play_shot([6.0, 0.0, 0.0], 0.35));
    assert_eq!(director.active_voices(), 2);
    let first_npc_voice = engine.voices()[0].voice;
    // Table is full of equal-priority NPC shots: a third NPC shot is still
    // rejected, but the local player's shot goes in by stealing the oldest.
    assert!(!director.play_shot([7.0, 0.0, 0.35_f32.max(0.0)], 0.35));
    assert_eq!(director.stats().rejected, 1);
    assert!(director.play_player_shot([0.1, 0.0, -0.4], 0.9));
    assert_eq!(director.stats().stolen, 1, "oldest NPC shot stolen");
    assert!(engine.stopped().contains(&first_npc_voice));
    assert_eq!(director.active_voices(), 2);
    let player_voice = *engine.voices().last().unwrap();
    assert_eq!(player_voice.priority, PRIORITY_PLAYER_SHOT);
    assert!(player_voice.spatial);
}

#[test]
fn local_shot_role_chooses_one_sample_and_falls_back_when_missing() {
    let engine = MockEngine::new();
    let bank = bank_with(&["shot", "local_weapon_shot_0"]);
    let local = bank.sound("local_weapon_shot_0").unwrap();
    let shared = bank.sound("shot").unwrap();
    let mut director = SoundDirector::new(engine.clone(), bank, DirectorConfig::default());
    let position = [0.1, 0.0, -0.5];
    assert!(director.play_player_shot_role(position, 0.9, "local_weapon_shot_0"));
    assert!(director.play_player_shot_role(position, 0.9, "missing"));
    let voices = engine.voices();
    assert_eq!(voices.iter().map(|voice| voice.sound).collect::<Vec<_>>(), [local, shared]);
    assert!(voices.iter().all(|voice| voice.priority == PRIORITY_PLAYER_SHOT));
}

#[test]
fn detach_drops_old_shots_and_late_completion_cannot_steal_new_ambient() {
    let engine = MockEngine::new();
    let bank = bank_with(&["ambient", "shot"]);
    let mut director = SoundDirector::new(engine.clone(), bank, DirectorConfig::default());
    assert!(director.play_ambient("ambient"));
    assert!(director.play_shot([5.0, 0.0, 0.0], 0.35));
    let old = engine.voices()[0].voice;
    assert!(director.detach_sources());
    assert_eq!(director.active_voices(), 0);
    director.update(0.0, listener(), None, None, &[]);
    assert_eq!(director.active_voices(), 1);
    engine.push_event(AudioEvent::VoiceFinished { voice: old });
    director.update(0.0, listener(), None, None, &[]);
    assert_eq!(director.active_voices(), 1);
    assert_eq!(director.stats().ambient_started, 2);
}

#[test]
fn combat_voice_budget_rearms_ambient_after_backend_loss() {
    let engine = MockEngine::new();
    let bank = bank_with(&["ambient", "shot"]);
    let cfg = DirectorConfig {
        max_voices: 2,
        ..DirectorConfig::default()
    };
    let mut director = SoundDirector::new(engine.clone(), bank, cfg);
    assert!(director.play_ambient("ambient"));
    let ambient = engine.voices()[0].voice;
    assert!(director.play_shot([4.0, 0.0, 0.0], 0.35));
    for _ in 0..10 {
        assert!(!director.play_shot([5.0, 0.0, 0.0], 0.35));
        director.update(1.0 / 60.0, listener(), None, None, &[]);
    }
    assert!(engine.stopped().is_empty());
    assert_eq!(director.stats().ambient_started, 1);
    assert_eq!(director.voice_stats(VoiceKind::NpcShot).skipped, 10);
    engine.push_event(AudioEvent::VoiceRejected { voice: ambient });
    director.update(1.0 / 60.0, listener(), None, None, &[]);
    assert_eq!(director.stats().ambient_started, 2);
    assert_eq!(director.voice_stats(VoiceKind::Ambient).backend_rejected, 1);
    assert_eq!(director.active_voices(), 2);
    assert!(engine.voices().last().unwrap().looping);
    director.stop_ambient();
    director.update(1.0 / 60.0, listener(), None, None, &[]);
    assert_eq!(director.stats().ambient_started, 2);
    assert_eq!(director.active_voices(), 1);
}

#[test]
fn combat_voice_budget_caps_npc_sources_and_preserves_local_sounds() {
    let engine = MockEngine::new();
    let bank = bank_with(&["ambient", "shot", "footstep_a", "click"]);
    let cfg = DirectorConfig { max_voices: 4, ..DirectorConfig::default() };
    let mut director = SoundDirector::new(engine.clone(), bank, cfg);
    director.set_npc_voice_limits(2, 1);
    let point = [4.0, 0.0, 0.0];
    assert!(director.play_ambient("ambient"));
    assert!(director.play_positional_footstep(3., point, 16.));
    assert!(!director.play_positional_footstep(3., point, 16.));
    assert!(director.play_shot(point, 0.35));
    assert!(director.play_shot(point, 0.35));
    assert!(!director.play_shot(point, 0.35));
    assert!(director.play_player_shot(point, 1.));
    assert!(director.play_footstep(3.));
    assert!(director.play_ui("click"));
    assert_eq!(director.active_voices(), 4);
    assert_eq!(director.voice_stats(VoiceKind::NpcStep).stolen, 1);
    assert_eq!(director.voice_stats(VoiceKind::NpcShot).stolen, 2);
    assert_eq!(director.voice_stats(VoiceKind::PlayerShot).active, 1);
    assert_eq!(director.voice_stats(VoiceKind::PlayerStep).active, 1);
    assert_eq!(director.stats().ui_started, 1);
    assert!(director.stats().ambient_active);
    assert!(!engine.stopped().contains(&engine.voices()[0].voice));
}

#[test]
fn combat_voice_budget_sheds_secondary_layers_before_primary_contacts() {
    let engine = MockEngine::new();
    let bank = bank_with(&["ambient", "footstep_a", "snow"]);
    let mix = gwe_sound::StepMix {
        ground: bank.sound("footstep_a"),
        snow: bank.sound("snow").map(|sound| (sound, 0.25)),
    };
    let cfg = DirectorConfig { max_voices: 6, ..DirectorConfig::default() };
    let mut director = SoundDirector::new(engine.clone(), bank, cfg);
    director.set_npc_voice_limits(0, 2);
    let point = Some(([4.0, 0.0, 0.0], 16.));
    assert!(director.play_layered_step(3., mix, point));
    assert_eq!(director.voice_stats(VoiceKind::NpcStepLayer).active, 1);
    assert!(director.play_layered_step(3., mix, point));
    assert_eq!(director.voice_stats(VoiceKind::NpcStep).active, 2);
    let layer = director.voice_stats(VoiceKind::NpcStepLayer);
    assert_eq!((layer.active, layer.started, layer.skipped, layer.stolen), (0, 1, 1, 1));
    assert!(director.play_ambient("ambient"));
    assert!(director.play_layered_step(3., mix, None));
    assert_eq!(director.voice_stats(VoiceKind::PlayerStep).active, 1);
    assert_eq!(director.voice_stats(VoiceKind::PlayerStepLayer).skipped, 1);
    assert_eq!(director.stats().rejected, 0);
    director.set_npc_voice_limits(0, 0);
    assert!(!director.play_positional_footstep(3., point.unwrap().0, 16.));
    assert_eq!(director.voice_stats(VoiceKind::NpcStep).active, 2, "existing voices drain");
}

#[test]
fn snow_step_preserves_power_and_counts_one_spatial_contact() {
    use gwe_sound::StepMix;
    let engine = MockEngine::new();
    let bank = bank_with(&["footstep_a", "snow"]);
    let ground = bank.sound("footstep_a");
    let snow = bank.sound("snow").unwrap();
    let mut director = SoundDirector::new(engine.clone(), bank, DirectorConfig::default());
    let place = Some(([2., 1., 3.], 16.));
    for share in [0., 0.25, 1.] {
        let mix = StepMix { ground, snow: Some((snow, share)) };
        assert!(director.play_layered_step(3., mix, place));
    }
    let voices = engine.voices();
    assert_eq!(voices.len(), 4);
    assert_eq!(director.stats().footsteps, 3);
    assert!(voices.iter().all(|v| v.spatial));
    assert_eq!(voices[0].sound, ground.unwrap());
    assert_eq!(voices[3].sound, snow);
    assert!(voices[1].priority > voices[2].priority);
    assert!((voices[1].volume.powi(2) + voices[2].volume.powi(2) - voices[0].volume.powi(2)).abs() < 1e-6);
}
