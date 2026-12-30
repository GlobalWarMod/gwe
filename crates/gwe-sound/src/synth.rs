//! Procedural placeholder sounds for roles whose sample files are absent
//! (the light test root `D:\Games\GlobalWarRust` ships no gunshot files).
//!
//! These are synthesized in memory once at start-up; they are never a
//! substitute for real weapon samples (the full GlobalWar root has
//! per-weapon `snd_shoot` files) and are logged as synthetic.

use gwe_audio::DecodedAudio;

/// Default sample rate of synthesized sounds when the device rate is unknown.
pub const SYNTH_SAMPLE_RATE: u32 = 44_100;

/// Synthesized gunshot: a short broadband noise burst with a fast exponential
/// decay and a low-frequency thump, peak-normalized to `0.8`.
///
/// `variant` selects a deterministic noise seed so repeated shots differ
/// slightly (no `rand` dependency).
pub fn gunshot(sample_rate: u32, variant: u32) -> DecodedAudio {
    let sr = if sample_rate == 0 {
        SYNTH_SAMPLE_RATE
    } else {
        sample_rate.clamp(8_000, 192_000)
    };
    let frames = (sr as f64 * 0.28).round() as usize;
    let mut samples = Vec::with_capacity(frames);
    let mut state = 0x9E37_79B9u32 ^ variant.wrapping_mul(0x85EB_CA6B);
    let mut low = 0.0f32;
    let mut phase = 0.0f32;
    for i in 0..frames {
        let t = i as f32 / sr as f32;
        // xorshift32 noise in [-1, 1].
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let noise = (state as f32 / u32::MAX as f32) * 2.0 - 1.0;
        // One-pole low-pass opens up after the transient (muzzle crack then body).
        let cutoff = 0.55 * (-t / 0.030).exp() + 0.08;
        low += (noise - low) * cutoff;
        let crack = noise * (-t / 0.018).exp();
        let body = low * (-t / 0.090).exp();
        // 110 Hz thump falling to 70 Hz.
        phase += (110.0 - 40.0 * (t / 0.15).min(1.0)) / sr as f32;
        let thump = (phase * std::f32::consts::TAU).sin() * (-t / 0.055).exp();
        let mut s = 0.55 * crack + 1.25 * body + 0.45 * thump;
        // 2 ms fade-in to avoid a click at the voice start, 10 ms fade-out.
        let fade_in = (t / 0.002).min(1.0);
        let fade_out = ((0.28 - t) / 0.010).clamp(0.0, 1.0);
        s *= fade_in * fade_out;
        samples.push(s);
    }
    let peak = samples.iter().fold(0.0f32, |a, s| a.max(s.abs()));
    if peak > 1e-6 {
        let gain = 0.8 / peak;
        for s in &mut samples {
            *s *= gain;
        }
    }
    DecodedAudio {
        sample_rate: sr,
        channels: 1,
        samples,
    }
}

/// A short moving, band-limited air whistle.
pub fn flyby(variant: u32) -> DecodedAudio {
    let source = gunshot(SYNTH_SAMPLE_RATE, variant);
    let mut low = 0.;
    let mut phase = 0.;
    let samples = source.samples[..5292].iter().enumerate().map(|(i, &noise)| {
        let t = i as f32 / 5292.;
        low += (noise - low) * 0.15;
        let frequency = 3100. + 270. * variant as f32 - 2000. * t;
        phase += frequency * std::f32::consts::TAU / SYNTH_SAMPLE_RATE as f32;
        let envelope = (std::f32::consts::PI * t).sin().powi(2);
        (0.36 * phase.sin() + 0.65 * (noise - low)) * envelope
    }).collect();
    DecodedAudio { samples, ..source }
}

/// A bass-heavy transient with an expanding noise tail.
pub fn blast() -> DecodedAudio {
    let mut audio = gunshot(SYNTH_SAMPLE_RATE, 8);
    let crack = audio.samples.clone();
    let mut rumble = 0.;
    let mut state = 0x80AF_5317u32;
    audio.samples = (0..35_280).map(|i| {
        let t = i as f32 / SYNTH_SAMPLE_RATE as f32;
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let noise = (state as f32 / u32::MAX as f32) * 2. - 1.;
        rumble += (noise - rumble) * 0.035;
        let body = 2.2 * rumble + 0.42 * (std::f32::consts::TAU * (78. - 22. * t) * t).sin();
        (0.65 * crack.get(i).copied().unwrap_or(0.) + body * (-t / 0.19).exp())
            .clamp(-0.75, 0.75) * (t / 0.002).min(1.) * ((0.8 - t) / 0.04).clamp(0., 1.)
    }).collect();
    audio
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gunshot_is_bounded_deterministic_and_different_per_variant() {
        let a = gunshot(44_100, 0);
        let b = gunshot(44_100, 0);
        let c = gunshot(44_100, 1);
        assert_eq!(a, b, "deterministic for one variant");
        assert_ne!(a.samples, c.samples, "variants differ");
        assert_eq!(a.channels, 1);
        assert_eq!(a.sample_rate, 44_100);
        assert!(a.samples.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        assert!((a.peak() - 0.8).abs() < 1e-3, "peak {}", a.peak());
        let d = a.duration_secs();
        assert!((0.2..0.35).contains(&d), "duration {d}");
        // The tail decays to silence (no click at the end).
        assert!(a.samples.last().copied().unwrap_or(1.0).abs() < 1e-3);
    }
}
