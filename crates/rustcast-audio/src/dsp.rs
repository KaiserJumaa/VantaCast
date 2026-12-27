//! Zero-allocation real-time audio DSP primitives: Noise Gate and Soft Limiter.

/// Soft-clips a floating-point PCM sample so summed tracks never harsh-clip past `[-1.0, 1.0]`.
/// Remains completely linear (transparent) inside `[-0.85, 0.85]`.
pub fn soft_clip_f32(sample: f32) -> f32 {
    if !sample.is_finite() {
        return 0.0;
    }
    const KNEE: f32 = 0.85;
    let abs = sample.abs();
    if abs <= KNEE {
        sample
    } else {
        let excess = (abs - KNEE) / (1.0 - KNEE);
        let shaped = KNEE + (1.0 - KNEE) * excess.tanh();
        shaped.copysign(sample).clamp(-1.0, 1.0)
    }
}

/// Converts decibels (e.g. `-38.0`) into linear amplitude (`0.0..=1.0`).
pub fn db_to_linear(db: f32) -> f32 {
    10.0f32.powf(db / 20.0)
}

/// Smooth attack/hold/release noise gate for microphones (silences fan hum & light background noise).
#[derive(Debug, Clone)]
pub struct NoiseGate {
    threshold_linear: f32,
    hold_frames: usize,
    hold_remaining: usize,
    attack_step: f32,
    release_step: f32,
    envelope: f32,
}

impl NoiseGate {
    /// Creates a new noise gate tuned for 48 kHz speech (`threshold_db` e.g. `-38.0`).
    pub fn new(sample_rate: u32, threshold_db: f32) -> Self {
        let sr = sample_rate.max(1) as f32;
        // 5 ms fast attack so first consonant is never clipped; 120 ms hold; 90 ms smooth release
        let attack_frames = (sr * 0.005).max(1.0);
        let release_frames = (sr * 0.090).max(1.0);
        let hold_frames = (sr * 0.120) as usize;

        Self {
            threshold_linear: db_to_linear(threshold_db),
            hold_frames,
            hold_remaining: 0,
            attack_step: 1.0 / attack_frames,
            release_step: 1.0 / release_frames,
            envelope: 0.0,
        }
    }

    pub fn set_threshold_db(&mut self, threshold_db: f32) {
        self.threshold_linear = db_to_linear(threshold_db);
    }

    /// Processes interleaved stereo `f32` PCM samples in-place with zero allocations.
    pub fn process_stereo_interleaved(&mut self, samples: &mut [f32]) {
        let (frames, _) = samples.as_chunks_mut::<2>();
        for frame in frames {
            let level = frame[0].abs().max(frame[1].abs());
            if level >= self.threshold_linear {
                self.hold_remaining = self.hold_frames;
                self.envelope = (self.envelope + self.attack_step).min(1.0);
            } else if self.hold_remaining > 0 {
                self.hold_remaining -= 1;
                self.envelope = (self.envelope + self.attack_step).min(1.0);
            } else {
                self.envelope = (self.envelope - self.release_step).max(0.0);
            }

            frame[0] *= self.envelope;
            frame[1] *= self.envelope;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_clip_is_transparent_below_knee_and_bounded_above_one() {
        assert!((soft_clip_f32(0.5) - 0.5).abs() < 1e-6);
        assert!((soft_clip_f32(-0.8) - (-0.8)).abs() < 1e-6);
        let clipped = soft_clip_f32(2.5);
        assert!(clipped > 0.85 && clipped <= 1.0, "got {}", clipped);
        assert_eq!(soft_clip_f32(f32::NAN), 0.0);
    }

    #[test]
    fn noise_gate_attenuates_quiet_hum_and_opens_on_voice() {
        let mut gate = NoiseGate::new(48_000, -36.0);
        // -50 dB background hum (~0.003) should stay silenced
        let mut hum = vec![0.003f32; 960 * 2];
        gate.process_stereo_interleaved(&mut hum);
        assert!(hum.iter().all(|&s| s.abs() < 1e-5));

        // -12 dB speech (~0.25) should open the gate rapidly within 5 ms (240 frames)
        let mut speech = vec![0.25f32; 960 * 2];
        gate.process_stereo_interleaved(&mut speech);
        let tail = speech[speech.len() - 1];
        assert!((tail - 0.25).abs() < 1e-4, "expected open gate, got {}", tail);
    }

    #[test]
    fn noise_gate_closes_smoothly_after_hold_expires() {
        let mut gate = NoiseGate::new(48_000, -36.0);
        let mut speech = vec![0.3f32; 480 * 2];
        gate.process_stereo_interleaved(&mut speech);

        // 300 ms of quiet floor after speech -> past 120ms hold + 90ms release -> closed
        let mut silence = vec![0.002f32; (48_000 * 3 / 10) * 2];
        gate.process_stereo_interleaved(&mut silence);
        assert!(silence[silence.len() - 1].abs() < 1e-5);
    }
}
