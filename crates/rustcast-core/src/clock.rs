//! Shared monotonic A/V master clock and synchronized mixed audio packet types.

use std::sync::Arc;
use std::time::Instant;

/// Synchronized stereo f32 PCM packet produced by the real-time audio mixer.
/// Uses `Arc<[f32]>` so multi-sink fanout (stream + recording + Save Last 30s) is zero-copy.
#[derive(Debug, Clone)]
pub struct MixedAudioPacket {
    /// Presentation timestamp in microseconds since [`MasterClock`] origin.
    pub pts_us: u64,
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved stereo f32 PCM samples (`[-1.0, 1.0]`).
    pub samples: Arc<[f32]>,
}

/// Single monotonic clock shared between video capture, audio mixing, and encoding
/// to keep A/V drift under ±5 ms over long sessions.
#[derive(Debug, Clone, Copy)]
pub struct MasterClock {
    origin: Instant,
}

impl MasterClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    pub fn from_origin(origin: Instant) -> Self {
        Self { origin }
    }

    pub fn now_pts_us(&self) -> u64 {
        self.pts_us_for(Instant::now())
    }

    pub fn pts_us_for(&self, instant: Instant) -> u64 {
        instant.saturating_duration_since(self.origin).as_micros() as u64
    }

    /// Converts an audio frame count at `sample_rate` Hz into exact microseconds without overflow.
    pub fn samples_to_pts_us(frame_count: u64, sample_rate: u32) -> u64 {
        if sample_rate == 0 {
            return 0;
        }
        ((frame_count as u128 * 1_000_000u128) / (sample_rate as u128)) as u64
    }

    /// Signed A/V drift in milliseconds (`audio - video`). Positive means audio leads video.
    pub fn drift_ms(audio_pts_us: u64, video_pts_us: u64) -> f64 {
        (audio_pts_us as i128 - video_pts_us as i128) as f64 / 1000.0
    }
}

impl Default for MasterClock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn pts_us_for_computes_exact_microseconds_from_origin() {
        let t0 = Instant::now();
        let clock = MasterClock::from_origin(t0);
        assert_eq!(clock.pts_us_for(t0), 0);
        assert_eq!(clock.pts_us_for(t0 + Duration::from_millis(250)), 250_000);
    }

    #[test]
    fn samples_to_pts_us_handles_48khz_and_long_sessions_without_overflow() {
        // 960 frames @ 48,000 Hz = exactly 20 ms = 20,000 us
        assert_eq!(MasterClock::samples_to_pts_us(960, 48_000), 20_000);
        // 10 hours @ 48,000 Hz = 1,728,000,000 frames = 36,000,000,000 us
        assert_eq!(
            MasterClock::samples_to_pts_us(48_000 * 3600 * 10, 48_000),
            36_000_000_000
        );
        assert_eq!(MasterClock::samples_to_pts_us(100, 0), 0);
    }

    #[test]
    fn drift_ms_reports_signed_millisecond_difference() {
        assert!((MasterClock::drift_ms(105_000, 100_000) - 5.0).abs() < 1e-6);
        assert!((MasterClock::drift_ms(97_500, 100_000) + 2.5).abs() < 1e-6);
    }
}
