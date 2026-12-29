//! Hardware video (NVIDIA NVENC / AMD AMF / Intel QuickSync) and AAC audio encoding
//! via Windows Media Foundation for RustCast.

pub mod convert;
pub mod gpu_direct;
pub mod h264;
pub mod live_encoder;
pub mod mf_writer;
pub mod sample_pool;

pub use convert::{f32_pcm_to_i16_le, pack_u64, rgba_to_nv12};
pub use gpu_direct::{
    GpuDirectH264Encoder, GpuOverlaySpec, GpuOverlayUpload, GpuVideoRect,
    is_foreground_window_matching,
};
pub use h264::{
    annex_b_to_avcc, annex_b_to_avcc_into, build_aac_audio_specific_config,
    build_avc_decoder_config, extract_sps_pps, is_keyframe_annex_b, parse_annex_b_nals,
};
pub use live_encoder::{EncodedAudioPacket, EncodedVideoPacket, LiveAacEncoder, LiveH264Encoder};
pub use mf_writer::{Mp4EncoderConfig, Mp4HardwareWriter, detect_hardware_h264_encoder};

/// Drops the calling worker thread to `THREAD_PRIORITY_BELOW_NORMAL` so Windows's scheduler
/// never lets background video/audio encoding steal CPU cores from competitive games (Valorant).
pub fn lower_current_thread_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

use thiserror::Error;

#[derive(Debug, Error)]
pub enum EncodeError {
    #[error("video dimensions {width}x{height} must be non-zero and even")]
    InvalidDimensions { width: u32, height: u32 },

    #[error("invalid frame buffer length: expected {expected}, got {actual}")]
    InvalidFrameBuffer { expected: usize, actual: usize },

    #[error("I/O error: {0}")]
    Io(String),

    #[error("Windows Media Foundation error: {0}")]
    MediaFoundation(String),
}
