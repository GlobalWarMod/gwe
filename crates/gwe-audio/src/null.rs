//! Device-less engine: renders the same mixer on its own thread paced by a wall clock
//! and discards the output. Used as a fallback when no audio device is available and
//! as a test double for the real-time queue/mixer pipeline.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::bank::VoiceBank;
use crate::engine::AudioEngine;
use crate::mixer::MixerConfig;
use crate::stats::{CallbackStats, CallbackStatsSnapshot};
use crate::types::{
    AudioCommand, AudioError, AudioEvent, BackendKind, Capabilities, DecodedAudio, DeviceInfo,
    SoundId,
};

/// Configuration of the null engine.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NullConfig {
    /// Virtual output sample rate in Hz.
    pub sample_rate: u32,
    /// Virtual output channel count.
    pub channels: u16,
    /// Maximum number of simultaneously active voices.
    pub max_voices: usize,
    /// Initial master volume.
    pub master_volume: f32,
    /// Wall-clock interval between render ticks; the quantum is derived from it.
    pub tick_interval: Duration,
}

impl Default for NullConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            max_voices: 32,
            master_volume: 1.0,
            tick_interval: Duration::from_millis(10),
        }
    }
}

/// Real-time-paced device-less audio engine.
///
/// Spawns a thread named `gwe-audio-null` that every `tick_interval` drains queued
/// commands, renders a fixed quantum into a scratch buffer (discarded) and records
/// callback statistics. Behaviour from the caller's point of view matches a real
/// output device: the same command queue, the same mixer, the same events.
pub struct NullAudioEngine {
    info: DeviceInfo,
    caps: Capabilities,
    tx: Sender<AudioCommand>,
    events: Mutex<Receiver<AudioEvent>>,
    stats: Arc<CallbackStats>,
    shutdown: Arc<AtomicBool>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl NullAudioEngine {
    /// Starts the null engine thread.
    pub fn start(config: NullConfig) -> Result<Self, AudioError> {
        if config.sample_rate == 0 {
            return Err(AudioError::DeviceUnavailable(
                "null engine sample rate must be > 0".to_owned(),
            ));
        }
        let channels = config.channels.max(1);
        let interval = if config.tick_interval.is_zero() {
            Duration::from_millis(10)
        } else {
            config.tick_interval
        };
        let quantum_frames = ((config.sample_rate as f64 * interval.as_secs_f64()).round() as usize)
            .max(1);
        let buffer_duration = Duration::from_secs_f64(
            quantum_frames as f64 / config.sample_rate as f64,
        );

        let mixer_config = MixerConfig {
            sample_rate: config.sample_rate,
            channels,
            max_voices: config.max_voices,
            master_volume: config.master_volume,
        };
        let (tx, cmd_rx) = mpsc::channel::<AudioCommand>();
        let (ev_tx, ev_rx) = mpsc::channel::<AudioEvent>();
        let stats = Arc::new(CallbackStats::new());
        let shutdown = Arc::new(AtomicBool::new(false));

        let stats_thread = Arc::clone(&stats);
        let shutdown_thread = Arc::clone(&shutdown);
        let join = thread::Builder::new()
            .name("gwe-audio-null".to_owned())
            .spawn(move || {
                let mut bank = VoiceBank::new(mixer_config);
                let mut scratch = vec![0.0f32; quantum_frames * channels as usize];
                let mut next_tick = Instant::now();
                loop {
                    let work = gwe_profiler::tracy_zone!("worker/audio/null");
                    let started = Instant::now();
                    while let Ok(command) = cmd_rx.try_recv() {
                        bank.apply(command);
                    }
                    bank.render(&mut scratch);
                    while let Some(event) = bank.pop_event() {
                        let _ = ev_tx.send(event);
                    }
                    stats_thread.record(quantum_frames, started.elapsed(), buffer_duration);
                    drop(work);
                    if shutdown_thread.load(Ordering::Relaxed) {
                        break;
                    }
                    next_tick += interval;
                    let now = Instant::now();
                    if next_tick > now {
                        thread::sleep(next_tick - now);
                    } else {
                        // Fell behind: resynchronize instead of accumulating debt.
                        next_tick = now;
                    }
                }
            })
            .map_err(|e| AudioError::Stream(format!("failed to spawn null audio thread: {e}")))?;

        let info = DeviceInfo {
            name: "null".to_owned(),
            sample_rate: config.sample_rate,
            channels,
            backend: BackendKind::Null,
        };
        let caps = Capabilities {
            max_voices: config.max_voices,
            spatial: true,
            resampling: true,
        };
        Ok(Self {
            info,
            caps,
            tx,
            events: Mutex::new(ev_rx),
            stats,
            shutdown,
            join: Mutex::new(Some(join)),
        })
    }
}

impl AudioEngine for NullAudioEngine {
    fn device_info(&self) -> &DeviceInfo {
        &self.info
    }

    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    fn submit_sound(&self, sound: SoundId, audio: Arc<DecodedAudio>) -> Result<(), AudioError> {
        self.send_command(AudioCommand::RegisterSound { sound, audio })
    }

    fn unregister_sound(&self, sound: SoundId) -> Result<(), AudioError> {
        self.send_command(AudioCommand::UnregisterSound { sound })
    }

    fn send_command(&self, command: AudioCommand) -> Result<(), AudioError> {
        if self.shutdown.load(Ordering::Relaxed) {
            return Err(AudioError::Shutdown);
        }
        self.tx.send(command).map_err(|_| AudioError::Shutdown)
    }

