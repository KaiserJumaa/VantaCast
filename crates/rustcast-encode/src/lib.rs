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
    GpuDirectH264Encoder, GpuOverlaySpec, GpuOverlayUpload, GpuPrivacyFrame, GpuVideoRect,
    is_foreground_window_in_allowlist, is_foreground_window_matching,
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

/// Windows 10/11 High-Resolution Waitable Timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`)
/// adapted from OBS Studio 31 & Sunshine for sub-millisecond frame pacing (~0.2 ms accuracy)
/// WITHOUT globally raising the OS system timer tick via `timeBeginPeriod(1)`.
pub struct HighResTimer {
    handle: windows::Win32::Foundation::HANDLE,
}

unsafe impl Send for HighResTimer {}

impl HighResTimer {
    pub fn new() -> Option<Self> {
        use windows::Win32::System::Threading::{
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW,
        };
        const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
        let h = unsafe {
            CreateWaitableTimerExW(
                None,
                windows::core::PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
            .ok()?
        };
        if h.is_invalid() {
            return None;
        }
        Some(Self { handle: h })
    }

    /// Sleeps accurately for `dur` (falls back gracefully to `std::thread::sleep` if needed).
    pub fn sleep(&self, dur: std::time::Duration) {
        use windows::Win32::System::Threading::{SetWaitableTimer, WaitForSingleObject};
        if dur.is_zero() {
            return;
        }
        // Negative 100-nanosecond units = relative due time
        let hns = -((dur.as_nanos() / 100).clamp(1, i64::MAX as u128) as i64);
        unsafe {
            if SetWaitableTimer(self.handle, &hns, 0, None, None, false).is_ok() {
                let _ = WaitForSingleObject(self.handle, 500);
            } else {
                std::thread::sleep(dur);
            }
        }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.handle);
        }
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
