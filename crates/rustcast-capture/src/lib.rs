//! Windows Graphics Capture (WGC) session management and source thumbnails for RustCast.

pub mod thumbnail;

pub use thumbnail::{
    THUMB_HEIGHT, THUMB_WIDTH, ThumbnailImage, capture_monitor_thumbnail, capture_window_thumbnail,
};

use rustcast_core::{CaptureSource, FrameProducer, GpuSharedFrame, VideoFrame};
use std::ffi::c_void;
use std::time::{Duration, Instant};
use thiserror::Error;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_RESOURCE_MISC_SHARED, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    ID3D11Device, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIResource};
use windows::core::Interface;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};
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

#[inline]
fn swizzle_bgra_to_rgba_slice(src: &[u8], dst: &mut [u8]) {
    let (src_chunks, _) = src.as_chunks::<4>();
    let (dst_chunks, _) = dst.as_chunks_mut::<4>();
    for (s, d) in src_chunks.iter().zip(dst_chunks.iter_mut()) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = s[3];
    }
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
    /// Persistent 2-slot ping-pong D3D11 CPU staging ring (ONLY used when UI preview is visible).
    staging: [Option<ID3D11Texture2D>; 2],
    staging_size: [u32; 2],
    staging_format: u32,
    slot_ready: [bool; 2],
    slot_captured_at: [Instant; 2],
    write_idx: usize,
    /// Persistent 2-slot ping-pong DXGI Shared Texture ring in VRAM (0.0 MB/s PCIe for GPU-Direct NVENC!).
    shared_ring: [Option<(ID3D11Texture2D, isize)>; 2],
    shared_size: [u32; 2],
    shared_format: u32,
    shared_write_idx: usize,
    shared_seq: u64,
    gpu_prio_set: bool,
    last_copy_at: Instant,
}

impl MonitorCaptureHandler {
    fn ensure_shared_ring(
        &mut self,
        device: &ID3D11Device,
        width: u32,
        height: u32,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(), CaptureError> {
        let fmt_raw = src_desc.Format.0 as u32;
        if self.shared_ring[0].is_some()
            && self.shared_ring[1].is_some()
            && self.shared_size == [width, height]
            && self.shared_format == fmt_raw
        {
            return Ok(());
        }

        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: src_desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
        };

        let make_shared = || -> Result<(ID3D11Texture2D, isize), CaptureError> {
            let mut out: Option<ID3D11Texture2D> = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut out)) }.map_err(|e| {
                CaptureError::FrameFailed(format!("CreateTexture2D shared: {e}"))
            })?;
            let tex = out.ok_or_else(|| {
                CaptureError::FrameFailed("CreateTexture2D shared returned null".to_owned())
            })?;
            let dxgi_res: IDXGIResource = tex.cast().map_err(|e| {
                CaptureError::FrameFailed(format!("IDXGIResource cast: {e}"))
            })?;
            let handle = unsafe { dxgi_res.GetSharedHandle() }.map_err(|e| {
                CaptureError::FrameFailed(format!("GetSharedHandle: {e}"))
            })?;
            Ok((tex, handle.0 as isize))
        };

        self.shared_ring = [Some(make_shared()?), Some(make_shared()?)];
        self.shared_size = [width, height];
        self.shared_format = fmt_raw;
        self.shared_write_idx = 0;
        Ok(())
    }
    fn ensure_staging_ring(
        &mut self,
        device: &ID3D11Device,
        width: u32,
        height: u32,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(), CaptureError> {
        let fmt_raw = src_desc.Format.0 as u32;
        if self.staging[0].is_some()
            && self.staging[1].is_some()
            && self.staging_size == [width, height]
            && self.staging_format == fmt_raw
        {
            return Ok(());
        }

        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: src_desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };

        let make_tex = || -> Result<ID3D11Texture2D, CaptureError> {
            let mut out: Option<ID3D11Texture2D> = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut out)) }
                .map_err(|e| CaptureError::FrameFailed(format!("CreateTexture2D staging: {e}")))?;
            out.ok_or_else(|| CaptureError::FrameFailed("CreateTexture2D returned null".to_owned()))
        };

        self.staging = [Some(make_tex()?), Some(make_tex()?)];
        self.staging_size = [width, height];
        self.staging_format = fmt_raw;
        self.slot_ready = [false, false];
        self.write_idx = 0;
        Ok(())
    }
}

