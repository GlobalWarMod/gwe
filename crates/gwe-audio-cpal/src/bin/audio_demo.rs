//! Spike S7 demo: decodes real GlobalWar OGG sounds with Symphonia, plays them through
//! [`gwe_audio_cpal::CpalAudio`] and reports device info, decode timings and audio
//! callback statistics.
//!
//! ```text
//! cargo run -p gwe-audio-cpal --bin audio_demo -- --root D:\Games\GlobalWarRust --seconds 2 --voices 16
//! ```
//!
//! Options:
//! * `--root <path>`    — game root containing `gamedata/sounds/*.ogg`
//!                        (default: `D:\Games\GlobalWarRust`);
//! * `--seconds <secs>` — playback duration (default: 2.0);
//! * `--voices <n>`     — number of sounds/voices (default: 16);
//! * `--null`           — force the device-less null backend;
//! * `--device <name>`  — pick an output device by name substring.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gwe_audio::{Attenuation, BackendKind, ListenerPose, SoundId, VoiceDesc, VoiceIdGen};
use gwe_audio_cpal::{decode_file, AudioConfig, CpalAudio};

struct Args {
    root: PathBuf,
    seconds: f32,
    voices: usize,
    force_null: bool,
    device: Option<String>,
    tone: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        root: PathBuf::from(r"D:\Games\GlobalWarRust"),
        seconds: 2.0,
        voices: 16,
        force_null: false,
        tone: false,
        device: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--root" => {
                args.root = PathBuf::from(it.next().ok_or("--root needs a path")?);
            }
            "--seconds" => {
                let v = it.next().ok_or("--seconds needs a value")?;
                args.seconds = v.parse().map_err(|_| format!("bad --seconds: {v}"))?;
            }
            "--voices" => {
                let v = it.next().ok_or("--voices needs a value")?;
                args.voices = v.parse().map_err(|_| format!("bad --voices: {v}"))?;
            }
            "--null" => args.force_null = true,
            "--tone" => args.tone = true,
            "--device" => args.device = Some(it.next().ok_or("--device needs a name")?),
            "--help" | "-h" => {
                println!(
                    "usage: audio_demo [--root PATH] [--seconds SECS] [--voices N] [--null] [--tone] [--device NAME]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if args.seconds <= 0.0 {
        return Err("--seconds must be > 0".to_owned());
    }
    if args.voices == 0 {
        return Err("--voices must be > 0".to_owned());
    }
    Ok(args)
}

/// Finds `gamedata/sounds/*.ogg` under `root`, smallest files first.
fn find_ogg_files(root: &Path, limit: usize) -> Result<Vec<PathBuf>, String> {
    let dir = root.join("gamedata").join("sounds");
    let entries = std::fs::read_dir(&dir)
        .map_err(|e| format!("cannot read `{}`: {e}", dir.display()))?;
    let mut files: Vec<(u64, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("ogg"))
            .unwrap_or(false)
        {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            files.push((size, path));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    files.truncate(limit);
    if files.is_empty() {
        return Err(format!("no .ogg files in `{}`", dir.display()));
    }
    Ok(files.into_iter().map(|(_, p)| p).collect())
}

/// 440 Hz stereo sine, 1 second at 48 kHz — an audible reference voice for `--tone`.
fn generated_tone() -> gwe_audio::DecodedAudio {
    let rate = 48_000u32;
    let frames = rate as usize;
    let mut samples = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let t = i as f32 / rate as f32;
        let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.35;
        samples.push(v);
        samples.push(v);
    }
    gwe_audio::DecodedAudio {
        sample_rate: rate,
        channels: 2,
        samples,
    }
}

