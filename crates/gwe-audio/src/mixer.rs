//! Pure-logic real-time mixer: voices, priorities/stealing, spatialization,
//! linear resampling and soft limiting. Has no audio device or decoder dependencies.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::types::{Attenuation, AudioEvent, DecodedAudio, ListenerPose, VoiceDesc, VoiceId};

/// Mixer output configuration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MixerConfig {
    /// Output sample rate in Hz. Voices with a different source rate are resampled
    /// linearly at render time.
    pub sample_rate: u32,
    /// Output channel count: `1` = mono downmix, `2` = stereo; channels above two
    /// are left silent.
    pub channels: u16,
    /// Maximum number of simultaneously active voices (`0` rejects every voice).
    pub max_voices: usize,
    /// Initial master volume multiplier.
    pub master_volume: f32,
}

impl Default for MixerConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            channels: 2,
            max_voices: 32,
            master_volume: 1.0,
        }
    }
}

/// Knee of the soft limiter: samples below this magnitude pass unchanged.
const SOFT_KNEE: f32 = 0.8;

/// Soft limiter: transparent below [`SOFT_KNEE`], smoothly saturates towards `±1.0`
/// above it, so the output never exceeds `[-1.0, 1.0]`.
#[inline]
pub fn soft_limit(x: f32) -> f32 {
    let a = x.abs();
    if a <= SOFT_KNEE || !x.is_finite() {
        return if x.is_finite() { x } else { 0.0 };
    }
    let over = (a - SOFT_KNEE) / (1.0 - SOFT_KNEE);
    let limited = SOFT_KNEE + (1.0 - SOFT_KNEE) * over.tanh();
    limited.copysign(x)
}

