//! Core data types shared by the audio contract and its adapters.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Stable logical identifier of a decoded sound (a game sound asset).
///
/// Sounds are registered in the engine with [`AudioEngine::submit_sound`](crate::AudioEngine::submit_sound)
/// and referenced by [`VoiceDesc::sound`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SoundId(pub u64);

/// Identifier of a playing voice.
///
/// Allocated on the game side (see [`VoiceIdGen`]) and carried by
/// [`VoiceDesc::voice`], so that voice lifetime can be tracked without waiting
/// for the audio thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VoiceId(pub u64);

/// Monotonic generator of [`VoiceId`] values.
///
/// The first produced id is `1`; `VoiceId(0)` is never handed out.
#[derive(Debug, Default)]
pub struct VoiceIdGen {
    next: AtomicU64,
}

impl VoiceIdGen {
    /// Creates a generator that starts at id `1`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the next unique voice id. Lock-free and safe to call from any thread.
    pub fn next(&self) -> VoiceId {
        VoiceId(self.next.fetch_add(1, Ordering::Relaxed) + 1)
    }
}

/// Decoded PCM audio, interleaved `f32` samples in `[-1.0, 1.0]`.
///
/// Layout: `[ch0, ch1, ..., chN-1]` per frame, where `N = channels`.
/// Produced by decoders on worker threads and handed to the audio engine.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DecodedAudio {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Number of interleaved channels (1 = mono, 2 = stereo).
    pub channels: u16,
    /// Interleaved samples.
    pub samples: Vec<f32>,
}

impl DecodedAudio {
    /// Number of audio frames (one frame = `channels` samples).
    pub fn frames(&self) -> usize {
        if self.channels == 0 {
            0
        } else {
            self.samples.len() / self.channels as usize
        }
    }

    /// Playback duration in seconds (0 for an empty or invalid buffer).
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 {
            0.0
        } else {
            self.frames() as f64 / self.sample_rate as f64
        }
    }

    /// Largest absolute sample value; `0.0` for an empty buffer.
    pub fn peak(&self) -> f32 {
        self.samples.iter().fold(0.0f32, |acc, s| acc.max(s.abs()))
    }

    /// True when the buffer contains no frames.
    pub fn is_empty(&self) -> bool {
        self.frames() == 0
    }
}

/// Distance attenuation model of a spatial voice.
///
/// Gain is `1.0` at `distance <= min_distance`, falls linearly with exponent `rolloff`
/// to reach `0.0` at `distance >= max_distance`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Attenuation {
    /// Distance (in world units) within which the voice keeps full gain.
    pub min_distance: f32,
    /// Distance at which the voice becomes inaudible.
    pub max_distance: f32,
    /// Falloff exponent applied to the linear distance curve (`1.0` = linear).
    pub rolloff: f32,
}

impl Default for Attenuation {
    fn default() -> Self {
        Self {
            min_distance: 1.0,
            max_distance: 100.0,
            rolloff: 1.0,
        }
    }
}

/// Parameters of a single playing voice (POD payload of [`AudioCommand::PlayVoice`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoiceDesc {
    /// Voice id allocated by the caller; echoed in [`AudioEvent`]s.
    pub voice: VoiceId,
    /// Logical sound id previously registered with the engine.
    pub sound: SoundId,
    /// Linear volume multiplier (`1.0` = source level).
    pub volume: f32,
    /// Manual stereo pan in `[-1.0, 1.0]` (`-1` = left, `1` = right).
    /// Used for non-spatial voices; spatial voices derive pan from geometry.
    pub pan: f32,
    /// Loop the sound until stopped.
    pub looping: bool,
    /// World-space position for spatial voices.
    pub position: [f32; 3],
    /// When true the voice is attenuated and panned relative to the listener.
    pub spatial: bool,
    /// Distance attenuation parameters (only for spatial voices).
    pub attenuation: Attenuation,
    /// Priority: when voices exceed the engine limit, the voice with the lowest
    /// priority is stolen. On equal priority the oldest voice is the victim.
    pub priority: i32,
    /// Keep this voice clear during blast muffling (UI, communication, detonation).
    pub bypass_muffle: bool,
}

impl VoiceDesc {
    /// Creates a non-spatial voice with default parameters: volume `1.0`,
    /// centered pan, no looping and priority `0`.
    pub fn new(voice: VoiceId, sound: SoundId) -> Self {
        Self {
            voice,
            sound,
            volume: 1.0,
            pan: 0.0,
            looping: false,
            position: [0.0; 3],
            spatial: false,
            attenuation: Attenuation::default(),
            priority: 0,
            bypass_muffle: false,
        }
    }

    /// Sets the linear volume multiplier.
    pub fn with_volume(mut self, volume: f32) -> Self {
        self.volume = volume;
        self
    }

    /// Sets the manual stereo pan (`-1..=1`).
    pub fn with_pan(mut self, pan: f32) -> Self {
        self.pan = pan;
        self
    }

    /// Enables or disables looping.
    pub fn with_looping(mut self, looping: bool) -> Self {
        self.looping = looping;
        self
    }

    /// Makes the voice spatial at `position` with the given attenuation model.
    pub fn with_spatial(mut self, position: [f32; 3], attenuation: Attenuation) -> Self {
        self.spatial = true;
        self.position = position;
        self.attenuation = attenuation;
        self
    }

    /// Sets the voice priority (higher wins when voices are stolen).
    pub fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }
}