fn main() -> ExitCode {
    // Default filter: our own info logs only; set RUST_LOG to see decoder internals.
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("error,gwe_audio=info,gwe_audio_cpal=info"),
    )
    .init();
    let args = match parse_args() {
        Ok(args) => args,
        Err(err) => {
            eprintln!("audio_demo: {err}");
            return ExitCode::FAILURE;
        }
    };

    let files = match find_ogg_files(&args.root, args.voices) {
        Ok(files) => files,
        Err(err) => {
            eprintln!("audio_demo: {err}");
            return ExitCode::FAILURE;
        }
    };
    println!("[demo] root: {}", args.root.display());
    println!(
        "[demo] found {} ogg file(s) to decode (voices requested: {})",
        files.len(),
        args.voices
    );

    // --- Decode on the calling thread (in the engine this runs on decoder workers). ---
    let decode_started = Instant::now();
    let mut decoded: Vec<(String, Arc<gwe_audio::DecodedAudio>, u64)> = Vec::new();
    let mut total_bytes = 0u64;
    let mut total_frames = 0usize;
    let mut total_decode = Duration::ZERO;
    for path in &files {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let started = Instant::now();
        match decode_file(path) {
            Ok(audio) => {
                let elapsed = started.elapsed();
                total_decode += elapsed;
                total_bytes += size;
                total_frames += audio.frames();
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                println!(
                    "[decode] {:<32} {:>6} B  {:>7.2} ms  {:>5} Hz  {} ch  {:>7} frames  {:>6.3} s  peak {:.3}",
                    name,
                    size,
                    elapsed.as_secs_f64() * 1e3,
                    audio.sample_rate,
                    audio.channels,
                    audio.frames(),
                    audio.duration_secs(),
                    audio.peak()
                );
                decoded.push((name, Arc::new(audio), size));
            }
            Err(err) => {
                eprintln!("[decode] {} failed: {err}", path.display());
            }
        }
    }
    if decoded.is_empty() {
        eprintln!("audio_demo: nothing decoded");
        return ExitCode::FAILURE;
    }
    let decode_wall = decode_started.elapsed();
    let decoded_bytes = total_frames as u64 * 2 * 4; // stereo f32 size for reference
    println!(
        "[decode] {} file(s), {} bytes input -> {} frames; sum of decode time {:.2} ms ({:.2} ms/file), wall {:.2} ms; {:.2} MB/s input, {:.2} MB/s decoded f32",
        decoded.len(),
        total_bytes,
        total_frames,
        total_decode.as_secs_f64() * 1e3,
        total_decode.as_secs_f64() * 1e3 / decoded.len() as f64,
        decode_wall.as_secs_f64() * 1e3,
        total_bytes as f64 / 1_048_576.0 / total_decode.as_secs_f64().max(1e-9),
        decoded_bytes as f64 / 1_048_576.0 / total_decode.as_secs_f64().max(1e-9),
    );

    // Optional audible reference: the GlobalWar placeholder OGGs in the test data are
    // silent, so `--tone` adds a generated 440 Hz sine voice to hear the mixer.
    if args.tone {
        decoded.push((
            "(generated 440 Hz sine)".to_owned(),
            Arc::new(generated_tone()),
            0,
        ));
        println!("[decode] --tone: added generated 440 Hz stereo sine (1.0 s) as an extra sound");
    }

    // --- Start the engine (real output device, or null fallback). ---
    let config = AudioConfig {
        max_voices: args.voices.max(4).max(decoded.len()),
        master_volume: 1.0,
        force_null: args.force_null,
        device_name: args.device.clone(),
    };
    let engine = match CpalAudio::start(config) {
        Ok(engine) => engine,
        Err(err) => {
            eprintln!("audio_demo: failed to start audio engine: {err}");
            return ExitCode::FAILURE;
        }
    };
    let info = engine.device_info();
    if info.backend == BackendKind::Cpal {
        println!(
            "[audio] backend: cpal, device `{}`, {} Hz, {} ch, max voices {}",
            info.name,
            info.sample_rate,
            info.channels,
            engine.capabilities().max_voices
        );
    } else {
        println!(
            "[audio] backend: null (fallback/forced), {} Hz, {} ch, max voices {}",
            info.sample_rate,
            info.channels,
            engine.capabilities().max_voices
        );
    }

    // --- Register sounds and start voices. ---
    for (index, (_, audio, _)) in decoded.iter().enumerate() {
        if let Err(err) = engine.submit_sound(SoundId(index as u64), Arc::clone(audio)) {
            eprintln!("[audio] submit_sound failed: {err}");
            return ExitCode::FAILURE;
        }
    }
    engine
        .set_listener(ListenerPose {
            position: [0.0, 0.0, 0.0],
            forward: [0.0, 0.0, 1.0],
        })
        .ok();
    engine.set_master_volume(0.8).ok();

    let voices = VoiceIdGen::new();
    let count = decoded.len();
    let attenuation = Attenuation {
        min_distance: 1.0,
        max_distance: 24.0,
        rolloff: 1.0,
    };
    for index in 0..count {
        let angle = index as f32 * std::f32::consts::TAU / count as f32;
        let radius = 3.0 + (index % 5) as f32 * 2.0;
        let position = [angle.cos() * radius, 0.0, angle.sin() * radius];
        let desc = VoiceDesc::new(voices.next(), SoundId(index as u64))
            .with_volume(0.6)
            .with_looping(true)
            .with_priority(index as i32)
            .with_spatial(position, attenuation);
        if let Err(err) = engine.play(desc) {
            eprintln!("[audio] play failed: {err}");
            return ExitCode::FAILURE;
        }
    }
    println!(
        "[audio] started {} looping spatial voices; playing for {:.2} s",
        count, args.seconds
    );

    // --- Spin the listener and drain events until the deadline. ---
    let deadline = Instant::now() + Duration::from_secs_f32(args.seconds);
    let mut angle = 0.0f32;
    let mut events = 0usize;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        angle += 0.25;
        engine
            .set_listener(ListenerPose {
                position: [0.0, 0.0, 0.0],
                forward: [angle.sin(), 0.0, angle.cos()],
            })
            .ok();
        while let Some(event) = engine.poll_event() {
            events += 1;
            log::debug!("event: {event:?}");
        }
    }

    let before_stop = engine.stats();
    engine.stop_all().ok();
    std::thread::sleep(Duration::from_millis(120));
    while engine.poll_event().is_some() {
        events += 1;
    }
    let after_stop = engine.stats();

    let rendered_frames = after_stop.frames;
    let elapsed_audio = rendered_frames as f64 / info.sample_rate.max(1) as f64;
    println!(
        "[audio] callbacks: {} ({} after stop_all), rendered {} frames = {:.3} s of audio",
        after_stop.callbacks, after_stop.callbacks - before_stop.callbacks, rendered_frames, elapsed_audio
    );
    println!(
        "[audio] callback time: avg {:.1} us, max {:.1} us, overruns {} (of {} callbacks), events {}",
        after_stop.avg_us(),
        after_stop.max_us(),
        after_stop.overruns,
        after_stop.callbacks,
        events
    );

    engine.shutdown();
    ExitCode::SUCCESS
}