/// Constant-power pan law: returns `(left, right)` gains for `pan` in `[-1.0, 1.0]`.
#[inline]
fn pan_gains(pan: f32) -> (f32, f32) {
    let p = if pan.is_finite() {
        pan.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let angle = (p + 1.0) * 0.5 * std::f32::consts::FRAC_PI_2;
    (angle.cos(), angle.sin())
}

/// Distance attenuation gain for `distance` under the given model.
fn attenuation_gain(distance: f32, att: &Attenuation) -> f32 {
    let min = if att.min_distance.is_finite() {
        att.min_distance.max(0.0)
    } else {
        0.0
    };
    let max = if att.max_distance.is_finite() {
        att.max_distance.max(min)
    } else {
        min
    };
    if distance <= min {
        return 1.0;
    }
    if distance >= max {
        return 0.0;
    }
    let rolloff = if att.rolloff.is_finite() {
        att.rolloff.max(0.0)
    } else {
        1.0
    };
    let t = (distance - min) / (max - min);
    (1.0 - t).powf(rolloff)
}

/// Unit right vector of the listener: `cross(forward, up)` with `up = +Y`
/// (right-handed Y-up basis). Looking down `-Z` (the game convention,
/// `yaw = 0`) gives `+X`, matching `player::right_xz(0.0)`; looking down `+Z`
/// gives `-X`. The earlier `cross(up, forward)` returned the left vector, so
/// positional sound was mirrored (plan 73, A1).
fn listener_right(forward: [f32; 3]) -> [f32; 3] {
    let [fx, fy, fz] = forward;
    let _ = fy;
    // cross((fx, fy, fz), (0, 1, 0)) = (-fz, 0, fx)
    let (rx, rz) = (-fz, fx);
    let len = (rx * rx + rz * rz).sqrt();
    if len > 1e-6 {
        [rx / len, 0.0, rz / len]
    } else {
        [1.0, 0.0, 0.0]
    }
}

/// Combined left/right gain of a voice (volume, pan and, for spatial voices,
/// distance attenuation).
fn voice_gains(desc: &VoiceDesc, listener: &ListenerPose) -> (f32, f32) {
    let volume = if desc.volume.is_finite() {
        desc.volume.max(0.0)
    } else {
        0.0
    };
    if !desc.spatial {
        let (l, r) = pan_gains(desc.pan);
        return (l * volume, r * volume);
    }
    let dx = desc.position[0] - listener.position[0];
    let dy = desc.position[1] - listener.position[1];
    let dz = desc.position[2] - listener.position[2];
    let dist = (dx * dx + dy * dy + dz * dz).sqrt();
    let att = attenuation_gain(dist, &desc.attenuation);
    if att <= 0.0 || volume <= 0.0 {
        return (0.0, 0.0);
    }
    let right = listener_right(listener.forward);
    let pan = if dist > 1e-6 {
        ((dx * right[0] + dy * right[1] + dz * right[2]) / dist).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let (l, r) = pan_gains(pan);
    (l * att * volume, r * att * volume)
}

/// An active mixing voice.
struct Voice {
    desc: VoiceDesc,
    audio: Arc<DecodedAudio>,
    /// Fractional source frame index of the next output frame.
    position: f64,
    /// Source frames consumed per output frame (`src_rate / out_rate`).
    step: f64,
    /// Monotonic start order; used to break priority ties when stealing.
    sequence: u64,
}

/// Real-time mixer. Not thread-safe by design: the audio thread owns it exclusively.
pub struct Mixer {
    muffle: Muffle,
    config: MixerConfig,
    voices: Vec<Voice>,
    listener: ListenerPose,
    master_volume: f32,
    events: VecDeque<AudioEvent>,
    next_sequence: u64,
}

impl Mixer {
    /// Creates a mixer for the given output configuration.
    ///
    /// `channels == 0` is normalized to stereo and `master_volume` is clamped to `>= 0`.
    pub fn new(config: MixerConfig) -> Self {
        let channels = if config.channels == 0 {
            2
        } else {
            config.channels
        };
        let master_volume = if config.master_volume.is_finite() {
            config.master_volume.max(0.0)
        } else {
            1.0
        };
        let config = MixerConfig {
            channels,
            master_volume,
            ..config
        };
        let mut events = VecDeque::new();
        events.reserve(config.max_voices * 2 + 8);
        Self {
            muffle: Muffle::default(),
            config,
            voices: Vec::with_capacity(config.max_voices),
            listener: ListenerPose::default(),
            master_volume,
            events,
            next_sequence: 0,
        }
    }

    /// Output configuration actually used by the mixer.
    pub fn config(&self) -> &MixerConfig {
        &self.config
    }

    /// Current number of active voices.
    pub fn voice_count(&self) -> usize {
        self.voices.len()
    }

    /// True if a voice with this id is currently playing.
    pub fn is_playing(&self, voice: VoiceId) -> bool {
        self.voices.iter().any(|v| v.desc.voice == voice)
    }

    /// Current listener pose.
    pub fn listener(&self) -> &ListenerPose {
        &self.listener
    }

    /// Current master volume.
    pub fn master_volume(&self) -> f32 {
        self.master_volume
    }

    /// Starts a voice.
    ///
    /// * An active voice with the same id is replaced (its [`AudioEvent::VoiceFinished`]
    ///   is queued first).
    /// * When `max_voices` is reached, the active voice with the lowest priority is
    ///   stolen (oldest on a tie) — but only if the new voice has a strictly higher
    ///   priority; otherwise the new voice is rejected.
    ///
    /// Returns `true` if the voice started; the outcome is also reported through
    /// [`AudioEvent::VoiceFinished`] / [`AudioEvent::VoiceRejected`].
    pub fn play(&mut self, desc: VoiceDesc, audio: Arc<DecodedAudio>) -> bool {
        if audio.sample_rate == 0 || audio.channels == 0 || audio.frames() == 0 {
            self.reject(desc.voice);
            return false;
        }
        if let Some(index) = self.voices.iter().position(|v| v.desc.voice == desc.voice) {
            let old = self.voices.remove(index);
            self.events
                .push_back(AudioEvent::VoiceFinished { voice: old.desc.voice });
        }
        if self.config.max_voices == 0 {
            self.reject(desc.voice);
            return false;
        }
        if self.voices.len() >= self.config.max_voices {
            let (victim_index, victim_priority) = self
                .voices
                .iter()
                .enumerate()
                .min_by_key(|(_, v)| (v.desc.priority, v.sequence))
                .map(|(i, v)| (i, v.desc.priority))
                .expect("voices is non-empty when at max_voices");
            if desc.priority <= victim_priority {
                self.reject(desc.voice);
                return false;
            }
            let victim = self.voices.swap_remove(victim_index);
            self.events
                .push_back(AudioEvent::VoiceFinished { voice: victim.desc.voice });
        }
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        let step = audio.sample_rate as f64 / self.config.sample_rate.max(1) as f64;
        self.voices.push(Voice {
            desc,
            audio,
            position: 0.0,
            step,
            sequence,
        });
        true
    }

    /// Queues [`AudioEvent::VoiceRejected`] for a voice that could not be started
    /// (for example because its sound is not registered).
    pub fn reject(&mut self, voice: VoiceId) {
        self.events.push_back(AudioEvent::VoiceRejected { voice });
    }

    /// Stops a voice. Returns `true` if it was playing.
    pub fn stop(&mut self, voice: VoiceId) -> bool {
        if let Some(index) = self.voices.iter().position(|v| v.desc.voice == voice) {
            self.voices.remove(index);
            self.events
                .push_back(AudioEvent::VoiceFinished { voice });
            true
        } else {
            false
        }
    }

    /// Stops all voices, queueing [`AudioEvent::VoiceFinished`] for each of them.
    pub fn stop_all(&mut self) {
        for voice in self.voices.drain(..) {
            self.events.push_back(AudioEvent::VoiceFinished {
                voice: voice.desc.voice,
            });
        }
    }

    /// Moves the listener. A zero/degenerate `forward` falls back to `+Z`.
    pub fn set_listener(&mut self, pose: ListenerPose) {
        let [fx, fy, fz] = pose.forward;
        let len = (fx * fx + fy * fy + fz * fz).sqrt();
        let forward = if len > 1e-6 && len.is_finite() {
            [fx / len, fy / len, fz / len]
        } else {
            [0.0, 0.0, 1.0]
        };
        self.listener = ListenerPose {
            position: pose.position,
            forward,
        };
    }

    /// Sets the master volume multiplier (negative and non-finite values become `0`/ignored).
    pub fn set_master_volume(&mut self, volume: f32) {
        if volume.is_finite() {
            self.master_volume = volume.max(0.0);
        }
    }

    /// Pops the oldest pending event.
    pub fn pop_event(&mut self) -> Option<AudioEvent> {
        self.events.pop_front()
    }

    /// Number of pending events.
    pub fn pending_events(&self) -> usize {
        self.events.len()
    }

    /// Renders the next portion of audio into `out` (interleaved `f32`, length must be
    /// a multiple of the output channel count; the tail that is not a full frame is
    /// left silent).
    ///
    /// Each output frame advances all playing voices, applying linear resampling
    /// (fractional source position), looping, gains and the soft limiter; voices that
    /// reach the end of a non-looping sound are removed and reported via
    /// [`AudioEvent::VoiceFinished`].
    pub fn render(&mut self, out: &mut [f32]) {
        let _z = gwe_profiler::tracy_zone!("worker/audio/mix");
        out.fill(0.0);
        let out_channels = self.config.channels.max(1) as usize;
        let frames = out.len() / out_channels;
        if frames == 0 || self.config.sample_rate == 0 {
            return;
        }
        let filtered = self.muffle.remaining != 0;
        self.render_bus(out, out_channels, frames, filtered.then_some(false));
        if filtered {
            self.muffle.render(out, out_channels);
            self.render_bus(out, out_channels, frames, Some(true));
        }
        let master = self.master_volume;
        for sample in out.iter_mut() {
            *sample = soft_limit(*sample * master);
        }
    }

    pub(crate) fn blast_muffle(&mut self, exposure: f32) {
        let rate = self.config.sample_rate as f32;
        let exposure = if exposure.is_finite() { exposure.clamp(0., 1.) } else { 0. };
        let duration = if exposure == 0. { 0.05 } else { 0.4 + 1.06 * exposure };
        let muffle = &mut self.muffle;
        muffle.remaining = (rate * duration) as u32;
        muffle.delay = if exposure > 0. && muffle.level == 0. { (0.02 * rate) as u32 } else { 0 };
        muffle.attack = if exposure > 0. { (0.04 * rate) as u32 } else { 0 };
        muffle.target = if exposure > 0. { exposure.max(muffle.level).max(muffle.target) } else { 0. };
        muffle.coefficient = if rate > 0. { 1. - (-2. * std::f32::consts::PI * 650. / rate).exp() } else { 0. };
    }

    fn render_bus(&mut self, out: &mut [f32], out_channels: usize, frames: usize, bypass: Option<bool>) {
        let listener = self.listener;
        let mut index = 0;
        while index < self.voices.len() {
            if bypass.is_some_and(|dry| self.voices[index].desc.bypass_muffle != dry) {
                index += 1;
                continue;
            }
            let finished = self.render_voice(index, out, out_channels, frames, &listener);
            if finished {
                let voice = self.voices.swap_remove(index);
                self.events
                    .push_back(AudioEvent::VoiceFinished { voice: voice.desc.voice });
            } else {
                index += 1;
            }
        }
    }

    /// Mixes one voice into `out`; returns `true` when a non-looping voice ended.
    fn render_voice(
        &mut self,
        index: usize,
        out: &mut [f32],
        out_channels: usize,
        frames: usize,
        listener: &ListenerPose,
    ) -> bool {
        let desc = self.voices[index].desc;
        let audio = Arc::clone(&self.voices[index].audio);
        let step = self.voices[index].step;
        let (gain_l, gain_r) = voice_gains(&desc, listener);

        let src_channels = audio.channels as usize;
        let src_frames = audio.frames();
        if src_channels == 0 || src_frames == 0 {
            return true;
        }
        let src = &audio.samples[..src_frames * src_channels];
        let looping = desc.looping;
        let sf = src_frames as f64;
        let mut pos = self.voices[index].position;
        let mut finished = false;

        for frame in 0..frames {
            if pos >= sf {
                if looping {
                    pos %= sf;
                } else {
                    finished = true;
                    break;
                }
            }
            let i0 = pos as usize; // pos >= 0 and < sf here
            let frac = (pos - i0 as f64) as f32;
            let i1 = if i0 + 1 < src_frames {
                i0 + 1
            } else if looping {
                0
            } else {
                i0
            };
            let (left, right) = if src_channels == 1 {
                let s0 = src[i0];
                let s1 = src[i1];
                let mono = s0 + (s1 - s0) * frac;
                (mono, mono)
            } else {
                let base0 = i0 * src_channels;
                let base1 = i1 * src_channels;
                let l0 = src[base0];
                let l1 = src[base1];
                let r0 = src[base0 + 1];
                let r1 = src[base1 + 1];
                (l0 + (l1 - l0) * frac, r0 + (r1 - r0) * frac)
            };
            let out_base = frame * out_channels;
            if out_channels == 1 {
                out[out_base] += (left * gain_l + right * gain_r) * 0.5;
            } else {
                out[out_base] += left * gain_l;
                out[out_base + 1] += right * gain_r;
            }
            pos += step;
        }
        // Plan 73 A2: a one-shot voice whose last sample landed on the end of
        // the block is finished now, not one block later (the loop's `pos >= sf`
        // check only runs before reading a sample).
        // The phase advances by `src_rate / out_rate` (e.g. 44100/48000 is
        // not binary-exact), so an exact boundary may land a few ulp short:
        // the epsilon is far below one output step (>= ~5e-6 at 192 kHz) and
        // only decides the finish flag, never which samples are read.
        let end_eps = 1e-9 + sf * 1e-12;
        if !looping && !finished && pos + end_eps >= sf {
            finished = true;
        }

        self.voices[index].position = pos;
        finished
    }
}

#[derive(Default)]
struct Muffle {
    delay: u32,
    attack: u32,
    remaining: u32,
    level: f32,
    target: f32,
    coefficient: f32,
    low: [f32; 2],
}

impl Muffle {
    fn render(&mut self, out: &mut [f32], channels: usize) {
        for frame in out.chunks_exact_mut(channels) {
            if self.remaining == 0 {
                break;
            }
            if self.delay > 0 {
                self.delay -= 1;
            } else if self.attack > 0 {
                self.level += (self.target - self.level) / self.attack as f32;
                self.attack -= 1;
            } else {
                self.level -= self.level / self.remaining as f32;
                self.target = self.level;
            }
            for (sample, low) in frame.iter_mut().zip(&mut self.low) {
                *low += self.coefficient * (*sample - *low);
                *sample = (*sample + self.level * (*low - *sample)) * (1. - 0.7 * self.level);
            }
            self.remaining -= 1;
            if self.remaining == 0 {
                self.level = 0.;
                self.target = 0.;
                self.low = [0.; 2];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SoundId;
    use std::f32::consts::FRAC_1_SQRT_2;

    fn const_audio(rate: u32, channels: u16, frames: usize, value: f32) -> Arc<DecodedAudio> {
        Arc::new(DecodedAudio {
            sample_rate: rate,
            channels,
            samples: vec![value; frames * channels as usize],
        })
    }

    fn stereo_mixer(max_voices: usize) -> Mixer {
        Mixer::new(MixerConfig {
            sample_rate: 48_000,
            channels: 2,
            max_voices,
            master_volume: 1.0,
        })
    }

    #[test]
    fn blast_muffle_has_dry_onset_and_recovers_while_ui_stays_clear() {
        let mut mixer = stereo_mixer(4);
        let mut dry = voice(2).with_looping(true).with_pan(1.);
        dry.bypass_muffle = true;
        assert!(mixer.play(voice(1).with_looping(true).with_pan(-1.), const_audio(48_000, 1, 4, 0.4)));
        assert!(mixer.play(dry, const_audio(48_000, 1, 4, 0.2)));
        mixer.blast_muffle(1.);
        let mut samples = vec![0.; 48_000 * 4];
        mixer.render(&mut samples);
        assert!((samples[0] - 0.4).abs() < 0.001);
        assert!(samples[6000] < 0.14);
        assert!((samples[6001] - samples[1]).abs() < 0.001);
        assert!((samples[samples.len() - 2] - samples[0]).abs() < 0.001);
    }

    #[test]
    #[ignore = "timing benchmark; run in release mode"]
    fn combat_mixer_benchmark() {
        const FRAMES: usize = 256;
        const BLOCKS: usize = 4_096;
        let pcm = const_audio(48_000, 1, 257, 0.02);
        let budget = std::time::Duration::from_secs_f64(FRAMES as f64 / 48_000.0);
        let run = |effects: bool| {
            let mut mixer = stereo_mixer(32);
            for id in 1..=29 {
                assert!(mixer.play(voice(id).with_looping(true), Arc::clone(&pcm)));
            }
            let mut output = [0.; FRAMES * 2];
            let mut timings = Vec::with_capacity(BLOCKS);
            for block in 0..BLOCKS {
                if effects && block % 120 == 0 {
                    for id in 30..=32 {
                        assert!(mixer.play(voice(id).with_looping(true), Arc::clone(&pcm)));
                    }
                    mixer.blast_muffle(0.7);
                } else if effects && block % 120 == 20 {
                    for id in 30..=32 {
                        assert!(mixer.stop(VoiceId(id)));
                    }
                }
                let start = std::time::Instant::now();
                mixer.render(std::hint::black_box(&mut output));
                timings.push(start.elapsed());
            }
            assert!(output.iter().all(|sample| sample.is_finite()));
            let overruns = timings.iter().filter(|elapsed| **elapsed > budget).count();
            timings.sort_unstable();
            let percentile = |p: usize| timings[(BLOCKS * p).div_ceil(100) - 1].as_secs_f64() * 1e6;
            eprintln!("combat effects={effects}: p95={:.2}us p99={:.2}us overruns={overruns}/{BLOCKS}",
                percentile(95), percentile(99));
        };
        run(false);
        run(true);
    }

    fn voice(id: u64) -> VoiceDesc {
        VoiceDesc::new(VoiceId(id), SoundId(1))
    }

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    #[test]
    fn silence_when_no_voices() {
        let mut mixer = stereo_mixer(4);
        let mut out = vec![1.0f32; 64];
        mixer.render(&mut out);
        assert!(out.iter().all(|s| *s == 0.0));
        assert_eq!(mixer.pending_events(), 0);
    }

    #[test]
    fn center_voice_uses_constant_power_pan() {
        let mut mixer = stereo_mixer(4);
        let audio = const_audio(48_000, 1, 128, 1.0);
        assert!(mixer.play(voice(1), audio));
        let mut out = vec![0.0f32; 200];
        mixer.render(&mut out);
        let expected = FRAC_1_SQRT_2;
        for frame in out.chunks_exact(2) {
            assert!((frame[0] - expected).abs() < 1e-5, "L = {}", frame[0]);
            assert!((frame[1] - expected).abs() < 1e-5, "R = {}", frame[1]);
        }
    }

    #[test]
    fn pan_moves_energy_between_channels() {
        let mut mixer = stereo_mixer(4);
        let audio = const_audio(48_000, 1, 64, 0.5);
        mixer.play(voice(1).with_pan(-1.0), Arc::clone(&audio));
        mixer.play(voice(2).with_pan(1.0), Arc::clone(&audio));
        let mut out = vec![0.0f32; 128];
        mixer.render(&mut out);
        // Two voices summed: left gets voice 1 (1.0 gain) + voice 2 (0.0 gain) = 0.5;
        // right gets the opposite.
        for frame in out.chunks_exact(2) {
            assert!((frame[0] - 0.5).abs() < 1e-5, "L = {}", frame[0]);
            assert!((frame[1] - 0.5).abs() < 1e-5, "R = {}", frame[1]);
        }

        // Solo hard-left voice: all energy in the left channel.
        let mut mixer = stereo_mixer(4);
        mixer.play(voice(3).with_pan(-1.0), audio);
        let mut out = vec![0.0f32; 128];
        mixer.render(&mut out);
        let left = out.iter().step_by(2).copied().collect::<Vec<_>>();
        let right = out.iter().skip(1).step_by(2).copied().collect::<Vec<_>>();
        assert!(rms(&left) > 0.4);
        assert!(rms(&right) < 1e-6);
    }

    #[test]
    fn volume_scales_output_and_voices_sum() {
        let mut mixer = stereo_mixer(4);
        let audio = const_audio(48_000, 2, 64, 0.25);
        // Stereo source: left sample -> left channel, right sample -> right channel.
        mixer.play(voice(1).with_volume(1.0).with_pan(0.0), Arc::clone(&audio));
        let mut single = vec![0.0f32; 128];
        mixer.render(&mut single);

        let mut mixer = stereo_mixer(4);
        mixer.play(voice(1).with_volume(1.0).with_pan(0.0), Arc::clone(&audio));
        mixer.play(voice(2).with_volume(1.0).with_pan(0.0), Arc::clone(&audio));
        let mut double = vec![0.0f32; 128];
        mixer.render(&mut double);

        for (s, d) in single.iter().zip(double.iter()) {
            assert!((*d - 2.0 * *s).abs() < 1e-5, "single={s} double={d}");
        }
        assert!(single[0] > 0.0);

        // Volume 0.5 halves the output.
        let mut mixer = stereo_mixer(4);
        mixer.play(voice(1).with_volume(0.5), Arc::clone(&audio));
        let mut half = vec![0.0f32; 128];
        mixer.render(&mut half);
        for (s, h) in single.iter().zip(half.iter()) {
            assert!((*h - 0.5 * *s).abs() < 1e-5);
        }
    }

    #[test]
    fn voice_stealing_prefers_lowest_priority_then_oldest() {
        let mut mixer = stereo_mixer(2);
        let audio = const_audio(48_000, 1, 64, 0.1);

        assert!(mixer.play(voice(1).with_priority(5), Arc::clone(&audio)));
        assert!(mixer.play(voice(2).with_priority(1), Arc::clone(&audio)));
        assert_eq!(mixer.voice_count(), 2);

        // Lower/equal priority than the worst active voice -> rejected.
        assert!(!mixer.play(voice(3).with_priority(1), Arc::clone(&audio)));
        assert_eq!(mixer.voice_count(), 2);
        assert!(mixer.is_playing(VoiceId(1)));
        assert!(mixer.is_playing(VoiceId(2)));

        // Higher priority steals the lowest-priority voice (voice 2).
        assert!(mixer.play(voice(4).with_priority(2), Arc::clone(&audio)));
        assert_eq!(mixer.voice_count(), 2);
        assert!(mixer.is_playing(VoiceId(1)));
        assert!(!mixer.is_playing(VoiceId(2)));
        assert!(mixer.is_playing(VoiceId(4)));

        // Events: rejection of 3, then finished of 2.
        assert_eq!(
            mixer.pop_event(),
            Some(AudioEvent::VoiceRejected { voice: VoiceId(3) })
        );
        assert_eq!(
            mixer.pop_event(),
            Some(AudioEvent::VoiceFinished { voice: VoiceId(2) })
        );
        assert_eq!(mixer.pop_event(), None);

        // Tie on priority: the oldest voice is stolen.
        let mut mixer = stereo_mixer(2);
        assert!(mixer.play(voice(10).with_priority(3), Arc::clone(&audio)));
        assert!(mixer.play(voice(11).with_priority(3), Arc::clone(&audio)));
        assert!(mixer.play(voice(12).with_priority(4), Arc::clone(&audio)));
        assert!(!mixer.is_playing(VoiceId(10)));
        assert!(mixer.is_playing(VoiceId(11)));
        assert!(mixer.is_playing(VoiceId(12)));
    }

    #[test]
    fn zero_voices_rejects_everything() {
        let mut mixer = stereo_mixer(0);
        let audio = const_audio(48_000, 1, 16, 0.1);
        assert!(!mixer.play(voice(1), audio));
        assert_eq!(mixer.voice_count(), 0);
        assert_eq!(
            mixer.pop_event(),
            Some(AudioEvent::VoiceRejected { voice: VoiceId(1) })
        );
    }

    #[test]
    fn empty_or_invalid_audio_is_rejected() {
        let mut mixer = stereo_mixer(4);
        let empty = Arc::new(DecodedAudio {
            sample_rate: 48_000,
            channels: 1,
            samples: Vec::new(),
        });
        assert!(!mixer.play(voice(1), empty));
        assert_eq!(
            mixer.pop_event(),
            Some(AudioEvent::VoiceRejected { voice: VoiceId(1) })
        );
    }

    #[test]
    fn non_looping_voice_finishes_and_reports_event() {
        let mut mixer = stereo_mixer(4);
        // 10 frames at 48 kHz -> finishes within the first render of 16 frames.
        let audio = const_audio(48_000, 1, 10, 0.25);
        assert!(mixer.play(voice(1), audio));
        let mut out = vec![0.0f32; 16 * 2];
        mixer.render(&mut out);
        assert_eq!(mixer.voice_count(), 0);
        assert_eq!(
            mixer.pop_event(),
            Some(AudioEvent::VoiceFinished { voice: VoiceId(1) })
        );
        // First 10 frames carry signal, the rest is silent.
        assert!(out[0] > 0.0);
        assert_eq!(out[10 * 2], 0.0);
        assert_eq!(out[15 * 2], 0.0);

        // Second render stays silent and reports nothing.
        let mut out = vec![0.0f32; 32];
        mixer.render(&mut out);
        assert!(out.iter().all(|s| *s == 0.0));
        assert_eq!(mixer.pop_event(), None);
    }

    #[test]
    fn looping_voice_wraps_and_keeps_playing() {
        let mut mixer = stereo_mixer(4);
        // 4 frames of ramp: 0.0, 0.25, 0.5, 0.75
        let audio = Arc::new(DecodedAudio {
            sample_rate: 48_000,
            channels: 1,
            samples: vec![0.0, 0.25, 0.5, 0.75],
        });
        assert!(mixer.play(voice(1).with_looping(true), audio));
        let mut out = vec![0.0f32; 12 * 2];
        mixer.render(&mut out);
        assert_eq!(mixer.voice_count(), 1);
        assert_eq!(mixer.pending_events(), 0);
        // 12 frames = 3 loops of 4 frames, all nonzero except the ramp start.
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        assert!(left[1] > 0.0);
        // Frame 9 is the second frame of the third loop (value 0.25) -> nonzero.
        assert!(left[9] > 0.0);
        assert!(left.iter().any(|s| *s > 0.1));

        // Stopping removes it and emits an event.
        assert!(mixer.stop(VoiceId(1)));
        assert_eq!(mixer.voice_count(), 0);
        assert_eq!(
            mixer.pop_event(),
            Some(AudioEvent::VoiceFinished { voice: VoiceId(1) })
        );
    }

    #[test]
    fn stop_all_stops_every_voice() {
        let mut mixer = stereo_mixer(4);
        let audio = const_audio(48_000, 1, 128, 0.1);
        mixer.play(voice(1), Arc::clone(&audio));
        mixer.play(voice(2), Arc::clone(&audio));
        mixer.stop_all();
        assert_eq!(mixer.voice_count(), 0);
        let events: Vec<_> = std::iter::from_fn(|| mixer.pop_event()).collect();
        assert_eq!(events.len(), 2);
        let mut out = vec![0.0f32; 32];
        mixer.render(&mut out);
        assert!(out.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn replacing_same_voice_id_finishes_old_voice() {
        let mut mixer = stereo_mixer(4);
        let audio = const_audio(48_000, 1, 128, 0.1);
        mixer.play(voice(1), Arc::clone(&audio));
        mixer.play(voice(1), Arc::clone(&audio));
        assert_eq!(mixer.voice_count(), 1);
        assert_eq!(
            mixer.pop_event(),
            Some(AudioEvent::VoiceFinished { voice: VoiceId(1) })
        );
    }

    #[test]
    fn linear_resampling_stretches_duration() {
        // Source at 24 kHz played at 48 kHz output: step = 0.5, so 16 source frames
        // last 32 output frames.
        let mut mixer = stereo_mixer(4);
        let audio = const_audio(24_000, 1, 16, 0.5);
        assert!(mixer.play(voice(1), audio));
        let mut out = vec![0.0f32; 32 * 2];
        mixer.render(&mut out);
        // The voice is still active after 32 frames? Exactly consumed: pos reaches 16.0
        // at the end of the 32nd frame, so it finishes on the next render.
        let mut out2 = vec![0.0f32; 2 * 2];
        mixer.render(&mut out2);
        assert_eq!(mixer.voice_count(), 0);
        assert_eq!(
            mixer.pop_event(),
            Some(AudioEvent::VoiceFinished { voice: VoiceId(1) })
        );
        // Output frames 0..32 carry a nonzero constant (linear interpolation of a
        // constant is the same constant).
        for frame in out.chunks_exact(2) {
            assert!((frame[0] - 0.5 * FRAC_1_SQRT_2).abs() < 1e-5);
        }
    }

    #[test]
    fn linear_resampling_interpolates_between_frames() {
        // Two-frame ramp 0.0 -> 1.0 at 24 kHz rendered at 48 kHz: intermediate samples
        // 0.0, 0.5, 1.0 appear.
        let mut mixer = Mixer::new(MixerConfig {
            sample_rate: 48_000,
            channels: 1,
            max_voices: 4,
            master_volume: 1.0,
        });
        let audio = Arc::new(DecodedAudio {
            sample_rate: 24_000,
            channels: 1,
            samples: vec![0.0, 1.0],
        });
        // Volume 0.5 -> center mono downmix of a mono voice: gain 0.5 * 0.7071 on both,
        // then mono out (L+R)*0.5 = 0.5*0.7071*sample.
        assert!(mixer.play(voice(1).with_volume(1.0), audio));
        let mut out = vec![0.0f32; 4];
        mixer.render(&mut out);
        let scale = FRAC_1_SQRT_2;
        assert!((out[0] - 0.0).abs() < 1e-5);
        assert!((out[1] - 0.5 * scale).abs() < 1e-5);
        assert!((out[2] - 1.0 * scale).abs() < 1e-5);
        assert!((out[3] - 1.0 * scale).abs() < 1e-5);
    }

    #[test]
    fn spatial_attenuation_and_directional_pan() {
        let att = Attenuation {
            min_distance: 1.0,
            max_distance: 11.0,
            rolloff: 1.0,
        };
        let audio = const_audio(48_000, 1, 64, 1.0);

        // Listener at origin looking down +Z (default pose); right vector is -X.
        // At distance 6 along +X: lateral = -1 -> full left pan; attenuation
        // t = (6 - 1) / (11 - 1) = 0.5 -> gain 0.5.
        let mut m = stereo_mixer(4);
        m.set_listener(ListenerPose::default());
        assert!(m.play(
            voice(1).with_spatial([6.0, 0.0, 0.0], att),
            Arc::clone(&audio)
        ));
        let mut out = vec![0.0f32; 64 * 2];
        m.render(&mut out);
        let expected = 0.5;
        for frame in out.chunks_exact(2) {
            assert!((frame[0] - expected).abs() < 1e-5, "L = {}", frame[0]);
            assert!(frame[1].abs() < 1e-5, "R should be silent: {}", frame[1]);
        }

        // Game convention (yaw = 0 looks down -Z): a source to the right (+X)
        // is heard louder in the right channel (plan 73, A1 regression).
        let mut m = stereo_mixer(4);
        m.set_listener(ListenerPose {
            position: [0.0, 0.0, 0.0],
            forward: [0.0, 0.0, -1.0],
        });
        assert!(m.play(
            voice(2).with_spatial([6.0, 0.0, 0.0], att),
            Arc::clone(&audio)
        ));
        let mut out = vec![0.0f32; 64 * 2];
        m.render(&mut out);
        for frame in out.chunks_exact(2) {
            assert!(
                frame[0].abs() < 1e-5,
                "a right-hand source must not leak into the left channel: {}",
                frame[0]
            );
            assert!(
                (frame[1] - expected).abs() < 1e-5,
                "R = {} (expected {expected})",
                frame[1]
            );
        }

        // At distance 0.5: inside min_distance -> full gain, centered.
        let mut m = stereo_mixer(4);
        m.set_listener(ListenerPose::default());
        assert!(m.play(
            voice(1).with_spatial([0.0, 0.0, 0.5], att),
            Arc::clone(&audio)
        ));
        let mut out = vec![0.0f32; 16 * 2];
        m.render(&mut out);
        assert!((out[0] - FRAC_1_SQRT_2).abs() < 1e-5);
        assert!((out[1] - FRAC_1_SQRT_2).abs() < 1e-5);

        // Beyond max_distance: silent.
        let mut m = stereo_mixer(4);
        m.set_listener(ListenerPose::default());
        assert!(m.play(
            voice(1).with_spatial([20.0, 0.0, 0.0], att),
            Arc::clone(&audio)
        ));
        let mut out = vec![0.0f32; 16 * 2];
        m.render(&mut out);
        assert!(out.iter().all(|s| *s == 0.0));

        // Source behind the listener is still centered (lateral = 0); distance 5
        // gives attenuation (1 - (5 - 1) / 10) = 0.6.
        let mut m = stereo_mixer(4);
        m.set_listener(ListenerPose {
            position: [0.0, 0.0, 0.0],
            forward: [0.0, 0.0, 1.0],
        });
        assert!(m.play(
            voice(1).with_spatial([0.0, 0.0, -5.0], att),
            Arc::clone(&audio)
        ));
        let mut out = vec![0.0f32; 16 * 2];
        m.render(&mut out);
        assert!((out[0] - 0.6 * FRAC_1_SQRT_2).abs() < 1e-4);
        assert!((out[1] - 0.6 * FRAC_1_SQRT_2).abs() < 1e-4);
    }

    #[test]
    fn attenuation_curve_values() {
        let att = Attenuation {
            min_distance: 2.0,
            max_distance: 10.0,
            rolloff: 2.0,
        };
        assert_eq!(attenuation_gain(0.0, &att), 1.0);
        assert_eq!(attenuation_gain(2.0, &att), 1.0);
        assert_eq!(attenuation_gain(10.0, &att), 0.0);
        assert_eq!(attenuation_gain(50.0, &att), 0.0);
        // Midpoint t = 0.5 -> (1 - 0.5)^2 = 0.25
        assert!((attenuation_gain(6.0, &att) - 0.25).abs() < 1e-6);
        // Degenerate range collapses to a step.
        let bad = Attenuation {
            min_distance: 5.0,
            max_distance: 1.0,
            rolloff: 1.0,
        };
        assert_eq!(attenuation_gain(5.0, &bad), 1.0);
        assert_eq!(attenuation_gain(5.1, &bad), 0.0);
    }

    #[test]
    fn listener_right_vector_follows_forward_direction() {
        // Right = cross(forward, up): looking down +Z -> -X; the game's
        // yaw = 0 direction (-Z) -> +X.
        assert_eq!(listener_right([0.0, 0.0, 1.0]), [-1.0, 0.0, 0.0]);
        assert_eq!(listener_right([0.0, 0.0, -1.0]), [1.0, 0.0, 0.0]);
        let r = listener_right([1.0, 0.0, 0.0]);
        assert!((r[0]).abs() < 1e-6);
        assert!((r[2] - 1.0).abs() < 1e-6);
        assert_eq!(listener_right([0.0, 0.0, 0.0]), [1.0, 0.0, 0.0]);
    }

    #[test]
    fn master_volume_scales_and_soft_limiter_bounds_output() {
        let mut mixer = stereo_mixer(4);
        let loud = const_audio(48_000, 1, 64, 1.0);
        // 8 loud voices -> way above 1.0 before limiting.
        for id in 1..=8 {
            mixer.play(voice(id), Arc::clone(&loud));
        }
        let mut out = vec![0.0f32; 64 * 2];
        mixer.render(&mut out);
        assert!(out.iter().all(|s| s.abs() <= 1.0));
        assert!(out[0] > 0.9);

        // Master volume 0.5.
        let mut mixer = stereo_mixer(4);
        mixer.play(voice(1), Arc::clone(&loud));
        mixer.set_master_volume(0.5);
        let mut out = vec![0.0f32; 64 * 2];
        mixer.render(&mut out);
        assert!((out[0] - 0.5 * FRAC_1_SQRT_2).abs() < 1e-5);

        // Negative master volume is clamped to zero.
        mixer.set_master_volume(-3.0);
        assert_eq!(mixer.master_volume(), 0.0);
        let mut out = vec![0.0f32; 16 * 2];
        mixer.render(&mut out);
        assert!(out.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn soft_limit_is_continuous_and_bounded() {
        assert_eq!(soft_limit(0.0), 0.0);
        assert_eq!(soft_limit(0.5), 0.5);
        assert_eq!(soft_limit(-0.8), -0.8);
        assert!(soft_limit(1.5) < 1.0 && soft_limit(1.5) > 0.9);
        assert!(soft_limit(-100.0) >= -1.0);
        let near = soft_limit(1.0001);
        assert!(near <= 1.0 && near > 0.8);
        assert_eq!(soft_limit(f32::NAN), 0.0);
    }

    #[test]
    fn mono_output_downmixes_stereo_source() {
        let mut mixer = Mixer::new(MixerConfig {
            sample_rate: 48_000,
            channels: 1,
            max_voices: 4,
            master_volume: 1.0,
        });
        // Stereo source: L = 1.0, R = 0.0; centered pan -> mono = (1.0*0.7071 + 0)/... *0.5
        let audio = Arc::new(DecodedAudio {
            sample_rate: 48_000,
            channels: 2,
            samples: [1.0f32, 0.0].repeat(16),
        });
        assert!(mixer.play(voice(1), audio));
        let mut out = vec![0.0f32; 16];
        mixer.render(&mut out);
        let expected = 0.5 * FRAC_1_SQRT_2;
        for s in &out {
            assert!((*s - expected).abs() < 1e-5, "mono = {s}");
        }
    }

    #[test]
    fn invalid_parameters_use_defaults() {
        let mixer = Mixer::new(MixerConfig {
            sample_rate: 48_000,
            channels: 0,
            max_voices: 4,
            master_volume: f32::NAN,
        });
        assert_eq!(mixer.config().channels, 2);
        assert_eq!(mixer.master_volume(), 1.0);

        let mut mixer = stereo_mixer(4);
        mixer.set_listener(ListenerPose {
            position: [1.0, 2.0, 3.0],
            forward: [0.0, 0.0, 0.0],
        });
        assert_eq!(mixer.listener().forward, [0.0, 0.0, 1.0]);
    }

    /// Plan 73 A2: a one-shot voice whose last sample lands exactly on the end
    /// of the block finishes in that block (one VoiceFinished event, slot
    /// freed), independent of the block size.
    #[test]
    fn exact_end_of_block_finishes_the_voice_in_the_same_block() {
        for (rate, src_frames) in [(48_000u32, 480usize), (24_000, 240), (44_100, 441)] {
            let audio = const_audio(rate, 1, src_frames, 0.25);
            // Output frames needed to consume the source exactly (48 kHz out).
            let out_frames = src_frames * 48_000 / rate as usize;
            // One render of the exact source length: the voice is finished now,
            // frees its slot and reports exactly one finish event.
            let mut m = stereo_mixer(4);
            assert!(m.play(voice(1), Arc::clone(&audio)));
            let mut out = vec![0.0f32; out_frames * 2];
            m.render(&mut out);
            assert_eq!(m.voice_count(), 0, "rate {rate}: slot freed");
            assert_eq!(
                m.pop_event(),
                Some(AudioEvent::VoiceFinished { voice: VoiceId(1) }),
                "rate {rate}: exactly one finish"
            );
            assert_eq!(m.pop_event(), None);
            assert!(out[0] > 0.0, "rate {rate}: first sample carries signal");
            // One output sample short: the voice is still active after the block.
            let mut m2 = stereo_mixer(4);
            assert!(m2.play(voice(1), Arc::clone(&audio)));
            let mut short = vec![0.0f32; (out_frames - 1) * 2];
            m2.render(&mut short);
            assert_eq!(
                m2.voice_count(),
                1,
                "rate {rate}: still active one sample early"
            );
            assert_eq!(m2.pop_event(), None);
        }
    }
}
