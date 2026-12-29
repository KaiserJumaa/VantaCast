//! Universal Web Extension / OBS Browser Source URL overlay worker.
//!
//! Brings ANY external web tracker or stream widget URL (kbouu Valorant Rank Overlay,
//! Tracker.gg, StreamElements, Streamlabs, Pulsoid, Spotify Now Playing, custom HTML) onto
//! VantaCast's `wgpu` canvas using Windows' system Chromium browser (Edge / Chrome / Brave)
//! in isolated headless mode with true transparent PNG alpha (`--default-background-color=00000000`)
//! and ZERO bundled Chromium bloat.

use crate::ExtensionError;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;

/// A decoded transparent RGBA frame (or render diagnostic error) produced by a web overlay URL.
#[derive(Debug, Clone)]
pub struct WebOverlayFrame {
    pub layer_id: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub error: Option<String>,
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

/// Locates a system Chromium-based browser executable (Edge -> Chrome -> Brave) on any Windows PC.
pub fn find_system_edge_exe() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = vec![
        PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"),
    ];
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let base = PathBuf::from(local_app);
        candidates.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
        candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
        candidates.push(base.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
    }
    candidates.into_iter().find(|p| p.exists())
}

/// Opens a clean borderless `--app` window for 60 FPS animated widgets that can be
/// captured directly via VantaCast's native Window Capture.
pub fn launch_live_overlay_window(url: &str, width: u32, height: u32) -> Result<(), ExtensionError> {
    let valid_url = validate_overlay_url(url)?;
    let browser = find_system_edge_exe().ok_or_else(|| {
        ExtensionError::Render(
            "No Chromium browser (Microsoft Edge, Chrome, or Brave) found on this PC".to_owned(),
        )
    })?;

    let mut cmd = Command::new(browser);
    cmd.arg(format!("--app={valid_url}")).arg(format!(
        "--window-size={},{}",
        width.clamp(240, 1920),
        height.clamp(120, 1080)
    ));
    cmd.spawn()
        .map_err(|e| ExtensionError::Render(format!("failed to launch overlay window: {e}")))?;
    Ok(())
}

