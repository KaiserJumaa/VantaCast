//! Windows Graphics Capture (WGC) session management and source thumbnails for RustCast.

pub mod thumbnail;

pub use thumbnail::{
    THUMB_HEIGHT, THUMB_WIDTH, ThumbnailImage, capture_monitor_thumbnail, capture_window_thumbnail,
};

use rustcast_core::{CaptureSource, FrameProducer, VideoFrame};
use std::ffi::c_void;
use std::time::{Duration, Instant};
use thiserror::Error;
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

/// Metadata for a capturable top-level Windows application/game window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowTarget {
    pub hwnd: isize,
    pub title: String,
    pub process_name: String,
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("pixel buffer length ({0}) is not a multiple of 4 bytes")]
    InvalidPixelBufferLength(usize),

    #[error("monitor index {0} is out of range")]
    InvalidMonitorIndex(usize),

    #[error("window handle {0} is no longer valid")]
    InvalidWindowHandle(isize),

    #[error("failed to enumerate monitors: {0}")]
    MonitorEnumeration(String),

    #[error("failed to enumerate windows: {0}")]
    WindowEnumeration(String),

    #[error("failed to start capture session: {0}")]
    StartFailed(String),

    #[error("capture frame error: {0}")]
    FrameFailed(String),
}

/// Returns true if a window title should appear in the Window Capture picker.
pub fn should_include_window_title(title: &str) -> bool {
    let trimmed = title.trim();
    !trimmed.is_empty()
        && trimmed != "RustCast"
        && trimmed != "VantaCast"
        && trimmed != "VantaCast Chat HUD"
        && trimmed != "Program Manager"
}

/// Lists capturable top-level Windows apps and games.
pub fn list_windows() -> Result<Vec<WindowTarget>, CaptureError> {
    let windows = Window::enumerate().map_err(|e| CaptureError::WindowEnumeration(e.to_string()))?;
    let mut targets = Vec::new();
    for win in windows {
        if !win.is_valid() {
            continue;
        }
        let Ok(title) = win.title() else { continue };
        if !should_include_window_title(&title) {
            continue;
        }
        let process_name = win.process_name().unwrap_or_default();
        targets.push(WindowTarget {
            hwnd: win.as_raw_hwnd() as isize,
            title,
            process_name,
        });
    }
    targets.sort_by_key(|a| a.title.to_lowercase());
    Ok(targets)
}

/// Converts packed BGRA8 pixel bytes into RGBA8, reusing `dst` with zero inner bounds checks.
pub fn convert_bgra_to_rgba(src: &[u8], dst: &mut Vec<u8>) -> Result<(), CaptureError> {
    if !src.len().is_multiple_of(4) {
        return Err(CaptureError::InvalidPixelBufferLength(src.len()));
    }
    dst.resize(src.len(), 0);
    let (src_chunks, _) = src.as_chunks::<4>();
    let (dst_chunks, _) = dst.as_chunks_mut::<4>();
    for (s, d) in src_chunks.iter().zip(dst_chunks.iter_mut()) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
    }
    Ok(())
}

/// Lists active Windows monitors available for capture.
pub fn list_monitors() -> Result<Vec<CaptureSource>, CaptureError> {
    let monitors = Monitor::enumerate()
        .map_err(|e| CaptureError::MonitorEnumeration(e.to_string()))?;

    let mut sources = Vec::with_capacity(monitors.len());
    for (idx, monitor) in monitors.into_iter().enumerate() {
        let width = monitor.width().unwrap_or(0);
        let height = monitor.height().unwrap_or(0);
        if width == 0 || height == 0 {
            continue;
        }
        let id = monitor
            .device_name()
            .unwrap_or_else(|_| format!("DISPLAY{}", idx + 1));
        let raw_name = monitor.name().unwrap_or_default();
        let name = if raw_name.trim().is_empty() {
            format!("Display {} ({}x{})", idx + 1, width, height)
        } else {
            format!("{} ({}x{})", raw_name.trim(), width, height)
        };
        let refresh_rate_hz = monitor.refresh_rate().unwrap_or(60);

        sources.push(CaptureSource {
            id,
            name,
            width,
            height,
            refresh_rate_hz,
        });
    }

    Ok(sources)
}

struct MonitorCaptureHandler {
    producer: FrameProducer,
    scratch: Vec<u8>,
}

impl GraphicsCaptureApiHandler for MonitorCaptureHandler {
    type Flags = FrameProducer;
    type Error = CaptureError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            producer: ctx.flags,
            scratch: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        // Gaming Mode: skip staging copy completely so preview work costs 0% GPU/CPU.
        if self.producer.is_preview_paused() {
            return Ok(());
        }

        let captured_at = Instant::now();
        let width = frame.width();
        let height = frame.height();

        let buffer = frame
            .buffer()
            .map_err(|e| CaptureError::FrameFailed(e.to_string()))?;
        let packed = buffer.as_nopadding_buffer(&mut self.scratch);

        let mut rgba = self.producer.take_recycled_buffer();
        rgba.extend_from_slice(packed);

