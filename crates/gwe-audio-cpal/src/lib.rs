//! `gwe-audio-cpal` — the GWE audio adapter: `cpal` output stream + `symphonia` decoding.
//!
//! * [`CpalAudio`] opens the default output device (or a device matching a name) and
//!   runs the [`gwe_audio::Mixer`] inside the `cpal` data callback. When no device or
//!   stream is available it transparently falls back to [`gwe_audio::NullAudioEngine`]
//!   so that the game never crashes on a machine without audio.
//! * [`decode_file`] / [`decode_bytes`] decode OGG/Vorbis and WAV sources into
//!   [`gwe_audio::DecodedAudio`]; call them from worker threads, never from the audio
//!   callback.
//!
//! The example binary `audio_demo` decodes real GlobalWar `.ogg` sounds and plays
//! them through the engine, reporting device info, decode timings and callback stats.

pub mod decode;
mod engine;

pub use decode::{decode_bytes, decode_file};
pub use engine::{AudioConfig, CpalAudio};