/// Listener pose used for spatial voices.
///
/// Only position and forward direction are used: the right vector is derived as
/// `cross(up, forward)` with `up = +Y` (X-Ray / GlobalWar axes: `+X` right, `+Y` up,
/// `+Z` forward).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ListenerPose {
    /// World-space position of the listener (camera).
    pub position: [f32; 3],
    /// Forward direction; need not be normalized (a zero vector falls back to `+Z`).
    pub forward: [f32; 3],
}

impl Default for ListenerPose {
    fn default() -> Self {
        Self {
            position: [0.0; 3],
            forward: [0.0, 0.0, 1.0],
        }
    }
}

/// Commands sent from game threads to the audio thread.
///
/// Commands are delivered through an unbounded MPSC queue and drained with `try_recv`
/// inside the audio callback, so the audio thread never blocks. Playback commands are
/// plain POD values; the sound registration commands carry an `Arc<DecodedAudio>` that
/// was produced by a decoder worker.
#[derive(Clone, Debug)]
pub enum AudioCommand {
    /// Registers (or replaces) a decoded sound under `sound`.
    RegisterSound {
        /// Logical sound id.
        sound: SoundId,
        /// Decoded PCM samples; shared with the audio thread, cheap to clone.
        audio: Arc<DecodedAudio>,
    },
    /// Forgets a registered sound. Playing voices keep their own reference.
    UnregisterSound {
        /// Logical sound id.
        sound: SoundId,
    },
    /// Starts a voice (or replaces one with the same id).
    PlayVoice(VoiceDesc),
    /// Stops a single voice.
    StopVoice(VoiceId),
    /// Stops every playing voice.
    StopAll,
    /// Moves the listener (used by spatial voices).
    SetListener(ListenerPose),
    /// Trigger (positive exposure) or release (zero) blast muffling.
    BlastMuffle(f32),
    /// Sets the master volume multiplier applied at the mixer output.
    SetMasterVolume(f32),
}

/// Events reported by the audio thread back to the game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioEvent {
    /// The voice stopped: it reached the end of a non-looping sound, was stopped
    /// explicitly, or was stolen by a higher-priority voice.
    VoiceFinished {
        /// Finished voice id.
        voice: VoiceId,
    },
    /// The voice was never started: unknown sound, empty sample buffer, invalid
    /// parameters, or all voice slots were taken by voices with higher priority.
    VoiceRejected {
        /// Rejected voice id.
        voice: VoiceId,
    },
}

/// Kind of the active audio backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    /// A real output device opened through an audio API adapter.
    Cpal,
    /// Device-less real-time-paced fallback (renders and discards audio).
    Null,
}

/// Information about the opened output device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Human-readable device name (`"null"` for the fallback backend).
    pub name: String,
    /// Output sample rate in Hz.
    pub sample_rate: u32,
    /// Number of output channels.
    pub channels: u16,
    /// Which backend is actually running.
    pub backend: BackendKind,
}

/// Feature set exposed by an audio engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// Maximum number of simultaneously active voices.
    pub max_voices: usize,
    /// Spatial (3D) positioning, distance attenuation and directional pan are supported.
    pub spatial: bool,
    /// Sample-rate conversion between sound and output rates is supported.
    pub resampling: bool,
}

/// Errors reported by the audio contract.
#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    /// No usable output device: the adapter may fall back to the null backend.
    #[error("audio device unavailable: {0}")]
    DeviceUnavailable(String),
    /// The output stream failed to build or to start.
    #[error("audio stream error: {0}")]
    Stream(String),
    /// The engine has been shut down and no longer accepts commands.
    #[error("audio engine is shut down")]
    Shutdown,
    /// An audio source could not be decoded.
    #[error("failed to decode `{path}`: {message}")]
    Decode {
        /// Path of the source (may be a synthetic label for in-memory data).
        path: String,
        /// Underlying error description.
        message: String,
    },
    /// A source is well-formed but its format/codec is not supported by the adapter.
    #[error("unsupported audio format: {0}")]
    UnsupportedFormat(String),
    /// File system error while reading a source.
    #[error("audio i/o error: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_ids_start_at_one_and_are_unique() {
        let gen = VoiceIdGen::new();
        assert_eq!(gen.next(), VoiceId(1));
        assert_eq!(gen.next(), VoiceId(2));
        assert_eq!(gen.next(), VoiceId(3));
    }

    #[test]
    fn decoded_audio_helpers() {
        let audio = DecodedAudio {
            sample_rate: 44_100,
            channels: 2,
            samples: vec![0.0, 0.5, -0.75, 0.25],
        };
        assert_eq!(audio.frames(), 2);
        assert!((audio.duration_secs() - 2.0 / 44_100.0).abs() < 1e-12);
        assert_eq!(audio.peak(), 0.75);
        assert!(!audio.is_empty());

        let empty = DecodedAudio::default();
        assert!(empty.is_empty());
        assert_eq!(empty.duration_secs(), 0.0);
        assert_eq!(empty.peak(), 0.0);
    }

    #[test]
    fn voice_desc_builder_defaults() {
        let desc = VoiceDesc::new(VoiceId(7), SoundId(3));
        assert_eq!(desc.volume, 1.0);
        assert_eq!(desc.pan, 0.0);
        assert!(!desc.looping);
        assert!(!desc.spatial);
        assert_eq!(desc.priority, 0);

        let desc = desc
            .with_volume(0.5)
            .with_pan(-1.0)
            .with_looping(true)
            .with_priority(10)
            .with_spatial([1.0, 0.0, 2.0], Attenuation::default());
        assert!(desc.spatial);
        assert_eq!(desc.position, [1.0, 0.0, 2.0]);
        assert_eq!(desc.priority, 10);
    }
}
