//! Integration tests for the cpal adapter: decoding real GlobalWar `.ogg` files,
//! engine start-up (real device or null fallback), playback events and stats.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gwe_audio::{
    AudioEvent, BackendKind, DecodedAudio, ListenerPose, SoundId, VoiceDesc, VoiceId,
};
use gwe_audio_cpal::{decode_file, AudioConfig, CpalAudio};

const GW_ROOT: &str = r"D:\Games\GlobalWarRust";

fn wait_for<F: Fn() -> bool>(timeout: Duration, predicate: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    predicate()
}

/// 440 Hz stereo sine, 16-bit-like amplitude, 48 kHz.
fn sine_audio(seconds: f32) -> Arc<DecodedAudio> {
    let rate = 48_000u32;
    let frames = (rate as f32 * seconds) as usize;
    let mut samples = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let t = i as f32 / rate as f32;
        let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.35;
        samples.push(v);
        samples.push(v);
    }
    Arc::new(DecodedAudio {
        sample_rate: rate,
        channels: 2,
        samples,
    })
}

#[test]
fn decodes_real_globalwar_ogg_files() {
    let dir = Path::new(GW_ROOT).join("gamedata").join("sounds");
    if !dir.is_dir() {
        eprintln!("skipping: `{}` not found", dir.display());
        return;
    }
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("read sounds dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("ogg"))
                .unwrap_or(false)
        })
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no ogg files in {}", dir.display());

    let mut decoded_count = 0usize;
    let mut total_ms = 0.0f64;
    let mut silent_files = 0usize;
    for path in files.iter().take(8) {
        let started = Instant::now();
        let audio = decode_file(path)
            .unwrap_or_else(|e| panic!("failed to decode `{}`: {e}", path.display()));
        let ms = started.elapsed().as_secs_f64() * 1e3;
        total_ms += ms;

        assert!(audio.sample_rate >= 8_000, "rate = {}", audio.sample_rate);
        assert!(
            (1..=2).contains(&audio.channels),
            "channels = {}",
            audio.channels
        );
        assert!(audio.frames() > 100, "frames = {}", audio.frames());
        // The GlobalWar test set contains silent placeholder OGGs: count them, don't fail.
        if audio.peak() <= 0.001 {
            silent_files += 1;
        }
        assert!(
            audio.samples.iter().all(|s| s.is_finite()),
            "non-finite samples in `{}`",
            path.display()
        );
        // Stored samples must stay within the normalised range (allowing slight overshoot).
        assert!(audio.peak() <= 1.5, "peak = {}", audio.peak());
        decoded_count += 1;
        eprintln!(
            "decoded `{}`: {} Hz, {} ch, {} frames ({:.3} s) in {:.2} ms, peak {:.3}",
            path.file_name().unwrap().to_string_lossy(),
            audio.sample_rate,
            audio.channels,
            audio.frames(),
            audio.duration_secs(),
            ms,
            audio.peak()
        );
    }
    eprintln!(
        "decoded {} ogg file(s) ({} silent placeholders) from {} in {:.2} ms total",
        decoded_count,
        silent_files,
        dir.display(),
        total_ms
    );
    assert!(decoded_count > 0);
}

#[test]
fn engine_starts_and_plays_voices() {
    let engine = CpalAudio::start(AudioConfig::default()).expect("engine start");
    let info = engine.device_info().clone();
    eprintln!(
        "engine backend: {:?}, device `{}`, {} Hz, {} ch",
        info.backend, info.name, info.sample_rate, info.channels
    );
    assert!(!info.name.is_empty());
    assert!(info.sample_rate >= 8_000);
    assert!(info.channels >= 1);
    assert_eq!(
        info.backend,
        if engine.is_fallback() {
            BackendKind::Null
        } else {
            BackendKind::Cpal
        }
    );
    assert!(engine.capabilities().spatial);
    assert!(engine.capabilities().resampling);

    let audio = sine_audio(1.0);
    engine.submit_sound(SoundId(1), Arc::clone(&audio)).unwrap();
    engine.set_listener(ListenerPose::default()).unwrap();
    engine.set_master_volume(0.5).unwrap();
    for id in 1..=4u64 {
        engine
            .play(
                VoiceDesc::new(VoiceId(id), SoundId(1))
                    .with_volume(0.25)
                    .with_looping(true)
                    .with_spatial([id as f32, 0.0, 2.0], Default::default()),
            )
            .unwrap();
    }

    // The audio thread must actually run callbacks within a second.
    let ticking = wait_for(Duration::from_secs(2), || engine.stats().callbacks >= 2);
    let snap = engine.stats();
    eprintln!(
        "callbacks: {}, frames: {}, avg {:.1} us, max {:.1} us, overruns: {}",
        snap.callbacks,
        snap.frames,
        snap.avg_us(),
        snap.max_us(),
        snap.overruns
    );
    assert!(ticking, "no audio callbacks observed: {snap:?}");
    assert!(snap.frames > 0);

    // Looping voices must not finish while playing.
    assert!(engine.poll_event().is_none());

    engine.stop_all().unwrap();
    let stopped = wait_for(Duration::from_secs(2), || {
        let mut finished = 0;
        while let Some(event) = engine.poll_event() {
            if matches!(event, AudioEvent::VoiceFinished { .. }) {
                finished += 1;
            }
        }
        finished >= 4
    });
    assert!(stopped, "stop_all did not report finished voices");

    // Stats must have advanced after stop.
    assert!(engine.stats().callbacks >= snap.callbacks);
    engine.shutdown();
    // Idempotent shutdown.
    engine.shutdown();
}

