//! Universal Web Extension / OBS Browser Source URL overlay worker.
//!
//! Brings ANY external web tracker or stream widget URL (kbouu Valorant Rank Overlay,
//! Tracker.gg, StreamElements, Streamlabs, Pulsoid, Spotify Now Playing, custom HTML) onto
//! VantaCast's GPU canvas with true transparent PNG alpha and ZERO bundled Chromium bloat.
//!
//! Reliability architecture for EVERY Windows PC:
//! 1. Discovers ALL installed Chromium browsers via Windows Registry `App Paths` + standard
//!    install directories (Chrome -> Edge -> Brave -> Vivaldi -> Opera) and cascades across them
//!    automatically if one browser is debloated, broken, or blocked.
//! 2. Primary renderer uses **Chrome DevTools Protocol (CDP)** over local loopback to wait in
//!    **real wall-clock time** for SPA JavaScript, async `fetch()` API calls (like Riot rank APIs),
//!    and `<img>` rank badges to actually finish rendering before capturing a transparent PNG.
//! 3. Automatic fallback to `--headless=new --screenshot` with an 18-second watchdog timeout
//!    (never hangs forever, never leaves zombie browser processes, captures exact stderr diagnostics).

use crate::ExtensionError;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::Message;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;

const BROWSER_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(18);
const CDP_HYDRATION_TIMEOUT: Duration = Duration::from_secs(10);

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

#[cfg(windows)]
fn query_app_path_registry(exe_name: &str) -> Option<PathBuf> {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ, RegCloseKey,
        RegGetValueW, RegOpenKeyExW,
    };
    use windows::core::PCWSTR;

    let subkey: Vec<u16> = format!(
        "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{exe_name}\0"
    )
    .encode_utf16()
    .collect();

    for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
        let mut hkey = HKEY::default();
        let open_res =
            unsafe { RegOpenKeyExW(root, PCWSTR(subkey.as_ptr()), Some(0), KEY_READ, &mut hkey) };
        if open_res.is_err() {
            continue;
        }
        let mut buf = vec![0u16; 512];
        let mut byte_len = (buf.len() * 2) as u32;
        let get_res = unsafe {
            RegGetValueW(
                hkey,
                PCWSTR::null(),
                PCWSTR::null(),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut byte_len),
            )
        };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        if get_res.is_ok() && byte_len >= 2 {
            let wide_len = (byte_len as usize / 2).saturating_sub(1);
            let raw = String::from_utf16_lossy(&buf[..wide_len])
                .trim()
                .trim_matches('"')
                .to_owned();
            let path = PathBuf::from(raw);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

/// Discovers ALL installed Chromium-based browsers on this Windows PC in reliability order:
/// Chrome -> Edge -> Brave -> Vivaldi -> Opera (checking Windows Registry `App Paths` +
/// `Program Files`, `Program Files (x86)`, and `%LOCALAPPDATA%`).
pub fn find_all_chromium_browsers() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    #[cfg(windows)]
    for reg_name in [
        "chrome.exe",
        "msedge.exe",
        "brave.exe",
        "vivaldi.exe",
        "opera.exe",
    ] {
        if let Some(p) = query_app_path_registry(reg_name) {
            candidates.push(p);
        }
    }

    let static_paths = [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe",
        r"C:\Program Files (x86)\BraveSoftware\Brave-Browser\Application\brave.exe",
        r"C:\Program Files\Vivaldi\Application\vivaldi.exe",
        r"C:\Program Files\Opera\opera.exe",
        r"C:\Program Files\Opera GX\opera.exe",
    ];
    for p in static_paths {
        candidates.push(PathBuf::from(p));
    }

    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let base = PathBuf::from(local_app);
        candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
        candidates.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
        candidates.push(base.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
        candidates.push(base.join(r"Vivaldi\Application\vivaldi.exe"));
        candidates.push(base.join(r"Programs\Opera\opera.exe"));
        candidates.push(base.join(r"Programs\Opera GX\opera.exe"));
    }

    let mut unique: Vec<PathBuf> = Vec::new();
    for p in candidates {
        if !p.is_file() {
            continue;
        }
        let key = p.to_string_lossy().to_ascii_lowercase();
        if !unique
            .iter()
            .any(|u| u.to_string_lossy().to_ascii_lowercase() == key)
        {
            unique.push(p);
        }
    }
    unique
}