/// Background polling worker for one Web Extension / OBS Browser Source URL layer.
pub struct WebOverlayWorker {
    stop_flag: Arc<AtomicBool>,
    game_paused: Arc<AtomicBool>,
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
        Self::start_with_game_pause(
            layer_id,
            url,
            width,
            height,
            refresh_secs,
            frame_tx,
            Arc::new(AtomicBool::new(false)),
        )
    }

    /// Starts a background web overlay worker that pauses automatic headless Chromium spawns
    /// while `game_paused` is `true` (after the initial rank card has rendered) so Valorant never
    /// gets a mid-round CPU stutter! Manual `trigger_refresh()` still works immediately anytime.
    pub fn start_with_game_pause(
        layer_id: u64,
        url: String,
        width: u32,
        height: u32,
        refresh_secs: u32,
        frame_tx: Sender<WebOverlayFrame>,
        game_paused: Arc<AtomicBool>,
    ) -> Result<Self, ExtensionError> {
        let valid_url = validate_overlay_url(&url)?;
        let browser = find_system_edge_exe().ok_or_else(|| {
            ExtensionError::Render(
                "No Edge/Chrome/Brave runtime found for web overlays".to_owned(),
            )
        })?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let (refresh_tx, refresh_rx) = mpsc::channel::<()>();
        let stop_bg = Arc::clone(&stop_flag);
        let pause_bg = Arc::clone(&game_paused);

        let w = width.clamp(240, 1920);
        let h = height.clamp(80, 1080);
        // Clamp auto-refresh to >= 30s so background Chromium never competes with CPU-bound games
        // like Valorant during active rounds (use manual Refresh anytime for instant updates).
        let interval = Duration::from_secs(refresh_secs.clamp(30, 600) as u64);

        let handle = thread::Builder::new()
            .name(format!("rustcast-web-ext-{layer_id}"))
            .spawn(move || {
                run_web_overlay_loop(
                    layer_id, browser, valid_url, w, h, interval, frame_tx, refresh_rx, stop_bg,
                    pause_bg,
                );
            })
            .map_err(|e| ExtensionError::Render(e.to_string()))?;

        Ok(Self {
            stop_flag,
            game_paused,
            refresh_tx,
            handle: Some(handle),
        })
    }

    /// Notifies the worker whether a fullscreen game is currently focused (pauses auto-spawns).
    pub fn set_game_paused(&self, paused: bool) {
        self.game_paused.store(paused, Ordering::Release);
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

/// Returns a portable per-user temp cache folder that works on ANY Windows PC (C:, D:, etc.).
pub fn resolve_web_overlay_cache_dir() -> PathBuf {
    std::env::temp_dir().join("vantacast_web_cache")
}

#[allow(clippy::too_many_arguments)]
fn run_web_overlay_loop(
    layer_id: u64,
    browser_exe: PathBuf,
    url: String,
    width: u32,
    height: u32,
    interval: Duration,
    frame_tx: Sender<WebOverlayFrame>,
    refresh_rx: Receiver<()>,
    stop_flag: Arc<AtomicBool>,
    game_paused: Arc<AtomicBool>,
) {
    let cache_dir = resolve_web_overlay_cache_dir();
    let _ = std::fs::create_dir_all(&cache_dir);
    let pid = std::process::id();
    let profile_dir = cache_dir.join(format!("profile_{pid}_{layer_id}"));
    let _ = std::fs::create_dir_all(&profile_dir);

    let mut reported_error = false;
    let mut has_rendered_once = false;

    while !stop_flag.load(Ordering::Acquire) {
        // After the initial rank card is cached in VRAM, NEVER spawn headless Chromium mid-round
        // while tabbed into Valorant! Refresh immediately as soon as the user tabs out or clicks Refresh.
        if has_rendered_once && game_paused.load(Ordering::Acquire) {
            let mut manual = false;
            while game_paused.load(Ordering::Acquire) && !stop_flag.load(Ordering::Acquire) {
                if refresh_rx.recv_timeout(Duration::from_millis(250)).is_ok() {
                    manual = true;
                    break;
                }
            }
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            if !manual {
                // Brief settle after tabbing out of Valorant
                if refresh_rx.recv_timeout(Duration::from_millis(300)).is_ok() {}
            }
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let out_png = cache_dir.join(format!("ext_{pid}_{layer_id}_{stamp}.png"));

        let mut cmd = Command::new(&browser_exe);
        cmd.arg("--headless=new")
            .arg("--disable-gpu")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-extensions")
            .arg("--disable-background-networking")
            .arg("--disable-sync")
            .arg("--metrics-recording-only")
            .arg("--mute-audio")
            .arg("--renderer-process-limit=1")
            .arg("--disable-background-timer-throttling")
            .arg("--hide-scrollbars")
            .arg("--force-device-scale-factor=1")
            .arg("--default-background-color=00000000")
            .arg("--run-all-compositor-stages-before-draw")
            .arg("--virtual-time-budget=6000")
            .arg(format!("--user-data-dir={}", profile_dir.display()))
            .arg(format!("--window-size={width},{height}"))
            .arg(format!("--screenshot={}", out_png.display()))
            .arg(&url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS);

        let mut succeeded = false;
        match cmd.status() {
            Ok(status) if status.success() => {
                if let Ok(img) = image::open(&out_png) {
                    let rgba = img.to_rgba8();
                    let (iw, ih) = rgba.dimensions();
                    let _ = frame_tx.send(WebOverlayFrame {
                        layer_id,
                        width: iw,
                        height: ih,
                        rgba: rgba.into_raw(),
                        error: None,
                    });
                    succeeded = true;
                    has_rendered_once = true;
                    reported_error = false;
                } else if !reported_error {
                    reported_error = true;
                    let _ = frame_tx.send(WebOverlayFrame {
                        layer_id,
                        width: 0,
                        height: 0,
                        rgba: Vec::new(),
                        error: Some(
                            "Web overlay browser exited without producing a frame — retrying..."
                                .to_owned(),
                        ),
                    });
                }
            }
            Ok(status) => {
                if !reported_error {
                    reported_error = true;
                    let _ = frame_tx.send(WebOverlayFrame {
                        layer_id,
                        width: 0,
                        height: 0,
                        rgba: Vec::new(),
                        error: Some(format!(
                            "Web overlay renderer returned exit code {:?} — retrying...",
                            status.code()
                        )),
                    });
                }
            }
            Err(err) => {
                if !reported_error {
                    reported_error = true;
                    let _ = frame_tx.send(WebOverlayFrame {
                        layer_id,
                        width: 0,
                        height: 0,
                        rgba: Vec::new(),
                        error: Some(format!("Failed to launch overlay browser: {err}")),
                    });
                }
            }
        }
        let _ = std::fs::remove_file(&out_png);

        // Retry quickly (3s) if first capture failed, otherwise use normal refresh interval
        let wait_dur = if succeeded {
            interval
        } else {
            Duration::from_secs(3)
        };
        let next_tick = Instant::now() + wait_dur;
        while Instant::now() < next_tick && !stop_flag.load(Ordering::Acquire) {
            if refresh_rx.recv_timeout(Duration::from_millis(200)).is_ok() {
                break;
            }
        }
    }

    let _ = std::fs::remove_dir_all(&profile_dir);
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

    #[test]
    fn portable_cache_dir_lives_under_os_temp_dir() {
        let dir = resolve_web_overlay_cache_dir();
        assert!(dir.starts_with(std::env::temp_dir()));
    }
}