        let video_frame = VideoFrame {
            width,
            height,
            rgba,
            captured_at,
        };
        self.producer.publish(video_frame);
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        tracing::info!("Windows Graphics Capture target closed");
        Ok(())
    }
}

/// Handle to a running background Windows Graphics Capture session.
pub struct CaptureSession {
    control: Option<CaptureControl<MonitorCaptureHandler, CaptureError>>,
}

impl CaptureSession {
    /// Starts capturing the 0-based monitor index from [`list_monitors`].
    pub fn start_monitor(
        monitor_index: usize,
        producer: FrameProducer,
    ) -> Result<Self, CaptureError> {
        let monitors = Monitor::enumerate()
            .map_err(|e| CaptureError::MonitorEnumeration(e.to_string()))?;
        let active: Vec<Monitor> = monitors
            .into_iter()
            .filter(|m| m.width().unwrap_or(0) > 0 && m.height().unwrap_or(0) > 0)
            .collect();

        let monitor = active
            .into_iter()
            .nth(monitor_index)
            .ok_or(CaptureError::InvalidMonitorIndex(monitor_index))?;

        let settings = Settings::new(
            monitor,
            CursorCaptureSettings::WithCursor,
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(Duration::from_millis(16)),
            DirtyRegionSettings::Default,
            ColorFormat::Rgba8,
            producer,
        );

        let control = MonitorCaptureHandler::start_free_threaded(settings)
            .map_err(|e| CaptureError::StartFailed(e.to_string()))?;

        tracing::info!(monitor_index, "Started Windows Graphics Capture monitor session");
        Ok(Self {
            control: Some(control),
        })
    }

    /// Starts capturing a specific top-level Windows app or game by raw `HWND`.
    pub fn start_window(hwnd: isize, producer: FrameProducer) -> Result<Self, CaptureError> {
        if hwnd == 0 {
            return Err(CaptureError::InvalidWindowHandle(hwnd));
        }
        let window = Window::from_raw_hwnd(hwnd as *mut c_void);
        if !window.is_valid() {
            return Err(CaptureError::InvalidWindowHandle(hwnd));
        }

        let settings = Settings::new(
            window,
            CursorCaptureSettings::WithCursor,
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(Duration::from_millis(16)),
            DirtyRegionSettings::Default,
            ColorFormat::Rgba8,
            producer,
        );

        let control = MonitorCaptureHandler::start_free_threaded(settings)
            .map_err(|e| CaptureError::StartFailed(e.to_string()))?;

        tracing::info!(hwnd, "Started Windows Graphics Capture window session");
        Ok(Self {
            control: Some(control),
        })
    }

    /// Returns true while the background capture thread is still active.
    pub fn is_running(&self) -> bool {
        self.control
            .as_ref()
            .map(|c| !c.is_finished())
            .unwrap_or(false)
    }

    /// Gracefully stops the capture thread and joins it.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if let Some(control) = self.control.take()
            && let Err(err) = control.stop()
        {
            tracing::warn!(%err, "Capture thread stop returned error");
        }
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_bgra_to_rgba_swaps_blue_and_red_preserving_alpha() {
        let bgra = [10u8, 20, 30, 255, 1, 2, 3, 128];
        let mut rgba = Vec::new();
        convert_bgra_to_rgba(&bgra, &mut rgba).expect("valid 8-byte buffer");
        assert_eq!(rgba, vec![30, 20, 10, 255, 3, 2, 1, 128]);
    }

    #[test]
    fn convert_bgra_to_rgba_rejects_unaligned_length() {
        let bad = [1u8, 2, 3];
        let mut rgba = vec![99];
        let err = convert_bgra_to_rgba(&bad, &mut rgba).unwrap_err();
        assert!(matches!(err, CaptureError::InvalidPixelBufferLength(3)));
    }

    #[test]
    fn list_monitors_finds_at_least_one_display_with_valid_dimensions() {
        let monitors = list_monitors().expect("monitor enumeration should succeed on Windows");
        assert!(!monitors.is_empty(), "expected at least one active monitor");
        for m in &monitors {
            assert!(!m.name.is_empty());
            assert!(m.width > 0 && m.height > 0);
        }
    }

    #[test]
    fn window_title_filter_excludes_blank_shell_and_self() {
        assert!(!should_include_window_title(""));
        assert!(!should_include_window_title("   "));
        assert!(!should_include_window_title("RustCast"));
        assert!(!should_include_window_title("Program Manager"));
        assert!(should_include_window_title("Valorant"));
        assert!(should_include_window_title("Discord"));
    }

    #[test]
    fn start_window_rejects_null_hwnd() {
        let (tx, _rx) = rustcast_core::LatestFrameMailbox::new();
        let err = CaptureSession::start_window(0, tx).err().expect("null hwnd must fail");
        assert!(matches!(err, CaptureError::InvalidWindowHandle(0)));
    }

    #[test]
    fn list_windows_succeeds_and_returns_valid_non_empty_titles() {
        let windows = list_windows().expect("window enumeration should succeed on Windows");
        for w in &windows {
            assert_ne!(w.hwnd, 0);
            assert!(!w.title.trim().is_empty());
        }
    }
}
