//! `gwe-audio` — the device-independent audio contract of GWE.
//!
//! This crate defines the boundary between the game world and an audio adapter.
//! It contains no platform audio I/O and no decoder dependencies:
//!
//! * data types: [`SoundId`], [`VoiceId`], [`VoiceDesc`] (POD command payload), [`ListenerPose`],
//!   [`DecodedAudio`] (interleaved `f32` PCM), [`DeviceInfo`], [`Capabilities`], [`AudioError`];
//! * [`AudioCommand`] / [`AudioEvent`] — what game threads send to the audio thread and back;
//! * [`AudioEngine`] — the trait implemented by audio adapters (see `gwe-audio-cpal`);
//! * [`Mixer`] — a pure-logic real-time mixer: voice management, priorities and voice
//!   stealing, simple 3D attenuation/pan, linear resampling, soft limiter. It is unit-testable
//!   without any audio device;
//! * [`VoiceBank`] — [`Mixer`] plus the bank of registered decoded sounds; adapters drive it
//!   from their audio thread;
//! * [`NullAudioEngine`] — a real-time-paced device-less engine used as a fallback when no
//!   output device is available (and in tests);
//! * [`CallbackStats`] — lock-free counters of audio callback timings and overruns.
//!
//! # Threading model
//!
//! The audio callback (or the null engine thread) exclusively owns the [`VoiceBank`].
//! Game threads only push [`AudioCommand`] values into an unbounded queue and read
//! [`AudioEvent`] values back — they never touch the mixer and never block the audio thread.
//! Decoding happens on worker threads outside of this crate; ready [`DecodedAudio`] buffers
//! are handed to the engine via [`AudioEngine::submit_sound`].

mod bank;
mod engine;
mod mixer;
mod null;
mod stats;
mod types;

pub mod registry;
pub use registry::{
    audio_source_value, reverb_zone_value, subtitle_value, voice_limit_value, AudioRegistries,
    AudioRegistryCounts, AudioSourceDef, ReverbZoneDef, SubtitleDef, VoiceLimitDef,
    BUILTIN_PROVIDER,
};
pub use bank::VoiceBank;
pub use engine::AudioEngine;
pub use mixer::{soft_limit, Mixer, MixerConfig};
pub use null::{NullAudioEngine, NullConfig};
pub use stats::{CallbackStats, CallbackStatsSnapshot};
pub use types::{
    Attenuation, AudioCommand, AudioError, AudioEvent, BackendKind, Capabilities, DecodedAudio,
    DeviceInfo, ListenerPose, SoundId, VoiceDesc, VoiceId, VoiceIdGen,
};