impl GraphicsCaptureApiHandler for MonitorCaptureHandler {
    type Flags = FrameProducer;
    type Error = CaptureError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        // Run WGC staging thread at BELOW_NORMAL so Windows never preempts Valorant's game threads!
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
        let now = Instant::now();
        Ok(Self {
            producer: ctx.flags,
            staging: [None, None],
            staging_size: [0, 0],
            staging_format: 0,
            slot_ready: [false, false],
            slot_captured_at: [now, now],
            write_idx: 0,
            shared_ring: [None, None],
            shared_size: [0, 0],
            shared_format: 0,
            shared_write_idx: 0,
            shared_seq: 0,
            gpu_prio_set: false,
            last_copy_at: now - Duration::from_secs(1),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let preview_paused = self.producer.is_preview_paused();
        let gpu_direct = self.producer.is_gpu_direct_active();

        // Completely idle in Gaming Mode with no GPU-Direct stream -> 0% GPU / 0% CPU!
        if preview_paused && !gpu_direct {
            return Ok(());
        }

        // Pace capture copies to target FPS (halves GPU work when streaming at 30 FPS)
        let min_ms = self.producer.min_interval_ms() as u64;
        let captured_at = Instant::now();
        if captured_at.saturating_duration_since(self.last_copy_at) < Duration::from_millis(min_ms)
        {
            return Ok(());
        }
        self.last_copy_at = captured_at;
        let width = frame.width();
        let height = frame.height();
        if width == 0 || height == 0 {
            return Ok(());
        }

        let device = frame.device();
        if !self.gpu_prio_set {
            self.gpu_prio_set = true;
            // Lower WGC's D3D11 GPU scheduling priority to minimum (-7) so HAGS / NVIDIA
            // never preempts Valorant's draw calls for VantaCast's capture copy!
            if let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() {
                unsafe {
                    let _ = dxgi_dev.SetGPUThreadPriority(-7);
                }
            }
        }
        let context = frame.device_context();
        let src_desc = *frame.desc();
        let copy_w = width.min(src_desc.Width);
        let copy_h = height.min(src_desc.Height);
        if copy_w == 0 || copy_h == 0 {
            return Ok(());
        }
        let src_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: copy_w,
            bottom: copy_h,
            back: 1,
        };

        // ZERO-COPY GPU-DIRECT FAST PATH (0.0 MB/s PCIe, 0% CPU):
        // Uses `CopySubresourceRegion` with exact content bounds `[0..copy_w, 0..copy_h]` so
        // mid-stream resolution switches (e.g. 1920x1080 <-> 1440x1080 Valorant stretched) NEVER
        // fail silently or include stale WGC pool borders!
        if gpu_direct {
            self.ensure_shared_ring(device, copy_w, copy_h, &src_desc)?;
            let s_idx = self.shared_write_idx;
            if let Some((dst_shared, handle_raw)) = &self.shared_ring[s_idx] {
                unsafe {
                    context.CopySubresourceRegion(
                        dst_shared,
                        0,
                        0,
                        0,
                        0,
                        frame.as_raw_texture(),
                        0,
                        Some(&src_box),
                    );
                    context.Flush();
                }
                self.shared_seq = self.shared_seq.wrapping_add(1);
                self.producer.publish_gpu_shared(GpuSharedFrame {
                    shared_handle: *handle_raw,
                    width: copy_w,
                    height: copy_h,
                    seq: self.shared_seq,
                    captured_at,
                });
                self.shared_write_idx = 1 - s_idx;
            }
        }

        // When tabbed into Valorant (Auto-Gaming Mode), skip 8.3 MB CPU staging completely!
        if preview_paused {
            return Ok(());
        }

        self.ensure_staging_ring(device, copy_w, copy_h, &src_desc)?;
        let width = copy_w;
        let height = copy_h;

        let write_idx = self.write_idx;
        let read_idx = 1 - write_idx;

        // 1. Harvest the previous frame from `staging[read_idx]` FIRST (flushed ~16ms ago).
        //    Try zero-stall DO_NOT_WAIT first; fall back to normal Map only if >45ms old.
        if self.slot_ready[read_idx]
            && let Some(read_tex) = &self.staging[read_idx]
        {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let mut map_res = unsafe {
                context.Map(
                    read_tex,
                    0,
                    D3D11_MAP_READ,
                    D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                    Some(&mut mapped),
                )
            };
            if map_res.is_err()
                && self.slot_captured_at[read_idx].elapsed() >= Duration::from_millis(45)
            {
                map_res =
                    unsafe { context.Map(read_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) };
            }
            if map_res.is_ok() && !mapped.pData.is_null() {
                let row_bytes = (width as usize) * 4;
                let pitch = mapped.RowPitch as usize;
                let h = height as usize;
                let total_bytes = row_bytes * h;
                let mut rgba = self.producer.take_recycled_buffer();
                rgba.clear();
                rgba.reserve(total_bytes);

                unsafe {
                    let src_ptr = mapped.pData as *const u8;
                    let dst_ptr = rgba.as_mut_ptr();
                    if pitch == row_bytes {
                        let src_slice = std::slice::from_raw_parts(src_ptr, total_bytes);
                        let dst_slice = std::slice::from_raw_parts_mut(dst_ptr, total_bytes);
                        swizzle_bgra_to_rgba_slice(src_slice, dst_slice);
                        rgba.set_len(total_bytes);
                    } else if pitch > row_bytes {
                        for y in 0..h {
                            let src_row = std::slice::from_raw_parts(src_ptr.add(y * pitch), row_bytes);
                            let dst_row =
                                std::slice::from_raw_parts_mut(dst_ptr.add(y * row_bytes), row_bytes);
                            swizzle_bgra_to_rgba_slice(src_row, dst_row);
                        }
                        rgba.set_len(total_bytes);
                    }
                    context.Unmap(read_tex, 0);
                }

                if rgba.len() == row_bytes * h {
                    let video_frame = VideoFrame {
                        width,
                        height,
                        rgba,
                        captured_at: self.slot_captured_at[read_idx],
                    };
                    self.producer.publish(video_frame);
                }
                self.slot_ready[read_idx] = false;
            }
        }

        // 2. Enqueue async GPU DMA copy into a FREE slot and Flush() so the GPU executes it
        //    asynchronously without stalling Valorant!
        let target_slot = if !self.slot_ready[write_idx] {
            Some(write_idx)
        } else if !self.slot_ready[read_idx] {
            Some(read_idx)
        } else {
            None
        };
        if let Some(slot) = target_slot
            && let Some(dst_tex) = &self.staging[slot]
        {
            unsafe {
                context.CopySubresourceRegion(
                    dst_tex,
                    0,
                    0,
                    0,
                    0,
                    frame.as_raw_texture(),
                    0,
                    Some(&src_box),
                );
                context.Flush();
            }
            self.slot_ready[slot] = true;
            self.slot_captured_at[slot] = captured_at;
            self.write_idx = 1 - slot;
        }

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

        let min_ms = producer.min_interval_ms() as u64;
        let settings = Settings::new(
            monitor,
            CursorCaptureSettings::WithCursor,
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(Duration::from_millis(min_ms)),
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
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

        let min_ms = producer.min_interval_ms() as u64;
        let settings = Settings::new(
            window,
            CursorCaptureSettings::WithCursor,
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(Duration::from_millis(min_ms)),
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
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

    #[test]
    fn live_monitor_capture_delivers_frames_via_ping_pong_staging() {
        let (producer, consumer) = rustcast_core::LatestFrameMailbox::new();
        let session = CaptureSession::start_monitor(0, producer).expect("monitor 0 capture starts");
        let deadline = Instant::now() + Duration::from_millis(1200);
        let mut received = 0usize;
        while Instant::now() < deadline && received < 3 {
            if let Some(frame) = consumer.take_latest() {
                assert!(frame.width > 0 && frame.height > 0);
                assert_eq!(
                    frame.rgba.len(),
                    (frame.width as usize) * (frame.height as usize) * 4
                );
                consumer.recycle_buffer(frame.rgba);
                received += 1;
            } else {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        session.stop();
        assert!(
            received >= 1,
            "ping-pong D3D11 staging ring must deliver live frames without stalling or dropping all frames"
        );
    }
}