#[test]
fn unknown_sound_is_rejected() {
    let engine = CpalAudio::start(AudioConfig {
        force_null: true,
        ..AudioConfig::default()
    })
    .expect("null engine start");
    engine
        .play(VoiceDesc::new(VoiceId(42), SoundId(999)))
        .expect("queue play");
    let rejected = wait_for(Duration::from_secs(2), || {
        matches!(
            engine.poll_event(),
            Some(AudioEvent::VoiceRejected { voice: VoiceId(42) })
        )
    });
    assert!(rejected, "no VoiceRejected event");
    engine.shutdown();
}

#[test]
fn nonexistent_device_falls_back_to_null() {
    let engine = CpalAudio::start(AudioConfig {
        device_name: Some("there_is_no_such_audio_device_xyz".to_owned()),
        ..AudioConfig::default()
    })
    .expect("start must not fail on missing device");
    assert!(engine.is_fallback(), "expected null fallback");
    assert_eq!(engine.device_info().backend, BackendKind::Null);
    assert_eq!(engine.device_info().name, "null");
    assert_eq!(engine.device_info().sample_rate, 48_000);
    assert_eq!(engine.device_info().channels, 2);

    engine
        .submit_sound(SoundId(1), sine_audio(0.05))
        .expect("submit sound");
    engine
        .play(VoiceDesc::new(VoiceId(1), SoundId(1)))
        .expect("play");
    let finished = wait_for(Duration::from_secs(2), || {
        matches!(
            engine.poll_event(),
            Some(AudioEvent::VoiceFinished { voice: VoiceId(1) })
        )
    });
    assert!(finished, "voice did not finish on the null fallback");
    let snap = engine.stats();
    eprintln!("null fallback stats: {snap:?}");
    assert!(snap.callbacks >= 1);
    engine.shutdown();
}

#[test]
fn forced_null_backend_pipeline() {
    let engine = CpalAudio::start(AudioConfig {
        force_null: true,
        max_voices: 4,
        master_volume: 1.0,
        device_name: None,
    })
    .expect("null engine start");
    assert!(engine.is_fallback());
    let audio = sine_audio(0.5);
    engine.submit_sound(SoundId(7), Arc::clone(&audio)).unwrap();
    // 5 looping voices with increasing priorities into 4 slots: the 5th (highest
    // priority) steals the lowest-priority active voice (id 1).
    for id in 1..=5u64 {
        engine
            .play(
                VoiceDesc::new(VoiceId(id), SoundId(7))
                    .with_looping(true)
                    .with_volume(0.1)
                    .with_priority(id as i32),
            )
            .unwrap();
    }
    let stolen = wait_for(Duration::from_secs(2), || {
        matches!(
            engine.poll_event(),
            Some(AudioEvent::VoiceFinished { voice: VoiceId(1) })
        )
    });
    assert!(stolen, "lowest-priority voice should be stolen");

    // A voice ranked below every active one must be rejected.
    engine
        .play(
            VoiceDesc::new(VoiceId(6), SoundId(7))
                .with_looping(true)
                .with_priority(-10),
        )
        .unwrap();
    let rejected = wait_for(Duration::from_secs(2), || {
        matches!(
            engine.poll_event(),
            Some(AudioEvent::VoiceRejected { voice: VoiceId(6) })
        )
    });
    assert!(rejected, "lowest-priority voice should be rejected");
    // Wait for a few null ticks: each 10 ms tick renders 480 frames at 48 kHz.
    let rendered = wait_for(Duration::from_secs(2), || engine.stats().callbacks >= 4);
    let snap = engine.stats();
    assert!(rendered, "not enough null callbacks: {snap:?}");
    assert!(snap.avg_us() < 10_000.0, "callback too slow: {snap:?}");
    assert!(
        snap.frames >= 480 * 4,
        "too few frames rendered: {snap:?}"
    );
    engine.shutdown();
}