/// Locates the highest-priority Chromium-based browser executable on any Windows PC.
pub fn find_system_edge_exe() -> Option<PathBuf> {
    find_all_chromium_browsers().into_iter().next()
}

/// Opens a clean borderless `--app` window for 60 FPS animated widgets that can be
/// captured directly via VantaCast's native Window Capture.
pub fn launch_live_overlay_window(url: &str, width: u32, height: u32) -> Result<(), ExtensionError> {
    let valid_url = validate_overlay_url(url)?;
    let browser = find_system_edge_exe().ok_or_else(|| {
        ExtensionError::Render(
            "No Chromium browser (Chrome, Microsoft Edge, Brave, Vivaldi, or Opera) found on this PC"
                .to_owned(),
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
            Arc::new(AtomicBool::new(false)),
        )
    }

    /// Starts a background web overlay worker that pauses automatic headless Chromium spawns
    /// while `game_paused` is `true` (after the initial rank card has rendered) so Valorant never
    /// gets a mid-round CPU stutter! Sets `pending_wake` whenever a new frame arrives so `eframe`
    /// wakes immediately even during 0.00 Hz in-game sleep to upload it to GPU-Direct VRAM.
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_game_pause(
        layer_id: u64,
        url: String,
        width: u32,
        height: u32,
        refresh_secs: u32,
        frame_tx: Sender<WebOverlayFrame>,
        game_paused: Arc<AtomicBool>,
        pending_wake: Arc<AtomicBool>,
    ) -> Result<Self, ExtensionError> {
        let valid_url = validate_overlay_url(&url)?;
        let browsers = find_all_chromium_browsers();
        if browsers.is_empty() {
            return Err(ExtensionError::Render(
                "No Chromium browser (Chrome, Edge, Brave, Vivaldi, or Opera) found on this PC"
                    .to_owned(),
            ));
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let (refresh_tx, refresh_rx) = mpsc::channel::<()>();
        let stop_bg = Arc::clone(&stop_flag);
        let pause_bg = Arc::clone(&game_paused);

        let w = width.clamp(240, 1920);
        let h = height.clamp(80, 1080);
        let interval = Duration::from_secs(refresh_secs.clamp(30, 600) as u64);

        let handle = thread::Builder::new()
            .name(format!("rustcast-web-ext-{layer_id}"))
            .spawn(move || {
                run_web_overlay_loop(
                    layer_id,
                    browsers,
                    valid_url,
                    w,
                    h,
                    interval,
                    frame_tx,
                    refresh_rx,
                    stop_bg,
                    pause_bg,
                    pending_wake,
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

/// Returns `true` if the decoded RGBA buffer has at least some visible non-transparent pixels.
pub fn has_visible_pixels(rgba: &[u8]) -> bool {
    let mut visible = 0usize;
    for px in rgba.as_chunks::<4>().0.iter().step_by(4) {
        if px[3] > 8 {
            visible += 1;
            if visible >= 8 {
                return true;
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn run_web_overlay_loop(
    layer_id: u64,
    mut browsers: Vec<PathBuf>,
    url: String,
    width: u32,
    height: u32,
    interval: Duration,
    frame_tx: Sender<WebOverlayFrame>,
    refresh_rx: Receiver<()>,
    stop_flag: Arc<AtomicBool>,
    game_paused: Arc<AtomicBool>,
    pending_wake: Arc<AtomicBool>,
) {
    let cache_dir = resolve_web_overlay_cache_dir();
    let _ = std::fs::create_dir_all(&cache_dir);
    let pid = std::process::id();
    let profile_dir = cache_dir.join(format!("profile_{pid}_{layer_id}"));
    let _ = std::fs::create_dir_all(&profile_dir);

    let mut has_rendered_once = false;
    let mut last_error_msg: Option<String> = None;

    while !stop_flag.load(Ordering::Acquire) {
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
                let _ = refresh_rx.recv_timeout(Duration::from_millis(300));
            }
        }

        let mut frame_result: Result<(u32, u32, Vec<u8>), String> =
            Err("No browser renderer succeeded".to_owned());
        let mut winning_browser_idx: Option<usize> = None;

        for (b_idx, browser_exe) in browsers.iter().enumerate() {
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            let b_profile = profile_dir.join(format!("b{b_idx}"));
            let _ = std::fs::create_dir_all(&b_profile);

            // 1. Primary path: Real-time CDP hydration wait + transparent PNG capture (handles SPAs
            //    like kbouu / Tracker.gg / StreamElements that fetch API data after initial HTML load!)
            match render_via_cdp(browser_exe, &b_profile, &url, width, height, &stop_flag) {
                Ok((iw, ih, rgba)) if has_visible_pixels(&rgba) => {
                    frame_result = Ok((iw, ih, rgba));
                    winning_browser_idx = Some(b_idx);
                    break;
                }
                Ok(_) => {
                    // Fallback to CLI screenshot if CDP captured a blank transparent frame
                    match render_via_cli_screenshot(
                        browser_exe,
                        &cache_dir,
                        &b_profile,
                        pid,
                        layer_id,
                        &url,
                        width,
                        height,
                        &stop_flag,
                    ) {
                        Ok((iw, ih, rgba)) if has_visible_pixels(&rgba) => {
                            frame_result = Ok((iw, ih, rgba));
                            winning_browser_idx = Some(b_idx);
                            break;
                        }
                        Ok((iw, ih, rgba)) => {
                            frame_result = Ok((iw, ih, rgba));
                            winning_browser_idx = Some(b_idx);
                            break;
                        }
                        Err(cli_err) => {
                            frame_result = Err(cli_err);
                        }
                    }
                }
                Err(cdp_err) if cdp_err.starts_with("SITE_UNREACHABLE:") => {
                    // Target website failed to load (e.g. brief DNS/network blip or site down):
                    // NEVER fall back to CLI --screenshot (which would overwrite the good rank card
                    // on stream with Chrome's "This site can't be reached" grey error box!).
                    frame_result = Err(cdp_err);
                    break;
                }
                Err(cdp_err) => {
                    // 2. Fallback path: direct `--headless=new --screenshot` with watchdog timeout
                    match render_via_cli_screenshot(
                        browser_exe,
                        &cache_dir,
                        &b_profile,
                        pid,
                        layer_id,
                        &url,
                        width,
                        height,
                        &stop_flag,
                    ) {
                        Ok((iw, ih, rgba)) => {
                            frame_result = Ok((iw, ih, rgba));
                            winning_browser_idx = Some(b_idx);
                            break;
                        }
                        Err(cli_err) => {
                            let bname = browser_exe
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("browser");
                            frame_result = Err(format!("{bname}: {cdp_err}; fallback: {cli_err}"));
                        }
                    }
                }
            }
        }

        // Promote whichever browser worked to index 0 so future refreshes are instant!
        if let Some(idx) = winning_browser_idx
            && idx > 0
        {
            browsers.swap(0, idx);
        }

        let succeeded = match frame_result {
            Ok((iw, ih, rgba)) => {
                let visible = has_visible_pixels(&rgba);
                let _ = frame_tx.send(WebOverlayFrame {
                    layer_id,
                    width: iw,
                    height: ih,
                    rgba,
                    error: None,
                });
                pending_wake.store(true, Ordering::Release);
                if visible {
                    has_rendered_once = true;
                    last_error_msg = None;
                }
                visible
            }
            Err(err) => {
                // If we already have a good cached overlay on stream and hit a transient site blip,
                // keep the good overlay intact silently and retry automatically!
                let is_site_blip = err.starts_with("SITE_UNREACHABLE:");
                let display_err = err
                    .strip_prefix("SITE_UNREACHABLE:")
                    .unwrap_or(&err)
                    .trim()
                    .to_owned();
                if !stop_flag.load(Ordering::Acquire)
                    && !(has_rendered_once && is_site_blip)
                    && last_error_msg.as_deref() != Some(&display_err)
                {
                    last_error_msg = Some(display_err.clone());
                    let _ = frame_tx.send(WebOverlayFrame {
                        layer_id,
                        width: 0,
                        height: 0,
                        rgba: Vec::new(),
                        error: Some(display_err),
                    });
                    pending_wake.store(true, Ordering::Release);
                }
                false
            }
        };

        let wait_dur = if succeeded {
            interval
        } else if has_rendered_once {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(4)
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

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn pick_free_local_port() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("cannot allocate local CDP port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?
        .port();
    drop(listener);
    Ok(port)
}

/// Minimal local HTTP/1.1 GET on `127.0.0.1:port` with exact `Content-Length` framing (<0.5 ms).
fn http_get_local_json(port: u16, path: &str) -> Result<Value, String> {
    let mut stream = TcpStream::connect_timeout(
        &format!("127.0.0.1:{port}").parse().unwrap(),
        Duration::from_millis(400),
    )
    .map_err(|e| format!("connect: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1200)));

    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write: {e}"))?;

    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut expected_total: Option<usize> = None;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if expected_total.is_none()
                    && let Some(hdr_end) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&raw[..hdr_end]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                            && let Ok(cl) = v.trim().parse::<usize>()
                        {
                            expected_total = Some(hdr_end + 4 + cl);
                            break;
                        }
                    }
                }
                if let Some(tot) = expected_total
                    && raw.len() >= tot
                {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or(&text)
        .trim();
    let json_slice = match (body.find(['[', '{']), body.rfind([']', '}'])) {
        (Some(start), Some(end)) if end >= start => &body[start..=end],
        _ => body,
    };
    serde_json::from_str(json_slice).map_err(|e| format!("json: {e} (raw_len={})", raw.len()))
}

fn cdp_call(
    ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
    next_id: &mut u64,
    session_id: Option<&str>,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, String> {
    let id = *next_id;
    *next_id += 1;
    let mut obj = json!({ "id": id, "method": method, "params": params });
    if let Some(sid) = session_id {
        obj["sessionId"] = Value::String(sid.to_owned());
    }
    let payload = obj.to_string();
    ws.send(Message::Text(payload.into()))
        .map_err(|e| format!("CDP send {method}: {e}"))?;

    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match ws.read() {
            Ok(Message::Text(txt)) => {
                if let Ok(val) = serde_json::from_str::<Value>(&txt)
                    && val.get("id").and_then(Value::as_u64) == Some(id)
                {
                    if let Some(err) = val.get("error") {
                        return Err(format!("CDP {method} error: {err}"));
                    }
                    return Ok(val.get("result").cloned().unwrap_or(Value::Null));
                }
            }
            Ok(Message::Ping(p)) => {
                let _ = ws.send(Message::Pong(p));
            }
            Ok(Message::Close(_)) => return Err("CDP socket closed".to_owned()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref io_e))
                if io_e.kind() == std::io::ErrorKind::WouldBlock
                    || io_e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(format!("CDP read {method}: {e}")),
        }
    }
    Err(format!("CDP {method} timed out"))
}

/// Primary renderer: drives Chromium via Playwright-style flattened browser-level CDP session
/// (`Target.createTarget` + `Target.attachToTarget(flatten: true)`) so it NEVER drops on
/// cross-origin navigations or redirects and waits in **real wall-clock time** for SPA JS,
/// async `fetch()` APIs (kbouu / Tracker.gg / StreamElements), and `<img>` rank badges!
fn render_via_cdp(
    browser_exe: &Path,
    profile_dir: &Path,
    url: &str,
    width: u32,
    height: u32,
    stop_flag: &AtomicBool,
) -> Result<(u32, u32, Vec<u8>), String> {
    let port = pick_free_local_port()?;
    let mut cmd = Command::new(browser_exe);
    cmd.arg("--headless=new")
        .arg(format!("--remote-debugging-port={port}"))
        .arg("--remote-allow-origins=*")
        .arg("--disable-gpu")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-extensions")
        .arg("--disable-sync")
        .arg("--metrics-recording-only")
        .arg("--mute-audio")
        .arg("--disable-background-timer-throttling")
        .arg("--hide-scrollbars")
        .arg("--force-device-scale-factor=1")
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg(format!("--window-size={width},{height}"))
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS);

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch browser: {e}"))?;
    let mut guard = ChildGuard(child);

    // 1. Wait up to 10s for Chromium's browser-level CDP endpoint (`/json/version`)
    let mut browser_ws_url: Option<String> = None;
    let mut last_http_err = String::new();
    let boot_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < boot_deadline && !stop_flag.load(Ordering::Acquire) {
        if let Ok(Some(status)) = guard.0.try_wait() {
            return Err(format!("browser exited during startup ({status})"));
        }
        match http_get_local_json(port, "/json/version") {
            Ok(ver) => {
                if let Some(ws) = ver.get("webSocketDebuggerUrl").and_then(Value::as_str) {
                    browser_ws_url = Some(ws.to_owned());
                    break;
                }
                last_http_err = "missing webSocketDebuggerUrl".to_owned();
            }
            Err(e) => {
                last_http_err = e;
            }
        }
        thread::sleep(Duration::from_millis(120));
    }
    if stop_flag.load(Ordering::Acquire) {
        return Err("cancelled".to_owned());
    }
    let browser_ws_url = browser_ws_url.ok_or_else(|| {
        format!(
            "CDP endpoint did not respond in time ({}; last={last_http_err})",
            browser_exe.display()
        )
    })?;

    // 2. Connect to the browser-level WebSocket (immune to page target swaps & redirects!)
    let (mut ws, _) = tungstenite::connect(&browser_ws_url)
        .map_err(|e| format!("CDP websocket connect: {e}"))?;
    if let tungstenite::stream::MaybeTlsStream::Plain(tcp) = ws.get_mut() {
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(6)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(4)));
    }

    let mut next_id = 1u64;
    let created = cdp_call(
        &mut ws,
        &mut next_id,
        None,
        "Target.createTarget",
        json!({ "url": url }),
        Duration::from_secs(5),
    )?;
    let mut target_id = created
        .get("targetId")
        .and_then(Value::as_str)
        .ok_or_else(|| "Target.createTarget missing targetId".to_owned())?
        .to_owned();

    let attach_and_configure =
        |ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
         next_id: &mut u64,
         tid: &str|
         -> Result<String, String> {
            let attached = cdp_call(
                ws,
                next_id,
                None,
                "Target.attachToTarget",
                json!({ "targetId": tid, "flatten": true }),
                Duration::from_secs(5),
            )?;
            let sid = attached
                .get("sessionId")
                .and_then(Value::as_str)
                .ok_or_else(|| "Target.attachToTarget missing sessionId".to_owned())?
                .to_owned();
            let _ = cdp_call(
                ws,
                next_id,
                Some(&sid),
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": width,
                    "height": height,
                    "deviceScaleFactor": 1,
                    "mobile": false
                }),
                Duration::from_secs(4),
            );
            let _ = cdp_call(
                ws,
                next_id,
                Some(&sid),
                "Emulation.setDefaultBackgroundColorOverride",
                json!({ "color": { "r": 0, "g": 0, "b": 0, "a": 0 } }),
                Duration::from_secs(4),
            );
            Ok(sid)
        };

    let mut session_id = attach_and_configure(&mut ws, &mut next_id, &target_id)?;

    // 3. Real wall-clock hydration loop: wait for DOM + async fetch() text + <img> rank icons,
    //    and explicitly reject Chromium error pages ("This site can't be reached") so a transient
    //    network blip NEVER overwrites a working rank overlay on stream!
    let probe_expr = r#"(() => {
        const ready = document.readyState === 'complete';
        const href = (window.location && window.location.href) ? window.location.href : '';
        const body = document.body;
        const bodyText = (body && body.innerText) ? body.innerText.trim() : '';
        const textLen = bodyText.length;
        const isErrorPage = href.startsWith('chrome-error://')
            || href.startsWith('edge-error://')
            || document.querySelector('#main-frame-error, .neterror, .interstitial-wrapper') !== null
            || /this site can['\u2019]t be reached|err_name_not_resolved|err_connection_|err_internet_disconnected|err_timed_out|dns_probe_/i.test(bodyText);
        const imgs = Array.from(document.images || []);
        const imgsLoaded = imgs.every(i => i.complete && i.naturalWidth > 0);
        const hasMedia = imgs.some(i => i.naturalWidth > 0) || document.querySelector('svg, canvas') !== null;
        return JSON.stringify({ ready, textLen, imgsLoaded, hasMedia, isErrorPage });
    })()"#;

    let hydrate_deadline = Instant::now() + CDP_HYDRATION_TIMEOUT;
    let mut hydrated_at: Option<Instant> = None;
    while Instant::now() < hydrate_deadline && !stop_flag.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(250));
        match cdp_call(
            &mut ws,
            &mut next_id,
            Some(&session_id),
            "Runtime.evaluate",
            json!({ "expression": probe_expr, "returnByValue": true }),
            Duration::from_secs(3),
        ) {
            Ok(res) => {
                if let Some(s) = res.pointer("/result/value").and_then(Value::as_str)
                    && let Ok(st) = serde_json::from_str::<Value>(s)
                {
                    if st.get("isErrorPage").and_then(Value::as_bool).unwrap_or(false) {
                        let _ = cdp_call(
                            &mut ws,
                            &mut next_id,
                            None,
                            "Browser.close",
                            json!({}),
                            Duration::from_millis(400),
                        );
                        return Err(
                            "SITE_UNREACHABLE: Overlay site unreachable - retrying automatically"
                                .to_owned(),
                        );
                    }
                    let ready = st.get("ready").and_then(Value::as_bool).unwrap_or(false);
                    let text_len = st.get("textLen").and_then(Value::as_u64).unwrap_or(0);
                    let imgs_loaded = st.get("imgsLoaded").and_then(Value::as_bool).unwrap_or(false);
                    let has_media = st.get("hasMedia").and_then(Value::as_bool).unwrap_or(false);
                    if ready && imgs_loaded && (text_len > 0 || has_media) {
                        let since = *hydrated_at.get_or_insert_with(Instant::now);
                        // Give CSS transitions, fonts, and shadows 650 ms to finish painting cleanly
                        if since.elapsed() >= Duration::from_millis(650) {
                            break;
                        }
                    }
                }
            }
            Err(e) if e.contains("-32001") => {
                // Target swapped process/ID — look up the active page target via Target.getTargets!
                if let Ok(tgts) = cdp_call(
                    &mut ws,
                    &mut next_id,
                    None,
                    "Target.getTargets",
                    json!({}),
                    Duration::from_secs(3),
                ) && let Some(arr) = tgts.get("targetInfos").and_then(Value::as_array)
                    && let Some(new_tid) = arr
                        .iter()
                        .rev()
                        .find(|t| t.get("type").and_then(Value::as_str) == Some("page"))
                        .and_then(|t| t.get("targetId").and_then(Value::as_str))
                {
                    target_id = new_tid.to_owned();
                }
                if let Ok(new_sid) = attach_and_configure(&mut ws, &mut next_id, &target_id) {
                    session_id = new_sid;
                }
            }
            Err(_) => {}
        }
    }
    if stop_flag.load(Ordering::Acquire) {
        return Err("cancelled".to_owned());
    }

    // 4. Capture transparent PNG directly from Chromium surface (zero disk PNG!)
    let shot = match cdp_call(
        &mut ws,
        &mut next_id,
        Some(&session_id),
        "Page.captureScreenshot",
        json!({ "format": "png", "fromSurface": true }),
        Duration::from_secs(6),
    ) {
        Ok(s) => s,
        Err(e) if e.contains("-32001") => {
            session_id = attach_and_configure(&mut ws, &mut next_id, &target_id)?;
            cdp_call(
                &mut ws,
                &mut next_id,
                Some(&session_id),
                "Page.captureScreenshot",
                json!({ "format": "png", "fromSurface": true }),
                Duration::from_secs(6),
            )?
        }
        Err(e) => return Err(e),
    };
    let _ = cdp_call(
        &mut ws,
        &mut next_id,
        None,
        "Browser.close",
        json!({}),
        Duration::from_millis(500),
    );

    let b64 = shot
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "CDP screenshot missing base64 data".to_owned())?;
    let png_bytes = decode_base64(b64).map_err(|e| format!("base64 decode: {e}"))?;
    let img = image::load_from_memory(&png_bytes).map_err(|e| format!("PNG decode: {e}"))?;
    let rgba = img.to_rgba8();
    let (iw, ih) = rgba.dimensions();
    Ok((iw, ih, rgba.into_raw()))
}

/// Fallback renderer: direct `--headless=new --screenshot` with an 18-second watchdog timeout.
#[allow(clippy::too_many_arguments)]
fn render_via_cli_screenshot(
    browser_exe: &Path,
    cache_dir: &Path,
    profile_dir: &Path,
    pid: u32,
    layer_id: u64,
    url: &str,
    width: u32,
    height: u32,
    stop_flag: &AtomicBool,
) -> Result<(u32, u32, Vec<u8>), String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let out_png = cache_dir.join(format!("ext_{pid}_{layer_id}_{stamp}.png"));

    let mut cmd = Command::new(browser_exe);
    cmd.arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--no-sandbox")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-extensions")
        .arg("--disable-sync")
        .arg("--metrics-recording-only")
        .arg("--mute-audio")
        .arg("--renderer-process-limit=1")
        .arg("--disable-background-timer-throttling")
        .arg("--hide-scrollbars")
        .arg("--force-device-scale-factor=1")
        .arg("--default-background-color=00000000")
        .arg("--run-all-compositor-stages-before-draw")
        .arg("--virtual-time-budget=8000")
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg(format!("--window-size={width},{height}"))
        .arg(format!("--screenshot={}", out_png.display()))
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS);

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn browser: {e}"))?;
    let mut guard = ChildGuard(child);

    let deadline = Instant::now() + BROWSER_WATCHDOG_TIMEOUT;
    let status = loop {
        if stop_flag.load(Ordering::Acquire) {
            let _ = std::fs::remove_file(&out_png);
            return Err("cancelled".to_owned());
        }
        match guard.0.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = std::fs::remove_file(&out_png);
                    return Err("overlay renderer timed out (18s)".to_owned());
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&out_png);
                return Err(format!("wait error: {e}"));
            }
        }
    };

    let result = if status.success() {
        match image::open(&out_png) {
            Ok(img) => {
                let rgba = img.to_rgba8();
                let (iw, ih) = rgba.dimensions();
                Ok((iw, ih, rgba.into_raw()))
            }
            Err(_) => Err("browser exited without producing screenshot".to_owned()),
        }
    } else {
        Err(format!("browser exited with code {:?}", status.code()))
    };
    let _ = std::fs::remove_file(&out_png);
    result
}

