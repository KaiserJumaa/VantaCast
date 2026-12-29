//! Core shared data types, timing primitives, and lock-free frame handoff
//! for the RustCast zero-input-delay capture and streaming engine.

pub mod clock;
pub mod mailbox;
pub mod metrics;
pub mod scene;

use std::time::Instant;

pub use clock::{MasterClock, MixedAudioPacket};
pub use mailbox::{FrameConsumer, FrameProducer, GpuSharedFrame, LatestFrameMailbox};
pub use metrics::PipelineMetrics;
pub use scene::{
    CanvasPreset, CanvasTarget, LandscapeResolution, Layer, LayerFitMode, LayerKind,
    LayerTransform, Scene, VerticalResolution,
};

/// Identifier for a capturable video source on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSource {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_rate_hz: u32,
}

/// A single raw RGBA video frame with a monotonic capture timestamp.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// Packed RGBA8 pixel data (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
    /// Monotonic timestamp recorded when the frame was captured.
    pub captured_at: Instant,
}

impl VideoFrame {
    /// Expected byte length for an RGBA8 frame of these dimensions.
    pub fn expected_len(width: u32, height: u32) -> usize {
        (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4)
    }

    /// Returns true if `rgba` matches `width * height * 4` and dimensions are non-zero.
    pub fn is_valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.rgba.len() == Self::expected_len(self.width, self.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_frame_validation_checks_rgba_byte_length() {
        let valid = VideoFrame {
            width: 2,
            height: 2,
            rgba: vec![0; 16],
            captured_at: Instant::now(),
        };
        assert!(valid.is_valid());

        let invalid = VideoFrame {
            width: 2,
            height: 2,
            rgba: vec![0; 12],
            captured_at: Instant::now(),
        };
        assert!(!invalid.is_valid());

        let zero_dim = VideoFrame {
            width: 0,
            height: 10,
            rgba: vec![],
            captured_at: Instant::now(),
        };
        assert!(!zero_dim.is_valid());
    }
}
