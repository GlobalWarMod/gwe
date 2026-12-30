//! `gwe-sound` — the game-level sound layer of GWE.
//!
//! It sits on top of the [`gwe_audio`] contract using only its public
//! [`AudioEngine`](gwe_audio::AudioEngine) trait, so it is testable with a mock
//! engine and needs no audio device:
//!
//! * [`SoundBank`] — logical sound names mapped to files (`.ogg`/`.wav`),
//!   decoded once into shared [`DecodedAudio`](gwe_audio::DecodedAudio) buffers
//!   with a path cache, file-size and total-memory limits; failures are
//!   collected as warnings instead of aborting;
//! * [`SoundDirector`] — high-level game events: footsteps driven by the player
//!   speed, NPC shots, looping ambient and UI one-shots. It owns the listener
//!   pose (camera of the player), voice priorities (steps/shots outrank
//!   ambient), the voice budget with stealing of quiet/old voices and event
//!   polling (`VoiceFinished` / `VoiceRejected`) that frees voice slots.

mod bank;
mod director;
pub mod registry;
pub mod synth;

pub use registry::{
    bank_entry_value, MusicStateDef, SoundEntry, SoundRegistries, SoundRule,
};

pub use bank::{BankConfig, SoundBank, SoundBankStats};
pub use director::{
    DirectorConfig, PlayerState, PositionalShot, SimSnapshot, SoundDirector, SoundStats, StepMix,
    VoiceKind, VoiceStats, DEFAULT_NPC_SHOT_VOICES, DEFAULT_NPC_STEP_VOICES,
    PRIORITY_AMBIENT, PRIORITY_PLAYER_SHOT, PRIORITY_SHOT, PRIORITY_STEP, PRIORITY_UI,
};