    fn poll_event(&self) -> Option<AudioEvent> {
        let events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        events.try_recv().ok()
    }

    fn stats(&self) -> CallbackStatsSnapshot {
        self.stats.snapshot()
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let handle = {
            let mut join = self.join.lock().unwrap_or_else(|e| e.into_inner());
            join.take()
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl Drop for NullAudioEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AudioEvent, ListenerPose, VoiceDesc, VoiceId};
    use std::f32::consts::FRAC_1_SQRT_2;

    fn frame_audio(frames: usize) -> Arc<DecodedAudio> {
        Arc::new(DecodedAudio {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.5; frames],
        })
    }

    fn wait_for<F: Fn() -> bool>(timeout: Duration, predicate: F) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        predicate()
    }

    #[test]
    fn null_engine_starts_and_reports_device_info() {
        let engine = NullAudioEngine::start(NullConfig {
            tick_interval: Duration::from_millis(2),
            ..NullConfig::default()
        })
        .expect("null engine starts");
        let info = engine.device_info();
        assert_eq!(info.backend, BackendKind::Null);
        assert_eq!(info.name, "null");
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.channels, 2);
        assert_eq!(engine.capabilities().max_voices, 32);
        assert!(engine.capabilities().spatial);

        // The thread actually ticks in real time.
        let ok = wait_for(Duration::from_secs(2), || engine.stats().callbacks >= 3);
        assert!(ok, "stats: {:?}", engine.stats());
        let snap = engine.stats();
        // 48000 Hz * 2 ms = 96 frames per tick; frames is always a multiple of it.
        assert_eq!(snap.frames % 96, 0);
        engine.shutdown();
        // Idempotent shutdown + commands rejected afterwards.
        engine.shutdown();
        assert!(matches!(
            engine.play_voice(VoiceDesc::new(VoiceId(1), SoundId(1))),
            Err(AudioError::Shutdown)
        ));
    }

    #[test]
    fn null_engine_plays_and_finishes_sound() {
        let engine = NullAudioEngine::start(NullConfig {
            tick_interval: Duration::from_millis(2),
            ..NullConfig::default()
        })
        .expect("null engine starts");

        // ~10 ms sound at 48 kHz = 480 frames -> finishes after a few ticks.
        engine
            .submit_sound(SoundId(1), frame_audio(480))
            .expect("submit sound");
        engine
            .play_voice(VoiceDesc::new(VoiceId(7), SoundId(1)))
            .expect("play voice");

        let finished = wait_for(Duration::from_secs(2), || {
            matches!(
                engine.poll_event(),
                Some(AudioEvent::VoiceFinished { voice: VoiceId(7) })
            )
        });
        assert!(finished, "voice finish event not received");
        engine.shutdown();
    }

    #[test]
    fn null_engine_reports_rejection_for_unknown_sound() {
        let engine = NullAudioEngine::start(NullConfig {
            tick_interval: Duration::from_millis(2),
            ..NullConfig::default()
        })
        .expect("null engine starts");
        engine
            .play_voice(VoiceDesc::new(VoiceId(3), SoundId(404)))
            .expect("command queued");
        let rejected = wait_for(Duration::from_secs(2), || {
            matches!(
                engine.poll_event(),
                Some(AudioEvent::VoiceRejected { voice: VoiceId(3) })
            )
        });
        assert!(rejected, "voice reject event not received");
        engine.shutdown();
    }

    #[test]
    fn null_engine_callbacks_stay_within_budget() {
        let engine = NullAudioEngine::start(NullConfig {
            tick_interval: Duration::from_millis(5),
            ..NullConfig::default()
        })
        .expect("null engine starts");
        let audio = frame_audio(48_000);
        for id in 0..8u64 {
            engine.submit_sound(SoundId(id), Arc::clone(&audio)).unwrap();
            engine
                .play_voice(
                    VoiceDesc::new(VoiceId(id + 1), SoundId(id))
                        .with_looping(true)
                        .with_volume(0.2),
                )
                .unwrap();
        }
        let ok = wait_for(Duration::from_secs(2), || engine.stats().callbacks >= 20);
        assert!(ok, "stats: {:?}", engine.stats());
        let snap = engine.stats();
        // 8 voices over 5 ms quantum must render far below the 5 ms budget.
        assert!(
            snap.avg_us() < 5000.0,
            "avg callback too slow: {:?}",
            snap
        );
        engine.shutdown();
    }

    #[test]
    fn invalid_config_is_rejected() {
        let err = NullAudioEngine::start(NullConfig {
            sample_rate: 0,
            ..NullConfig::default()
        });
        assert!(matches!(err, Err(AudioError::DeviceUnavailable(_))));
    }

    #[test]
    fn default_volume_constant_in_null_mixer() {
        // Sanity check of the expected gain applied through the null pipeline:
        // the mixer is covered in depth by its own unit tests.
        let mut bank = VoiceBank::new(MixerConfig {
            sample_rate: 48_000,
            channels: 2,
            max_voices: 4,
            master_volume: 1.0,
        });
        bank.apply(AudioCommand::RegisterSound {
            sound: SoundId(1),
            audio: frame_audio(8),
        });
        bank.apply(AudioCommand::PlayVoice(VoiceDesc::new(
            VoiceId(1),
            SoundId(1),
        )));
        let mut out = vec![0.0f32; 8 * 2];
        bank.render(&mut out);
        assert!((out[0] - 0.5 * FRAC_1_SQRT_2).abs() < 1e-5);
        let _ = ListenerPose::default();
    }
}
