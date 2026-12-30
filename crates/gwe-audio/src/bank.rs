//! Decoded sound bank + mixer, driven by the audio thread from queued commands.

use std::collections::HashMap;
use std::sync::Arc;

use crate::mixer::{Mixer, MixerConfig};
use crate::types::{AudioCommand, AudioEvent, DecodedAudio, SoundId};

/// Voice bank: owns the [`Mixer`] and the registered decoded sounds.
///
/// The audio thread (or the null engine thread) exclusively owns one `VoiceBank`
/// and feeds it with [`VoiceBank::apply`] for every [`AudioCommand`] received from
/// the game threads, then calls [`VoiceBank::render`] for each audio callback and
/// forwards pending events with [`VoiceBank::pop_event`].
pub struct VoiceBank {
    mixer: Mixer,
    sounds: HashMap<SoundId, Arc<DecodedAudio>>,
}

impl VoiceBank {
    /// Creates a bank with the given mixer configuration.
    pub fn new(config: MixerConfig) -> Self {
        Self {
            mixer: Mixer::new(config),
            sounds: HashMap::with_capacity(64),
        }
    }

    /// Applies one command to the bank. Never blocks and never allocates except for
    /// sound registration (which stores the shared buffer in the sound map).
    pub fn apply(&mut self, command: AudioCommand) {
        match command {
            AudioCommand::RegisterSound { sound, audio } => {
                self.sounds.insert(sound, audio);
            }
            AudioCommand::UnregisterSound { sound } => {
                self.sounds.remove(&sound);
            }
            AudioCommand::PlayVoice(desc) => match self.sounds.get(&desc.sound) {
                Some(audio) => {
                    let audio = Arc::clone(audio);
                    self.mixer.play(desc, audio);
                }
                None => self.mixer.reject(desc.voice),
            },
            AudioCommand::StopVoice(voice) => {
                self.mixer.stop(voice);
            }
            AudioCommand::StopAll => self.mixer.stop_all(),
            AudioCommand::BlastMuffle(exposure) => self.mixer.blast_muffle(exposure),
            AudioCommand::SetListener(pose) => self.mixer.set_listener(pose),
            AudioCommand::SetMasterVolume(volume) => self.mixer.set_master_volume(volume),
        }
    }

    /// Renders the next portion of audio (interleaved `f32`, see [`Mixer::render`]).
    pub fn render(&mut self, out: &mut [f32]) {
        self.mixer.render(out);
    }

    /// Pops the oldest pending event (voice finished / rejected).
    pub fn pop_event(&mut self) -> Option<AudioEvent> {
        self.mixer.pop_event()
    }

    /// Number of registered sounds.
    pub fn sound_count(&self) -> usize {
        self.sounds.len()
    }

    /// Number of active voices.
    pub fn voice_count(&self) -> usize {
        self.mixer.voice_count()
    }

    /// Access to the underlying mixer (for diagnostics and tests).
    pub fn mixer(&self) -> &Mixer {
        &self.mixer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ListenerPose, VoiceDesc, VoiceId};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn tone(frames: usize) -> Arc<DecodedAudio> {
        Arc::new(DecodedAudio {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.5; frames],
        })
    }

    #[test]
    fn registers_plays_and_reports_finished() {
        let mut bank = VoiceBank::new(MixerConfig {
            sample_rate: 48_000,
            channels: 2,
            max_voices: 4,
            master_volume: 1.0,
        });
        assert_eq!(bank.sound_count(), 0);

        let sound = SoundId(1);
        bank.apply(AudioCommand::RegisterSound {
            sound,
            audio: tone(8),
        });
        assert_eq!(bank.sound_count(), 1);

        bank.apply(AudioCommand::PlayVoice(VoiceDesc::new(VoiceId(1), sound)));
        assert_eq!(bank.voice_count(), 1);

        let mut out = vec![0.0f32; 32 * 2];
        bank.render(&mut out);
        assert!(out.iter().any(|s| *s != 0.0));
        assert_eq!(bank.voice_count(), 0);
        assert_eq!(
            bank.pop_event(),
            Some(AudioEvent::VoiceFinished { voice: VoiceId(1) })
        );

        bank.apply(AudioCommand::UnregisterSound { sound });
        assert_eq!(bank.sound_count(), 0);
    }

    #[test]
    fn playing_unknown_sound_is_rejected() {
        let mut bank = VoiceBank::new(MixerConfig::default());
        bank.apply(AudioCommand::PlayVoice(VoiceDesc::new(
            VoiceId(9),
            SoundId(123),
        )));
        assert_eq!(bank.voice_count(), 0);
        assert_eq!(
            bank.pop_event(),
            Some(AudioEvent::VoiceRejected { voice: VoiceId(9) })
        );
    }

    #[test]
    fn stop_and_listener_and_volume_commands_are_applied() {
        let mut bank = VoiceBank::new(MixerConfig {
            max_voices: 2,
            ..MixerConfig::default()
        });
        let sound = SoundId(5);
        bank.apply(AudioCommand::RegisterSound {
            sound,
            audio: Arc::new(DecodedAudio {
                sample_rate: 48_000,
                channels: 1,
                samples: vec![0.5; 4096],
            }),
        });
        bank.apply(AudioCommand::PlayVoice(VoiceDesc::new(VoiceId(1), sound)));
        bank.apply(AudioCommand::SetListener(ListenerPose {
            position: [1.0, 0.0, 0.0],
            forward: [1.0, 0.0, 0.0],
        }));
        assert_eq!(bank.mixer().listener().position, [1.0, 0.0, 0.0]);
        assert_eq!(bank.mixer().listener().forward[0], 1.0);

        bank.apply(AudioCommand::SetMasterVolume(0.25));
        assert_eq!(bank.mixer().master_volume(), 0.25);

        bank.apply(AudioCommand::StopVoice(VoiceId(1)));
        assert_eq!(bank.voice_count(), 0);
        assert_eq!(
            bank.pop_event(),
            Some(AudioEvent::VoiceFinished { voice: VoiceId(1) })
        );

        // Re-registering replaces the buffer (old playing voices keep their reference).
        let new_audio = tone(4);
        bank.apply(AudioCommand::RegisterSound {
            sound,
            audio: Arc::clone(&new_audio),
        });
        assert_eq!(bank.sound_count(), 1);
    }

    #[test]
    fn shared_sound_arc_is_visible_to_players() {
        // Regression guard for the Arc hand-off: registering via the queue keeps
        // the buffer alive on the audio side.
        let mut bank = VoiceBank::new(MixerConfig::default());
        let audio = tone(16);
        let counter = AtomicU64::new(0);
        counter.fetch_add(1, Ordering::Relaxed);
        bank.apply(AudioCommand::RegisterSound {
            sound: SoundId(1),
            audio: Arc::clone(&audio),
        });
        assert_eq!(Arc::strong_count(&audio), 2);
        bank.apply(AudioCommand::PlayVoice(VoiceDesc::new(
            VoiceId(1),
            SoundId(1),
        )));
        assert_eq!(bank.voice_count(), 1);
        drop(audio);
        let mut out = vec![0.0f32; 32];
        bank.render(&mut out);
        assert!(out.iter().any(|s| *s != 0.0));
    }
}
