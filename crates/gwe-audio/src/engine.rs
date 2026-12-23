//! The [`AudioEngine`] trait implemented by audio adapters.

use std::sync::Arc;

use crate::stats::CallbackStatsSnapshot;
use crate::types::{
    AudioCommand, AudioError, AudioEvent, Capabilities, DecodedAudio, DeviceInfo, ListenerPose,
    SoundId, VoiceDesc, VoiceId,
};

/// Device-independent audio engine interface.
///
/// All methods take `&self` so the handle can be shared between game threads; the
/// implementation is responsible for sending commands to its audio thread without
/// ever blocking that thread. Commands are queued and applied in order on the audio
/// thread, so a [`submit_sound`](Self::submit_sound) followed by
/// [`play_voice`](Self::play_voice) for that sound is always observed in that order.
pub trait AudioEngine: Send + Sync {
    /// Information about the actual output device (or the null fallback).
    fn device_info(&self) -> &DeviceInfo;

    /// Feature set of the running backend.
    fn capabilities(&self) -> &Capabilities;

    /// Hands decoded PCM to the engine under `sound`.
    ///
    /// Cheap: the buffer is shared, not copied. Re-registering an id replaces the
    /// buffer for future voices; already playing voices keep their reference.
    fn submit_sound(&self, sound: SoundId, audio: Arc<DecodedAudio>) -> Result<(), AudioError>;

    /// Forgets a registered sound (playing voices are not affected).
    fn unregister_sound(&self, sound: SoundId) -> Result<(), AudioError>;

    /// Enqueues an arbitrary command for the audio thread. Never blocks.
    fn send_command(&self, command: AudioCommand) -> Result<(), AudioError>;

    /// Returns the next pending event, if any. Never blocks.
    fn poll_event(&self) -> Option<AudioEvent>;

    /// Snapshot of the audio callback timing counters.
    fn stats(&self) -> CallbackStatsSnapshot;

    /// Stops the audio thread and releases the device. Idempotent.
    fn shutdown(&self);

    /// Convenience wrapper: starts a voice ([`AudioCommand::PlayVoice`]).
    fn play_voice(&self, desc: VoiceDesc) -> Result<(), AudioError> {
        self.send_command(AudioCommand::PlayVoice(desc))
    }

    /// Convenience wrapper: stops a single voice ([`AudioCommand::StopVoice`]).
    fn stop_voice(&self, voice: VoiceId) -> Result<(), AudioError> {
        self.send_command(AudioCommand::StopVoice(voice))
    }

    /// Convenience wrapper: stops all voices ([`AudioCommand::StopAll`]).
    fn stop_all(&self) -> Result<(), AudioError> {
        self.send_command(AudioCommand::StopAll)
    }

    /// Convenience wrapper: moves the listener ([`AudioCommand::SetListener`]).
    fn set_listener(&self, pose: ListenerPose) -> Result<(), AudioError> {
        self.send_command(AudioCommand::SetListener(pose))
    }

    /// Convenience wrapper: sets the master volume ([`AudioCommand::SetMasterVolume`]).
    fn set_master_volume(&self, volume: f32) -> Result<(), AudioError> {
        self.send_command(AudioCommand::SetMasterVolume(volume))
    }
}