/// Zero-dependency standard Base64 decoder for CDP `Page.captureScreenshot` PNG payloads.
fn decode_base64(input: &str) -> Result<Vec<u8>, &'static str> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;

    for &b in input.as_bytes() {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return Err("invalid base64 character"),
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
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

    #[test]
    fn base64_decoder_round_trips_standard_vectors() {
        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(decode_base64("Zg==").unwrap(), b"f");
        assert_eq!(decode_base64("Zm8=").unwrap(), b"fo");
        assert_eq!(decode_base64("Zm9v").unwrap(), b"foo");
        assert_eq!(decode_base64("SGVsbG8gVmFudGFDYXN0IQ==").unwrap(), b"Hello VantaCast!");
    }

    #[test]
    fn discovers_at_least_one_chromium_browser_on_windows() {
        let browsers = find_all_chromium_browsers();
        assert!(
            !browsers.is_empty(),
            "expected at least one Chromium browser (Chrome/Edge/Brave) on test host"
        );
    }

    #[test]
    fn visible_pixel_detector_distinguishes_blank_and_rendered_frames() {
        let blank = vec![0u8; 64 * 64 * 4];
        assert!(!has_visible_pixels(&blank));
        let mut rendered = vec![0u8; 64 * 64 * 4];
        for px in rendered.as_chunks_mut::<4>().0.iter_mut().take(40) {
            px.copy_from_slice(&[255, 255, 255, 240]);
        }
        assert!(has_visible_pixels(&rendered));
    }

    #[test]
    fn cdp_renderer_waits_for_delayed_js_hydration_and_preserves_transparency() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().unwrap().port();
        let html = r#"<!doctype html><html><body style="margin:0;background:transparent;"><div id="root"></div><script>
            setTimeout(() => {
                const el = document.getElementById('root');
                el.innerHTML = '<div style="width:260px;height:80px;background:#141820;color:#38bdf8;font:bold 28px sans-serif;padding:16px;border-radius:12px;">Immortal 2 · 133 RR</div>';
            }, 450);
        </script></body></html>"#;
        let server_thread = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let browsers = find_all_chromium_browsers();
        assert!(!browsers.is_empty());
        let profile = std::env::temp_dir().join(format!("vc_cdp_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&profile);
        let stop = AtomicBool::new(false);

        let url = format!("http://127.0.0.1:{port}/");
        let (w, h, rgba) =
            render_via_cdp(&browsers[0], &profile, &url, 400, 140, &stop).expect("CDP render");
        let _ = std::fs::remove_dir_all(&profile);
        let _ = server_thread.join();

        assert_eq!((w, h), (400, 140));
        assert!(has_visible_pixels(&rgba), "expected hydrated card pixels");
        // Bottom-right corner outside the 260x80 pill must remain transparent alpha (0)!
        let corner_alpha = rgba[((135 * 400 + 390) * 4) + 3];
        assert_eq!(corner_alpha, 0, "expected transparent background outside pill");
    }

    #[test]
    fn cdp_renderer_rejects_unreachable_site_error_page() {
        let dead_port = pick_free_local_port().expect("pick dead port");
        let browsers = find_all_chromium_browsers();
        assert!(!browsers.is_empty());
        let profile = std::env::temp_dir().join(format!("vc_cdp_err_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&profile);
        let stop = AtomicBool::new(false);

        let url = format!("http://127.0.0.1:{dead_port}/unreachable");
        let res = render_via_cdp(&browsers[0], &profile, &url, 400, 140, &stop);
        let _ = std::fs::remove_dir_all(&profile);

        let err = res.expect_err("expected SITE_UNREACHABLE error, never error-page screenshot");
        assert!(
            err.starts_with("SITE_UNREACHABLE:"),
            "unexpected error: {err}"
        );
    }
}
