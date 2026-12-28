//! Universal Web Extension / OBS Browser Source URL overlay worker.
//!
//! Brings ANY external web tracker or stream widget URL (Tracker.gg Valorant overlay,
//! StreamElements, Streamlabs, Pulsoid, Spotify Now Playing, custom HTML) onto the
//! RustCast `wgpu` canvas using Windows' built-in Microsoft Edge headless renderer with
//! true transparent PNG alpha (`--default-background-color=00000000`) and ZERO bundled Chromium!

use crate::ExtensionError;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A decoded transparent RGBA frame produced by a web overlay URL.
#[derive(Debug, Clone)]
pub struct WebOverlayFrame {
    pub layer_id: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Validates and normalizes an external overlay URL (`http://` or `https://`).
pub fn validate_overlay_url(raw: &str) -> Result<String, ExtensionError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ExtensionError::InvalidUrl("URL cannot be empty".to_owned()));
    }
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err(ExtensionError::InvalidUrl(
            "URL must start with https:// or http://".to_owned(),
        ));
    }
    if trimmed.contains(['\r', '\n', ' ']) {
        return Err(ExtensionError::InvalidUrl(
            "URL cannot contain spaces or line breaks".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Locates Windows' built-in Microsoft Edge executable (zero bundled browser bloat).
pub fn find_system_edge_exe() -> Option<PathBuf> {
    let candidates = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ];
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
}

/// Opens a clean borderless Edge `--app` window for 60 FPS animated widgets that can be
/// captured directly via RustCast's native Window Capture.
pub fn launch_live_overlay_window(url: &str, width: u32, height: u32) -> Result<(), ExtensionError> {
    let valid_url = validate_overlay_url(url)?;
    let edge = find_system_edge_exe()
        .ok_or_else(|| ExtensionError::Render("Microsoft Edge not found on this PC".to_owned()))?;

    let mut cmd = Command::new(edge);
    cmd.arg(format!("--app={valid_url}"))
        .arg(format!("--window-size={},{}", width.clamp(240, 1920), height.clamp(120, 1080)));
    cmd.spawn()
        .map_err(|e| ExtensionError::Render(format!("failed to launch overlay window: {e}")))?;
    Ok(())
}

/// Background polling worker for one Web Extension / OBS Browser Source URL layer.
pub struct WebOverlayWorker {
    stop_flag: Arc<AtomicBool>,
    refresh_tx: Sender<()>,
    handle: Option<JoinHandle<()>>,
}

impl WebOverlayWorker {
    pub fn start(
        layer_id: u64,
        url: String,
        width: u32,
        height: u32,
        refresh_secs: u32,
        frame_tx: Sender<WebOverlayFrame>,
    ) -> Result<Self, ExtensionError> {
        let valid_url = validate_overlay_url(&url)?;
        let edge = find_system_edge_exe().ok_or_else(|| {
            ExtensionError::Render("Microsoft Edge runtime not found for web overlays".to_owned())
        })?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let (refresh_tx, refresh_rx) = mpsc::channel::<()>();
        let stop_bg = Arc::clone(&stop_flag);

        let w = width.clamp(240, 1920);
        let h = height.clamp(80, 1080);
        let interval = Duration::from_secs(refresh_secs.clamp(5, 300) as u64);

        let handle = thread::Builder::new()
            .name(format!("rustcast-web-ext-{layer_id}"))
            .spawn(move || {
                run_web_overlay_loop(
                    layer_id, edge, valid_url, w, h, interval, frame_tx, refresh_rx, stop_bg,
                );
            })
            .map_err(|e| ExtensionError::Render(e.to_string()))?;

        Ok(Self {
            stop_flag,
            refresh_tx,
            handle: Some(handle),
        })
    }

    /// Triggers an immediate background refresh of this web extension overlay.
    pub fn trigger_refresh(&self) {
        let _ = self.refresh_tx.send(());
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WebOverlayWorker {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_web_overlay_loop(
    layer_id: u64,
    edge_exe: PathBuf,
    url: String,
    width: u32,
    height: u32,
    interval: Duration,
    frame_tx: Sender<WebOverlayFrame>,
    refresh_rx: Receiver<()>,
    stop_flag: Arc<AtomicBool>,
) {
    let cache_dir = PathBuf::from(r"D:\Projects\rustcast\recordings\.web_ext_cache");
    let _ = std::fs::create_dir_all(&cache_dir);

    while !stop_flag.load(Ordering::Acquire) {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let out_png = cache_dir.join(format!("ext_{layer_id}_{stamp}.png"));

        let mut cmd = Command::new(&edge_exe);
        cmd.arg("--headless=new")
            .arg("--disable-gpu")
            .arg("--hide-scrollbars")
            .arg("--default-background-color=00000000")
            .arg("--virtual-time-budget=4000")
            .arg(format!("--window-size={width},{height}"))
            .arg(format!("--screenshot={}", out_png.display()))
            .arg(&url);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        if let Ok(status) = cmd.status()
            && status.success()
            && let Ok(img) = image::open(&out_png)
        {
            let rgba = img.to_rgba8();
            let (iw, ih) = rgba.dimensions();
            let _ = frame_tx.send(WebOverlayFrame {
                layer_id,
                width: iw,
                height: ih,
                rgba: rgba.into_raw(),
            });
        }
        let _ = std::fs::remove_file(&out_png);

        let next_tick = Instant::now() + interval;
        while Instant::now() < next_tick && !stop_flag.load(Ordering::Acquire) {
            if refresh_rx.recv_timeout(Duration::from_millis(200)).is_ok() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_overlay_urls_cleanly() {
        assert_eq!(
            validate_overlay_url("  https://tracker.gg/valorant/overlay/123 ").unwrap(),
            "https://tracker.gg/valorant/overlay/123"
        );
        assert!(validate_overlay_url("http://localhost:8080/widget").is_ok());
        assert!(validate_overlay_url("").is_err());
        assert!(validate_overlay_url("file:///C:/secret.txt").is_err());
        assert!(validate_overlay_url("https://bad url.com").is_err());
    }
}
