//! Audio source decoding into interleaved `f32` PCM via Symphonia.
//!
//! Decoding is expected to run on worker threads, never inside the audio callback.
//! Supported containers/codecs: OGG/Vorbis (the format of all GlobalWar `.ogg` sounds)
//! and WAV with PCM / ADPCM codecs.

use std::fs::File;
use std::io::Cursor;
use std::path::Path;

use gwe_audio::{AudioError, DecodedAudio};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;

/// Decodes an audio file (OGG/Vorbis or WAV) into interleaved `f32` samples.
///
/// The container is probed from the content with the file extension as a hint.
pub fn decode_file(path: &Path) -> Result<DecodedAudio, AudioError> {
    let label = path.display().to_string();
    let file = File::open(path).map_err(|e| AudioError::Decode {
        path: label.clone(),
        message: format!("open failed: {e}"),
    })?;
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    decode_source(Box::new(file), &hint, &label)
}

/// Decodes audio from memory. `extension` is an optional container hint (for example
/// `"ogg"` or `"wav"`); `label` is only used in error messages.
pub fn decode_bytes(
    label: &str,
    extension: Option<&str>,
    bytes: Vec<u8>,
) -> Result<DecodedAudio, AudioError> {
    let mut hint = Hint::new();
    if let Some(ext) = extension {
        hint.with_extension(ext);
    }
    decode_source(Box::new(Cursor::new(bytes)), &hint, label)
}

fn decode_source(
    source: Box<dyn MediaSource>,
    hint: &Hint,
    label: &str,
) -> Result<DecodedAudio, AudioError> {
    let _z = gwe_profiler::zone!("audio/decode");
    let decode_error = |message: String| AudioError::Decode {
        path: label.to_owned(),
        message,
    };

    let stream = MediaSourceStream::new(source, Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            hint,
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| decode_error(format!("probe failed: {e}")))?;

    let (track_id, codec_params) = {
        let track = format
            .default_track(TrackType::Audio)
            .ok_or_else(|| decode_error("no audio track".to_owned()))?;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| decode_error("missing audio codec parameters".to_owned()))?
            .clone();
        (track.id, params)
    };

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())
        .map_err(|e| AudioError::UnsupportedFormat(format!("{label}: {e}")))?;

    let mut sample_rate = 0u32;
    let mut channels = 0u16;
    let mut samples: Vec<f32> = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::ResetRequired) => break,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break
            }
            Err(e) => return Err(decode_error(format!("demux failed: {e}"))),
        };
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(buffer) => {
                let spec = buffer.spec();
                let n = buffer.samples_interleaved();
                if n == 0 {
                    continue;
                }
                if sample_rate == 0 {
                    sample_rate = spec.rate();
                    channels = spec.channels().count() as u16;
                }
                let start = samples.len();
                samples.resize(start + n, 0.0);
                buffer.copy_to_slice_interleaved(&mut samples[start..]);
            }
            // Skip corrupt packets, keep whatever decoded so far.
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break
            }
            Err(SymphoniaError::ResetRequired) => break,
            Err(e) => return Err(decode_error(format!("decode failed: {e}"))),
        }
    }

    if sample_rate == 0 || channels == 0 || samples.is_empty() {
        return Err(decode_error("no audio frames decoded".to_owned()));
    }
    Ok(DecodedAudio {
        sample_rate,
        channels,
        samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a minimal 16-bit PCM mono WAV with the given samples to a temp file.
    fn write_test_wav(name: &str, sample_rate: u32, samples: &[i16]) -> std::path::PathBuf {
        let mut data = Vec::new();
        let data_len = (samples.len() * 2) as u32;
        data.extend_from_slice(b"RIFF");
        data.extend_from_slice(&(36 + data_len).to_le_bytes());
        data.extend_from_slice(b"WAVE");
        data.extend_from_slice(b"fmt ");
        data.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
        data.extend_from_slice(&1u16.to_le_bytes()); // PCM format
        data.extend_from_slice(&1u16.to_le_bytes()); // mono
        data.extend_from_slice(&sample_rate.to_le_bytes());
        data.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
        data.extend_from_slice(&2u16.to_le_bytes()); // block align
        data.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        data.extend_from_slice(b"data");
        data.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            data.extend_from_slice(&s.to_le_bytes());
        }
        let path = std::env::temp_dir().join(format!(
            "gwe_audio_test_{}_{}.wav",
            std::process::id(),
            name
        ));
        std::fs::write(&path, &data).expect("write test wav");
        path
    }

    #[test]
    fn decodes_wav_samples_and_spec() {
        // 16 samples of a 480 Hz square-ish wave at 8 kHz: 8 x +16384, 8 x -16384.
        let mut pcm = vec![16384i16; 8];
        pcm.extend(vec![-16384i16; 8]);
        let path = write_test_wav("square", 8_000, &pcm);
        let audio = decode_file(&path).expect("decode wav");
        let _ = std::fs::remove_file(&path);

        assert_eq!(audio.sample_rate, 8_000);
        assert_eq!(audio.channels, 1);
        assert_eq!(audio.frames(), 16);
        // 16384 / 32768 = 0.5
        assert!((audio.samples[0] - 0.5).abs() < 1e-3, "first = {}", audio.samples[0]);
        assert!((audio.samples[8] + 0.5).abs() < 1e-3, "ninth = {}", audio.samples[8]);
        assert!(audio.peak() > 0.49);
    }

    #[test]
    fn decode_bytes_accepts_in_memory_wav() {
        // Build a tiny WAV in memory: 4 samples of silence.
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + 8).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&44_100u32.to_le_bytes());
        wav.extend_from_slice(&(44_100u32 * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&8u32.to_le_bytes());
        wav.extend_from_slice(&[0u8; 8]);

        let audio = decode_bytes("in-memory.wav", Some("wav"), wav).expect("decode in-memory wav");
        assert_eq!(audio.sample_rate, 44_100);
        assert_eq!(audio.channels, 1);
        assert_eq!(audio.frames(), 4);
    }

    #[test]
    fn decode_errors_are_reported() {
        let err = decode_bytes("garbage.ogg", Some("ogg"), b"not audio at all".to_vec())
            .expect_err("garbage must fail");
        assert!(matches!(err, AudioError::Decode { .. }), "unexpected: {err:?}");

        let missing = decode_file(Path::new("definitely_missing_file_xyz.ogg"))
            .expect_err("missing file must fail");
        assert!(matches!(missing, AudioError::Decode { .. }));
    }
}
