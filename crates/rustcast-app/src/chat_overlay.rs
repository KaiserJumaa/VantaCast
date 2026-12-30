//! Native Win32 transparent, zero-background, free-roam In-Game Chat HUD for 1-monitor streamers.
//!
//! Architecture:
//! - Runs a dedicated zero-idle-CPU Win32 message thread (`GetMessageW`, sleeps at 0.0% CPU until
//!   a new chat message, move/resize, or config update arrives).
//! - Renders a true per-pixel-alpha 32-bit premultiplied BGRA surface via `UpdateLayeredWindow`
//!   (`ULW_ALPHA`): when locked (`click_through == true`), there is ZERO background box and ZERO
//!   border — only crisp floating anti-aliased chat text with drop shadows and supersampled vector
//!   platform logos (Twitch, TikTok, YouTube, Kick).
//! - When unlocked (`click_through == false`), shows a subtle placement frame & resize grip so you
//!   can drag the HUD anywhere on screen and drag any edge/corner to resize it freely.
//! - Uses `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` when `hide_from_capture` is enabled so
//!   only YOU see the HUD on your single monitor while your stream stays clean.

use crate::config::{ChatHudConfig, HudCorner};
use rustcast_chat::{ChatEmoteSpan, ChatPlatform, UnifiedChatMessage};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DIB_RGB_COLORS, DT_CALCRECT, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_WORDBREAK, DeleteDC, DeleteObject, DrawTextW, FONT_CHARSET,
    FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY, FW_BOLD, FW_SEMIBOLD, GetDC,
    ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE, GetMessageW,
    GetSystemMetrics, GetWindowLongW, GetWindowRect, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT,
    HTCAPTION, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, HWND_TOPMOST, KillTimer, MINMAXINFO,
    MSG, PostMessageW, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetTimer, SetWindowDisplayAffinity,
    SetWindowLongW, SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_APP, WM_DESTROY, WM_ERASEBKGND, WM_EXITSIZEMOVE,
    WM_GETMINMAXINFO, WM_NCHITTEST, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::PCWSTR;

const WM_HUD_UPDATE: u32 = WM_APP + 17;
const WM_HUD_QUIT: u32 = WM_APP + 18;
const TIMER_HUD_EXPIRE: usize = 77;

const HUD_MIN_W: i32 = 180;
const HUD_MAX_W: i32 = 960;
const HUD_MIN_H: i32 = 100;
const HUD_MAX_H: i32 = 860;

#[derive(Clone)]
struct HudRenderLine {
    platform: ChatPlatform,
    author: String,
    author_rgb: [u8; 3],
    body: String,
    emotes: Vec<ChatEmoteSpan>,
    received_at: Instant,
}

#[derive(Clone)]
struct CachedEmoteSprite {
    width: u32,
    height: u32,
    rgba: Arc<[u8]>,
}

enum EmoteCacheEntry {
    Pending,
    Ready(CachedEmoteSprite),
    Failed,
}

static GLOBAL_EMOTE_CACHE: OnceLock<Mutex<HashMap<String, EmoteCacheEntry>>> = OnceLock::new();
static EMOTE_FETCH_TX: OnceLock<Sender<(String, isize)>> = OnceLock::new();

fn emote_cache() -> &'static Mutex<HashMap<String, EmoteCacheEntry>> {
    GLOBAL_EMOTE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_trusted_emote_url(url: &str) -> bool {
    const ALLOWED_PREFIXES: &[&str] = &[
        "https://static-cdn.jtvnw.net/",
        "https://cdn.7tv.app/",
        "https://cdn.betterttv.net/",
        "https://cdn.frankerfacez.com/",
        "https://files.kick.com/",
    ];
    ALLOWED_PREFIXES.iter().any(|p| url.starts_with(p))
}

fn emote_fetch_sender() -> &'static Sender<(String, isize)> {
    EMOTE_FETCH_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<(String, isize)>();
        let _ = thread::Builder::new()
            .name("vantacast-hud-emote-fetch".to_owned())
            .spawn(move || {
                crate::hotkeys::set_current_thread_below_normal(true);
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                let Ok(client) = reqwest::Client::builder()
                    .timeout(Duration::from_secs(6))
                    .user_agent("VantaCast-HUD/0.1")
                    .build()
                else {
                    return;
                };
                while let Ok((url, hwnd_raw)) = rx.recv() {
                    if !is_trusted_emote_url(&url) {
                        if let Ok(mut map) = emote_cache().lock() {
                            map.insert(url, EmoteCacheEntry::Failed);
                        }
                        continue;
                    }
                    let fetched = rt.block_on(async {
                        let resp = client.get(&url).send().await.ok()?;
                        if !resp.status().is_success() {
                            return None;
                        }
                        let bytes = resp.bytes().await.ok()?;
                        if bytes.len() > 2 * 1024 * 1024 {
                            return None;
                        }
                        let img = image::load_from_memory(&bytes).ok()?;
                        let resized = if img.height() > 36 {
                            let new_w = ((img.width() as f32 * (36.0 / img.height() as f32))
                                .round() as u32)
                                .clamp(12, 112);
                            img.resize_exact(new_w, 36, image::imageops::FilterType::Triangle)
                        } else {
                            img
                        };
                        let rgba = resized.to_rgba8();
                        let (w, h) = rgba.dimensions();
                        Some(CachedEmoteSprite {
                            width: w,
                            height: h,
                            rgba: Arc::from(rgba.into_raw()),
                        })
                    });

                    if let Ok(mut map) = emote_cache().lock() {
                        if map.len() > 256 {
                            map.clear();
                        }
                        match fetched {
                            Some(sprite) => {
                                map.insert(url, EmoteCacheEntry::Ready(sprite));
                            }
                            None => {
                                map.insert(url, EmoteCacheEntry::Failed);
                            }
                        }
                    }
                    if hwnd_raw != 0 {
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(hwnd_raw as *mut _)),
                                WM_HUD_UPDATE,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                }
            });
        tx
    })
}

/// Looks up a cached emote sprite or queues a non-blocking one-shot background download.
fn get_or_fetch_emote(url: &str, hwnd: HWND) -> Option<CachedEmoteSprite> {
    if !is_trusted_emote_url(url) {
        return None;
    }
    let mut should_fetch = false;
    let cached = if let Ok(mut map) = emote_cache().lock() {
        match map.get(url) {
            Some(EmoteCacheEntry::Ready(sprite)) => Some(sprite.clone()),
            Some(EmoteCacheEntry::Pending | EmoteCacheEntry::Failed) => None,
            None => {
                map.insert(url.to_owned(), EmoteCacheEntry::Pending);
                should_fetch = true;
                None
            }
        }
    } else {
        None
    };
    if should_fetch {
        let _ = emote_fetch_sender().send((url.to_owned(), hwnd.0 as isize));
    }
    cached
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HudBodyToken {
    Text(String),
    Emote { fallback: String, url: String },
}

/// Splits a chat message body into alternating inline word tokens and emote image tokens.
fn tokenize_body_with_emotes(body: &str, emotes: &[ChatEmoteSpan]) -> Vec<HudBodyToken> {
    if emotes.is_empty() {
        return vec![HudBodyToken::Text(body.to_owned())];
    }
    let chars: Vec<char> = body.chars().collect();
    let mut sorted = emotes.to_vec();
    sorted.sort_by_key(|e| e.start_char);

    let mut tokens = Vec::new();
    let mut pos = 0usize;

    let push_text_words = |slice: &[char], out: &mut Vec<HudBodyToken>| {
        let s: String = slice.iter().collect();
        let mut cur = String::new();
        for ch in s.chars() {
            if ch.is_whitespace() {
                if !cur.is_empty() {
                    out.push(HudBodyToken::Text(std::mem::take(&mut cur)));
                }
            } else {
                cur.push(ch);
            }
        }
        if !cur.is_empty() {
            out.push(HudBodyToken::Text(cur));
        }
    };

    for em in sorted {
        if em.start_char > em.end_char || em.end_char >= chars.len() || em.start_char < pos {
            continue;
        }
        if em.start_char > pos {
            push_text_words(&chars[pos..em.start_char], &mut tokens);
        }
        let fallback: String = chars[em.start_char..=em.end_char].iter().collect();
        tokens.push(HudBodyToken::Emote {
            fallback,
            url: em.url,
        });
        pos = em.end_char + 1;
    }
    if pos < chars.len() {
        push_text_words(&chars[pos..], &mut tokens);
    }
    tokens
}

/// Blits a cached RGBA emote sprite scaled cleanly into `dst` with a subtle readability shadow.
#[allow(clippy::too_many_arguments)]
fn blit_emote_rgba(
    dst: &mut [u8],
    width: usize,
    height: usize,
    sprite: &CachedEmoteSprite,
    dst_x: i32,
    dst_y: i32,
    dst_w: i32,
    dst_h: i32,
) {
    if dst_w <= 0 || dst_h <= 0 || sprite.width == 0 || sprite.height == 0 {
        return;
    }
    let sw = sprite.width as usize;
    let sh = sprite.height as usize;
    let src = &sprite.rgba;

    for py in 0..dst_h {
        let sy = (((py as f32 + 0.5) * sh as f32 / dst_h as f32) as usize).min(sh - 1);
        for px in 0..dst_w {
            let sx = (((px as f32 + 0.5) * sw as f32 / dst_w as f32) as usize).min(sw - 1);
            let s_idx = (sy * sw + sx) * 4;
            let a = src[s_idx + 3];
            if a < 8 {
                continue;
            }
            let sh_a = ((a as u32 * 130) / 255) as u8;
            blend_over_premul_bgra(
                dst,
                width,
                height,
                dst_x + px + 1,
                dst_y + py + 1,
                0,
                0,
                0,
                sh_a,
            );
            blend_over_premul_bgra(
                dst,
                width,
                height,
                dst_x + px,
                dst_y + py,
                src[s_idx],
                src[s_idx + 1],
                src[s_idx + 2],
                a,
            );
        }
    }
}

/// Filters HUD chat lines to only those newer than `auto_hide_secs` (or all lines if `0`),
/// and returns `(visible_lines, next_expiry_delay_ms)` for exact zero-polling Win32 timer wakeup.
fn filter_active_hud_lines(
    lines: &[HudRenderLine],
    auto_hide_secs: u32,
    now: Instant,
) -> (Vec<HudRenderLine>, Option<u32>) {
    if auto_hide_secs == 0 {
        return (lines.to_vec(), None);
    }
    let ttl = Duration::from_secs(auto_hide_secs as u64);
    let mut active = Vec::with_capacity(lines.len());
    let mut earliest_rem: Option<Duration> = None;
    for line in lines {
        let age = now.saturating_duration_since(line.received_at);
        if age < ttl {
            let rem = ttl.saturating_sub(age);
            earliest_rem = Some(match earliest_rem {
                Some(prev) => prev.min(rem),
                None => rem,
            });
            active.push(line.clone());
        }
    }
    let next_ms = earliest_rem.map(|d| (d.as_millis() as u32).saturating_add(60).clamp(100, 600_000));
    (active, next_ms)
}

struct HudSharedState {
    config: ChatHudConfig,
    lines: Vec<HudRenderLine>,
    /// Incremented when the app UI changes position or size so the Win32 window applies it.
    geometry_gen: u64,
    /// Set by the Win32 thread when the user interactively drags or resizes the HUD on screen.
    user_geometry_update: Option<(i32, i32, i32, i32)>,
}

static GLOBAL_HUD_STATE: OnceLock<Arc<Mutex<HudSharedState>>> = OnceLock::new();

fn hud_state() -> &'static Arc<Mutex<HudSharedState>> {
    GLOBAL_HUD_STATE.get_or_init(|| {
        Arc::new(Mutex::new(HudSharedState {
            config: ChatHudConfig::default(),
            lines: Vec::new(),
            geometry_gen: 1,
            user_geometry_update: None,
        }))
    })
}

/// Computes `(x, y)` fallback coordinates when the user has not yet dragged the HUD to a custom spot.
pub fn compute_hud_corner_pos(
    screen_w: i32,
    screen_h: i32,
    hud_w: i32,
    hud_h: i32,
    corner: HudCorner,
) -> (i32, i32) {
    let margin_x = 22;
    let margin_top = 46;
    let margin_bottom = 64;
    match corner {
        HudCorner::TopLeft => (margin_x, margin_top),
        HudCorner::TopRight => ((screen_w - hud_w - margin_x).max(0), margin_top),
        HudCorner::BottomLeft => (margin_x, (screen_h - hud_h - margin_bottom).max(0)),
        HudCorner::BottomRight => (
            (screen_w - hud_w - margin_x).max(0),
            (screen_h - hud_h - margin_bottom).max(0),
        ),
    }
}

/// Resolves the target HUD screen `(x, y, width, height)`, honoring free-roam `pos_x`/`pos_y`.
pub fn resolve_hud_rect(
    screen_w: i32,
    screen_h: i32,
    cfg: &ChatHudConfig,
) -> (i32, i32, i32, i32) {
    let w = cfg.width.clamp(HUD_MIN_W, HUD_MAX_W);
    let h = cfg.height.clamp(HUD_MIN_H, HUD_MAX_H);
    let (default_x, default_y) = compute_hud_corner_pos(screen_w, screen_h, w, h, cfg.corner);
    let x = cfg.pos_x.unwrap_or(default_x);
    let y = cfg.pos_y.unwrap_or(default_y);
    // Keep at least 60px visible on-screen so the HUD can never get completely lost
    let clamped_x = x.clamp(-(w - 60), (screen_w - 60).max(0));
    let clamped_y = y.clamp(0, (screen_h - 60).max(0));
    (clamped_x, clamped_y, w, h)
}

/// Handle to the background native Win32 1-monitor transparent Chat HUD window.
pub struct ChatOverlayHud {
    hwnd_raw: Arc<AtomicIsize>,
    worker: Option<JoinHandle<()>>,
    last_config: ChatHudConfig,
    last_msg_count: usize,
    last_msg_author: String,
    last_msg_body: String,
}

impl ChatOverlayHud {
    pub fn start(initial_cfg: ChatHudConfig) -> Self {
        if let Ok(mut guard) = hud_state().lock() {
            guard.config = initial_cfg.clone();
            guard.geometry_gen = guard.geometry_gen.wrapping_add(1);
            guard.user_geometry_update = None;
        }

        let hwnd_raw = Arc::new(AtomicIsize::new(0));
        let hwnd_bg = Arc::clone(&hwnd_raw);

        let worker = thread::Builder::new()
            .name("vantacast-chat-hud".to_owned())
            .spawn(move || run_hud_window_thread(hwnd_bg))
            .ok();

        Self {
            hwnd_raw,
            worker,
            last_config: initial_cfg,
            last_msg_count: 0,
            last_msg_author: String::new(),
            last_msg_body: String::new(),
        }
    }

    /// Synchronizes config & latest unified chat messages (with arrival timestamps for auto-hide)
    /// to the transparent overlay window only when something actually changed (0.0% idle CPU).
    /// Returns `true` if the user interactively dragged or resized the HUD (so caller can save config).
    pub fn sync(
        &mut self,
        cfg: &mut ChatHudConfig,
        messages: &[UnifiedChatMessage],
        timestamps: &[Instant],
    ) -> bool {
        // Fast path: when HUD is disabled and was already disabled, zero mutex locks & zero allocs!
        if !cfg.enabled && !self.last_config.enabled {
            return false;
        }

        let mut user_geom_changed = false;
        if let Ok(mut guard) = hud_state().lock()
            && let Some((ux, uy, uw, uh)) = guard.user_geometry_update.take()
        {
            cfg.pos_x = Some(ux);
            cfg.pos_y = Some(uy);
            cfg.width = uw.clamp(HUD_MIN_W, HUD_MAX_W);
            cfg.height = uh.clamp(HUD_MIN_H, HUD_MAX_H);
            self.last_config.pos_x = cfg.pos_x;
            self.last_config.pos_y = cfg.pos_y;
            self.last_config.width = cfg.width;
            self.last_config.height = cfg.height;
            user_geom_changed = true;
        }

        let cfg_changed = *cfg != self.last_config;
        let (tail_author, tail_body) = messages
            .last()
            .map(|m| (m.author.as_str(), m.body.as_str()))
            .unwrap_or(("", ""));
        let msgs_changed = messages.len() != self.last_msg_count
            || tail_author != self.last_msg_author
            || tail_body != self.last_msg_body;

        if !cfg_changed && !msgs_changed {
            return user_geom_changed;
        }

        let geom_changed = cfg.pos_x != self.last_config.pos_x
            || cfg.pos_y != self.last_config.pos_y
            || cfg.corner != self.last_config.corner
            || cfg.width != self.last_config.width
            || cfg.height != self.last_config.height;

        self.last_config = cfg.clone();
        self.last_msg_count = messages.len();
        self.last_msg_author.clear();
        self.last_msg_author.push_str(tail_author);
        self.last_msg_body.clear();
        self.last_msg_body.push_str(tail_body);

        let now = Instant::now();
        if let Ok(mut guard) = hud_state().lock() {
            guard.config = cfg.clone();
            if geom_changed {
                guard.geometry_gen = guard.geometry_gen.wrapping_add(1);
            }
            let start = messages.len().saturating_sub(18);
            guard.lines = messages[start..]
                .iter()
                .enumerate()
                .map(|(off, m)| {
                    let ts = timestamps.get(start + off).copied().unwrap_or(now);
                    HudRenderLine {
                        platform: m.platform,
                        author: m.author.clone(),
                        author_rgb: m.author_rgb,
                        body: m.body.clone(),
                        emotes: m.emotes.clone(),
                        received_at: ts,
                    }
                })
                .collect();
        }

        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(raw as *mut _)),
                    WM_HUD_UPDATE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }

        user_geom_changed
    }
}

impl Drop for ChatOverlayHud {
    fn drop(&mut self) {
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_HUD_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

/// Ensures dark chat author colors stay bright and readable over dark gameplay scenes.
fn boost_author_color(rgb_in: [u8; 3]) -> [u8; 3] {
    let luma = 0.299 * rgb_in[0] as f32 + 0.587 * rgb_in[1] as f32 + 0.114 * rgb_in[2] as f32;
    if luma >= 110.0 {
        return rgb_in;
    }
    let lift = (125.0 - luma).clamp(0.0, 125.0);
    [
        (rgb_in[0] as f32 + lift).min(255.0) as u8,
        (rgb_in[1] as f32 + lift).min(255.0) as u8,
        (rgb_in[2] as f32 + lift).min(255.0) as u8,
    ]
}

fn apply_hud_window_properties(hwnd: HWND, last_geom_gen: &mut u64) {
    let (cfg, geom_gen) = match hud_state().lock() {
        Ok(g) => (g.config.clone(), g.geometry_gen),
        Err(_) => return,
    };

    unsafe {
        // Extended styles: toggle click-through WS_EX_TRANSPARENT cleanly
        let base_ex = (WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW).0;
        let desired_ex = if cfg.click_through {
            base_ex | WS_EX_TRANSPARENT.0
        } else {
            base_ex
        };
        let cur_ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if cur_ex != desired_ex {
            let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, desired_ex as i32);
        }

        // Hide from Display Capture so viewers don't see a duplicate chat overlay on stream!
        let affinity = if cfg.hide_from_capture {
            WDA_EXCLUDEFROMCAPTURE
        } else {
            WDA_NONE
        };
        let _ = SetWindowDisplayAffinity(hwnd, affinity);

        if geom_gen != *last_geom_gen {
            *last_geom_gen = geom_gen;
            let sw = GetSystemMetrics(SM_CXSCREEN).max(800);
            let sh = GetSystemMetrics(SM_CYSCREEN).max(600);
            let (x, y, w, h) = resolve_hud_rect(sw, sh, &cfg);
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
        } else {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
        }

        if cfg.enabled {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            render_layered_hud(hwnd);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            );
        } else {
            let _ = KillTimer(Some(hwnd), TIMER_HUD_EXPIRE);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn run_hud_window_thread(hwnd_out: Arc<AtomicIsize>) {
    unsafe {
        let class_name = to_wide("VantaCastChatHudClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(hud_wnd_proc),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let title = to_wide("VantaCast Chat HUD");
        let ex_style =
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT;

        let Ok(hwnd) = CreateWindowExW(
            ex_style,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_POPUP,
            40,
            40,
            380,
            300,
            None,
            None,
            None,
            None,
        ) else {
            return;
        };

        hwnd_out.store(hwnd.0 as isize, Ordering::Release);

        let mut last_geom_gen = 0u64;
        apply_hud_window_properties(hwnd, &mut last_geom_gen);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_HUD_UPDATE {
                apply_hud_window_properties(hwnd, &mut last_geom_gen);
                continue;
            }
            if msg.message == WM_HUD_QUIT {
                let _ = DestroyWindow(hwnd);
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        hwnd_out.store(0, Ordering::Release);
    }
}

fn record_user_window_rect(hwnd: HWND) {
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_ok() {
            let w = (r.right - r.left).clamp(HUD_MIN_W, HUD_MAX_W);
            let h = (r.bottom - r.top).clamp(HUD_MIN_H, HUD_MAX_H);
            if let Ok(mut guard) = hud_state().lock() {
                guard.config.pos_x = Some(r.left);
                guard.config.pos_y = Some(r.top);
                guard.config.width = w;
                guard.config.height = h;
                guard.user_geometry_update = Some((r.left, r.top, w, h));
            }
        }
    }
}

unsafe extern "system" fn hud_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_GETMINMAXINFO => {
            if lparam.0 != 0 {
                let mmi = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                mmi.ptMinTrackSize.x = HUD_MIN_W;
                mmi.ptMinTrackSize.y = HUD_MIN_H;
                mmi.ptMaxTrackSize.x = HUD_MAX_W;
                mmi.ptMaxTrackSize.y = HUD_MAX_H;
            }
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let click_through = hud_state()
                .lock()
                .map(|g| g.config.click_through)
                .unwrap_or(true);
            if click_through {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            // Free-roam drag inside + live resize on all 4 edges & 4 corners!
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut wr = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut wr) }.is_ok() {
                let lx = sx - wr.left;
                let ly = sy - wr.top;
                let w = wr.right - wr.left;
                let h = wr.bottom - wr.top;
                let edge = 10;
                let corner = 18;

                // Generous bottom-right corner grip
                if lx >= w - corner && ly >= h - corner {
                    return LRESULT(HTBOTTOMRIGHT as isize);
                }
                if lx <= corner && ly <= corner {
                    return LRESULT(HTTOPLEFT as isize);
                }
                if lx >= w - corner && ly <= corner {
                    return LRESULT(HTTOPRIGHT as isize);
                }
                if lx <= corner && ly >= h - corner {
                    return LRESULT(HTBOTTOMLEFT as isize);
                }
                if lx <= edge {
                    return LRESULT(HTLEFT as isize);
                }
                if lx >= w - edge {
                    return LRESULT(HTRIGHT as isize);
                }
                if ly <= edge {
                    return LRESULT(HTTOP as isize);
                }
                if ly >= h - edge {
                    return LRESULT(HTBOTTOM as isize);
                }
            }
            LRESULT(HTCAPTION as isize)
        }
        WM_SIZE => {
            // Re-wrap and re-render chat live while the user drags edges/corners
            unsafe { render_layered_hud(hwnd) };
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            record_user_window_rect(hwnd);
            unsafe { render_layered_hud(hwnd) };
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_HUD_EXPIRE => {
            unsafe { render_layered_hud(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_HUD_EXPIRE) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Premultiplied BGRA `src-over` blend of an unpremultiplied RGBA pixel `(r, g, b, a)` onto `dst`.
#[inline]
#[allow(clippy::too_many_arguments)]
fn blend_over_premul_bgra(buf: &mut [u8], width: usize, height: usize, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
    if a == 0 || x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
        return;
    }
    let idx = ((y as usize) * width + (x as usize)) * 4;
    let sa = a as u32;
    let inv_sa = 255 - sa;

    let sr_p = (r as u32 * sa + 127) / 255;
    let sg_p = (g as u32 * sa + 127) / 255;
    let sb_p = (b as u32 * sa + 127) / 255;

    let db = buf[idx] as u32;
    let dg = buf[idx + 1] as u32;
    let dr = buf[idx + 2] as u32;
    let da = buf[idx + 3] as u32;

    buf[idx] = (sb_p + (db * inv_sa + 127) / 255).min(255) as u8;
    buf[idx + 1] = (sg_p + (dg * inv_sa + 127) / 255).min(255) as u8;
    buf[idx + 2] = (sr_p + (dr * inv_sa + 127) / 255).min(255) as u8;
    buf[idx + 3] = (sa + (da * inv_sa + 127) / 255).min(255) as u8;
}

/// Evaluates whether normalized point `(u, v) in [0, 1]^2` lies inside a rounded rectangle.
#[inline]
fn inside_rounded_rect(u: f32, v: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> bool {
    if u < x0 || u > x1 || v < y0 || v > y1 {
        return false;
    }
    let cx = if u < x0 + r {
        x0 + r
    } else if u > x1 - r {
        x1 - r
    } else {
        return true;
    };
    let cy = if v < y0 + r {
        y0 + r
    } else if v > y1 - r {
        y1 - r
    } else {
        return true;
    };
    let dx = u - cx;
    let dy = v - cy;
    dx * dx + dy * dy <= r * r
}

/// Evaluates whether `(u, v)` lies inside a triangle `(ax, ay), (bx, by), (cx, cy)`.
#[inline]
#[allow(clippy::too_many_arguments)]
fn inside_triangle(u: f32, v: f32, ax: f32, ay: f32, bx: f32, by: f32, cx: f32, cy: f32) -> bool {
    let d1 = (u - bx) * (ay - by) - (ax - bx) * (v - by);
    let d2 = (u - cx) * (by - cy) - (bx - cx) * (v - cy);
    let d3 = (u - ax) * (cy - ay) - (cx - ax) * (v - ay);
    let has_neg = (d1 < 0.0) || (d2 < 0.0) || (d3 < 0.0);
    let has_pos = (d1 > 0.0) || (d2 > 0.0) || (d3 > 0.0);
    !(has_neg && has_pos)
}

/// Distance from point `(u, v)` to line segment `(x0, y0)-(x1, y1)`.
#[inline]
fn dist_to_segment(u: f32, v: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len2 = dx * dx + dy * dy;
    let t = if len2 <= 1e-6 {
        0.0
    } else {
        (((u - x0) * dx + (v - y0) * dy) / len2).clamp(0.0, 1.0)
    };
    let px = x0 + t * dx;
    let py = y0 + t * dy;
    ((u - px) * (u - px) + (v - py) * (v - py)).sqrt()
}

/// Evaluates the TikTok musical note silhouette at normalized `(u, v)`.
#[inline]
fn inside_tiktok_note(u: f32, v: f32) -> bool {
    // Bottom circular loop (ring)
    let dx = u - 0.42;
    let dy = v - 0.67;
    let dist = (dx * dx + dy * dy).sqrt();
    let in_ring = (0.09..=0.20).contains(&dist) && !(u > 0.44 && v < 0.64);
    // Vertical stem
    let in_stem = (0.50..=0.61).contains(&u) && (0.20..=0.67).contains(&v);
    // Top-right curved flag
    let fdx = u - 0.77;
    let fdy = v - 0.20;
    let fdist = (fdx * fdx + fdy * fdy).sqrt();
    let in_flag = (0.14..=0.25).contains(&fdist) && u >= 0.52 && (0.20..=0.44).contains(&v);
    in_ring || in_stem || in_flag
}

/// Samples a crisp vector platform logo at normalized `(u, v) in [0, 1]^2`, returning unpremultiplied RGBA.
fn sample_platform_icon(platform: ChatPlatform, u: f32, v: f32) -> [u8; 4] {
    match platform {
        ChatPlatform::Twitch => {
            // Iconic Twitch purple speech-bubble silhouette + white inner screen + two eye bars
            let in_main = inside_rounded_rect(u, v, 0.08, 0.06, 0.94, 0.78, 0.14);
            let in_tail = inside_triangle(u, v, 0.24, 0.76, 0.46, 0.76, 0.24, 0.96);
            if !in_main && !in_tail {
                return [0, 0, 0, 0];
            }
            let in_screen = inside_rounded_rect(u, v, 0.22, 0.18, 0.82, 0.64, 0.06);
            let in_left_eye = (0.43..=0.51).contains(&u) && (0.29..=0.50).contains(&v);
            let in_right_eye = (0.62..=0.70).contains(&u) && (0.29..=0.50).contains(&v);
            if in_screen && !in_left_eye && !in_right_eye {
                [255, 255, 255, 255]
            } else {
                [145, 70, 255, 255]
            }
        }
        ChatPlatform::TikTok => {
            if !inside_rounded_rect(u, v, 0.04, 0.04, 0.96, 0.96, 0.24) {
                return [0, 0, 0, 0];
            }
            let white = inside_tiktok_note(u, v);
            let cyan = inside_tiktok_note(u + 0.055, v + 0.045);
            let pink = inside_tiktok_note(u - 0.055, v - 0.045);
            if white {
                [255, 255, 255, 255]
            } else if cyan {
                [37, 244, 238, 255]
            } else if pink {
                [254, 44, 85, 255]
            } else {
                [14, 16, 22, 245]
            }
        }
        ChatPlatform::YouTube => {
            // Crisp YouTube crimson landscape pill + centered white play triangle
            if !inside_rounded_rect(u, v, 0.02, 0.14, 0.98, 0.86, 0.20) {
                return [0, 0, 0, 0];
            }
            if inside_triangle(u, v, 0.40, 0.31, 0.40, 0.69, 0.72, 0.50) {
                [255, 255, 255, 255]
            } else {
                [255, 0, 51, 255]
            }
        }
        ChatPlatform::Kick => {
            // Neon Kick green rounded square + bold geometric black K
            if !inside_rounded_rect(u, v, 0.05, 0.05, 0.95, 0.95, 0.20) {
                return [0, 0, 0, 0];
            }
            let stem = (0.24..=0.40).contains(&u) && (0.20..=0.80).contains(&v);
            let upper_leg = dist_to_segment(u, v, 0.36, 0.50, 0.74, 0.22) <= 0.105;
            let lower_leg = dist_to_segment(u, v, 0.42, 0.48, 0.75, 0.78) <= 0.105;
            if stem || upper_leg || lower_leg {
                [10, 12, 16, 255]
            } else {
                [83, 252, 24, 255]
            }
        }
        ChatPlatform::System => {
            if !inside_rounded_rect(u, v, 0.05, 0.05, 0.95, 0.95, 0.24) {
                return [0, 0, 0, 0];
            }
            let top_bolt = inside_triangle(u, v, 0.58, 0.15, 0.26, 0.55, 0.54, 0.55);
            let bot_bolt = inside_triangle(u, v, 0.44, 0.45, 0.74, 0.45, 0.42, 0.85);
            if top_bolt || bot_bolt {
                [10, 14, 20, 255]
            } else {
                [34, 211, 238, 255]
            }
        }
    }
}

/// Draws a 2x2 supersampled anti-aliased platform logo with a soft drop shadow into the BGRA canvas.
fn draw_platform_icon_aa(
    dst: &mut [u8],
    width: usize,
    height: usize,
    platform: ChatPlatform,
    origin_x: i32,
    origin_y: i32,
    size: i32,
) {
    let sz = size.max(12);
    let inv_sz = 1.0 / sz as f32;
    const OFFSETS: [f32; 2] = [0.25, 0.75];

    // Subtle 1px drop shadow behind the icon so it pops over light or dark gameplay
    for py in 0..sz {
        for px in 0..sz {
            let mut a_sum = 0u32;
            for oy in OFFSETS {
                for ox in OFFSETS {
                    let u = (px as f32 + ox) * inv_sz;
                    let v = (py as f32 + oy) * inv_sz;
                    a_sum += sample_platform_icon(platform, u, v)[3] as u32;
                }
            }
            let a = (a_sum / 4) as u8;
            if a > 0 {
                let sh_a = ((a as u32 * 165) / 255) as u8;
                blend_over_premul_bgra(
                    dst,
                    width,
                    height,
                    origin_x + px + 1,
                    origin_y + py + 1,
                    0,
                    0,
                    0,
                    sh_a,
                );
            }
        }
    }

    // Crisp foreground 2x2 supersampled icon
    for py in 0..sz {
        for px in 0..sz {
            let mut r_sum = 0u32;
            let mut g_sum = 0u32;
            let mut b_sum = 0u32;
            let mut a_sum = 0u32;
            for oy in OFFSETS {
                for ox in OFFSETS {
                    let u = (px as f32 + ox) * inv_sz;
                    let v = (py as f32 + oy) * inv_sz;
                    let c = sample_platform_icon(platform, u, v);
                    let a = c[3] as u32;
                    r_sum += c[0] as u32 * a;
                    g_sum += c[1] as u32 * a;
                    b_sum += c[2] as u32 * a;
                    a_sum += a;
                }
            }
            if a_sum > 0 {
                let a = (a_sum / 4).min(255) as u8;
                let r = (r_sum / a_sum).min(255) as u8;
                let g = (g_sum / a_sum).min(255) as u8;
                let b = (b_sum / a_sum).min(255) as u8;
                blend_over_premul_bgra(dst, width, height, origin_x + px, origin_y + py, r, g, b, a);
            }
        }
    }
}

/// Paints a translucent placement guide frame + corner resize grip ONLY when unlocked (`!click_through`).
fn draw_unlocked_placement_frame(dst: &mut [u8], width: usize, height: usize) {
    let w = width as i32;
    let h = height as i32;
    // Fast direct premultiplied fill so every pixel inside is clickable for smooth dragging
    // Unpremul (10, 14, 22, 56) -> premul BGRA [5, 3, 2, 56]
    let (dst_px, _) = dst.as_chunks_mut::<4>();
    for px in dst_px {
        px[0] = 5;
        px[1] = 3;
        px[2] = 2;
        px[3] = 56;
    }
    // Crisp 1px dashed cyan perimeter border
    for x in 0..w {
        if (x / 6) % 2 == 0 {
            blend_over_premul_bgra(dst, width, height, x, 0, 34, 211, 238, 220);
            blend_over_premul_bgra(dst, width, height, x, h - 1, 34, 211, 238, 220);
        }
    }
    for y in 0..h {
        if (y / 6) % 2 == 0 {
            blend_over_premul_bgra(dst, width, height, 0, y, 34, 211, 238, 220);
            blend_over_premul_bgra(dst, width, height, w - 1, y, 34, 211, 238, 220);
        }
    }
    // Subtle header tint strip
    let hdr_h = 22.min(h) as usize;
    for y in 1..hdr_h {
        let row = &mut dst[(y * width + 1) * 4..(y * width + width.saturating_sub(1)) * 4];
        let (row_px, _) = row.as_chunks_mut::<4>();
        for px in row_px {
            // Premul (14, 20, 30, 145) -> BGRA [17, 11, 8, 145]
            px[0] = 17;
            px[1] = 11;
            px[2] = 8;
            px[3] = 145;
        }
    }
    // Highlighted bottom-right diagonal resize grip (3 crisp cyan bars)
    for d in [5, 10, 15] {
        for k in 0..d {
            let gx = w - 2 - k;
            let gy = h - 2 - (d - 1 - k);
            blend_over_premul_bgra(dst, width, height, gx, gy, 34, 211, 238, 240);
            blend_over_premul_bgra(dst, width, height, gx - 1, gy, 34, 211, 238, 170);
        }
    }
}

/// Composites grayscale antialiased text coverage from a black scratch DIB onto `dst` with a
/// soft readability shadow + optional two-tone author/body coloring.
#[allow(clippy::too_many_arguments)]
fn composite_text_with_shadow(
    dst: &mut [u8],
    scratch: &[u8],
    width: usize,
    height: usize,
    clip: RECT,
    author_end_x: i32,
    first_line_bottom_y: i32,
    author_rgb: [u8; 3],
    body_rgb: [u8; 3],
) {
    let x0 = clip.left.max(0);
    let y0 = clip.top.max(0);
    let x1 = clip.right.min(width as i32);
    let y1 = clip.bottom.min(height as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    // Pass 1: Soft dark shadow + micro-outline for instant legibility over bright or dark games
    for y in y0..y1 {
        let row_off = (y as usize) * width;
        for x in x0..x1 {
            let cov = scratch[(row_off + (x as usize)) * 4 + 1]; // green channel of white-on-black AA
            if cov == 0 {
                continue;
            }
            let outline_a = ((cov as u32 * 135) / 255) as u8;
            let drop1_a = ((cov as u32 * 225) / 255) as u8;
            let drop2_a = ((cov as u32 * 115) / 255) as u8;

            blend_over_premul_bgra(dst, width, height, x - 1, y, 0, 0, 0, outline_a);
            blend_over_premul_bgra(dst, width, height, x + 1, y, 0, 0, 0, outline_a);
            blend_over_premul_bgra(dst, width, height, x, y - 1, 0, 0, 0, outline_a);
            blend_over_premul_bgra(dst, width, height, x, y + 1, 0, 0, 0, outline_a);
            blend_over_premul_bgra(dst, width, height, x + 1, y + 1, 0, 0, 0, drop1_a);
            blend_over_premul_bgra(dst, width, height, x + 2, y + 2, 0, 0, 0, drop2_a);
        }
    }

    // Pass 2: Crisp foreground glyphs
    for y in y0..y1 {
        let row_off = (y as usize) * width;
        for x in x0..x1 {
            let cov = scratch[(row_off + (x as usize)) * 4 + 1];
            if cov == 0 {
                continue;
            }
            let col = if y < first_line_bottom_y && x < author_end_x {
                author_rgb
            } else {
                body_rgb
            };
            blend_over_premul_bgra(dst, width, height, x, y, col[0], col[1], col[2], cov);
        }
    }
}

/// Renders the entire per-pixel-alpha HUD surface and pushes it atomically via `UpdateLayeredWindow`.
unsafe fn render_layered_hud(hwnd: HWND) {
    let (cfg, raw_lines) = match hud_state().lock() {
        Ok(g) => (g.config.clone(), g.lines.clone()),
        Err(_) => return,
    };

    let (lines, next_expire_ms) =
        filter_active_hud_lines(&raw_lines, cfg.auto_hide_secs, Instant::now());
    unsafe {
        if let Some(ms) = next_expire_ms {
            let _ = SetTimer(Some(hwnd), TIMER_HUD_EXPIRE, ms, None);
        } else {
            let _ = KillTimer(Some(hwnd), TIMER_HUD_EXPIRE);
        }
    }

    unsafe {
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_err() {
            return;
        }
        let w = (wr.right - wr.left).clamp(HUD_MIN_W, HUD_MAX_W);
        let h = (wr.bottom - wr.top).clamp(HUD_MIN_H, HUD_MAX_H);
        let wu = w as usize;
        let hu = h as usize;

        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return;
        }

        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let scratch_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() || scratch_dc.is_invalid() {
            if !mem_dc.is_invalid() {
                let _ = DeleteDC(mem_dc);
            }
            if !scratch_dc.is_invalid() {
                let _ = DeleteDC(scratch_dc);
            }
            let _ = ReleaseDC(None, screen_dc);
            return;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut dst_bits: *mut c_void = std::ptr::null_mut();
        let mut scratch_bits: *mut c_void = std::ptr::null_mut();
        let Ok(dst_bmp) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut dst_bits, None, 0)
        else {
            let _ = DeleteDC(mem_dc);
            let _ = DeleteDC(scratch_dc);
            let _ = ReleaseDC(None, screen_dc);
            return;
        };
        let Ok(scratch_bmp) =
            CreateDIBSection(Some(scratch_dc), &bmi, DIB_RGB_COLORS, &mut scratch_bits, None, 0)
        else {
            let _ = DeleteObject(dst_bmp.into());
            let _ = DeleteDC(mem_dc);
            let _ = DeleteDC(scratch_dc);
            let _ = ReleaseDC(None, screen_dc);
            return;
        };

        let old_dst = SelectObject(mem_dc, dst_bmp.into());
        let old_scratch = SelectObject(scratch_dc, scratch_bmp.into());

        let byte_len = wu * hu * 4;
        let dst = std::slice::from_raw_parts_mut(dst_bits as *mut u8, byte_len);
        let scratch = std::slice::from_raw_parts_mut(scratch_bits as *mut u8, byte_len);
        dst.fill(0); // 100% pure transparent background!

        let font_face = to_wide("Segoe UI");
        let font_h = cfg.font_size.clamp(11, 30);
        // FONT_QUALITY(4) = ANTIALIASED_QUALITY (pure grayscale AA, zero ClearType color fringes!)
        let header_font = CreateFontW(
            13,
            0,
            0,
            0,
            FW_BOLD.0 as i32,
            0,
            0,
            0,
            FONT_CHARSET(0),
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            FONT_QUALITY(4),
            0,
            PCWSTR(font_face.as_ptr()),
        );
        let body_font = CreateFontW(
            font_h,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            FONT_CHARSET(0),
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            FONT_QUALITY(4),
            0,
            PCWSTR(font_face.as_ptr()),
        );

        let _ = SetBkMode(scratch_dc, TRANSPARENT);
        SetTextColor(scratch_dc, rgb(255, 255, 255));
        let old_font = SelectObject(scratch_dc, header_font.into());

        let top_limit = if !cfg.click_through {
            draw_unlocked_placement_frame(dst, wu, hu);
            // Draw placement hint inside unlocked top strip
            scratch.fill(0);
            let mut hdr_w: Vec<u16> = "DRAG TO MOVE  ·  DRAG CORNERS TO RESIZE"
                .encode_utf16()
                .collect();
            let mut hdr_r = RECT {
                left: 8,
                top: 4,
                right: (w - 8).max(8),
                bottom: 21,
            };
            DrawTextW(
                scratch_dc,
                &mut hdr_w,
                &mut hdr_r,
                DT_LEFT | DT_SINGLELINE | DT_NOPREFIX,
            );
            composite_text_with_shadow(
                dst,
                scratch,
                wu,
                hu,
                hdr_r,
                w,
                22,
                [34, 211, 238],
                [34, 211, 238],
            );
            26
        } else {
            4
        };

        let _ = SelectObject(scratch_dc, body_font.into());

        let pad_x = 8;
        let icon_size = (font_h + 1).clamp(14, 28);
        let icon_gap = 6;
        let text_left = pad_x + icon_size + icon_gap;
        let max_right = (w - pad_x).max(text_left + 40);
        let mut cursor_y = h - 8;

        // Measure single-line height once for accurate author-line coloring & icon alignment
        let mut line_sample: Vec<u16> = "Ag".encode_utf16().collect();
        let mut line_calc = RECT {
            left: 0,
            top: 0,
            right: 200,
            bottom: 0,
        };
        let single_line_h = DrawTextW(
            scratch_dc,
            &mut line_sample,
            &mut line_calc,
            DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_CALCRECT,
        )
        .max(font_h);

        if lines.is_empty() {
            // Only show a faint waiting hint while positioning (`!click_through`), keeping
            // locked screen 100% spotless until a real message arrives!
            if !cfg.click_through {
                scratch.fill(0);
                let mut empty_w: Vec<u16> = "Chat messages will float here with no background..."
                    .encode_utf16()
                    .collect();
                let mut r = RECT {
                    left: pad_x,
                    top: top_limit + 8,
                    right: (w - pad_x).max(pad_x + 40),
                    bottom: h - 10,
                };
                DrawTextW(
                    scratch_dc,
                    &mut empty_w,
                    &mut r,
                    DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
                );
                composite_text_with_shadow(
                    dst,
                    scratch,
                    wu,
                    hu,
                    r,
                    0,
                    0,
                    [180, 192, 210],
                    [180, 192, 210],
                );
            }
        } else {
            for line in lines.iter().rev() {
                if cursor_y <= top_limit + single_line_h {
                    break;
                }

                let author_col = if line.platform == ChatPlatform::System {
                    [34, 211, 238]
                } else {
                    boost_author_color(line.author_rgb)
                };

                // Measure author prefix width once (used by both emote & plain-text paths)
                let author_prefix = format!("{}: ", line.author);
                let mut pref_w_utf16: Vec<u16> = author_prefix.encode_utf16().collect();
                let mut pref_calc = RECT {
                    left: 0,
                    top: 0,
                    right: max_right - text_left,
                    bottom: 0,
                };
                DrawTextW(
                    scratch_dc,
                    &mut pref_w_utf16,
                    &mut pref_calc,
                    DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_CALCRECT,
                );
                let author_w = pref_calc.right.min(max_right - text_left);

                if cfg.show_emotes && !line.emotes.is_empty() {
                    // Inline wrapped layout mixing crisp text words + cached emote pictures!
                    let emote_h = (single_line_h + 6).clamp(18, 34);
                    let line_step = emote_h.max(single_line_h) + 3;
                    let max_line_w = (max_right - text_left).max(40);
                    let tokens = tokenize_body_with_emotes(&line.body, &line.emotes);

                    struct PlacedItem {
                        line_idx: i32,
                        x_off: i32,
                        w: i32,
                        content: PlacedContent,
                    }
                    enum PlacedContent {
                        Author(String),
                        Word(String),
                        Sprite(CachedEmoteSprite),
                    }

                    let mut placed: Vec<PlacedItem> = Vec::with_capacity(tokens.len() + 1);
                    placed.push(PlacedItem {
                        line_idx: 0,
                        x_off: 0,
                        w: author_w,
                        content: PlacedContent::Author(author_prefix),
                    });

                    let mut cur_line = 0i32;
                    let mut cur_x = author_w;
                    let gap_px = 5i32;

                    for tok in tokens {
                        match tok {
                            HudBodyToken::Emote { fallback, url } => {
                                if let Some(sprite) = get_or_fetch_emote(&url, hwnd) {
                                    let ew = ((sprite.width as f32
                                        * (emote_h as f32 / sprite.height.max(1) as f32))
                                        .round() as i32)
                                        .clamp(16, (emote_h * 3).min(max_line_w));
                                    if cur_x > 0 && cur_x + ew > max_line_w {
                                        cur_line += 1;
                                        cur_x = 0;
                                    }
                                    placed.push(PlacedItem {
                                        line_idx: cur_line,
                                        x_off: cur_x,
                                        w: ew,
                                        content: PlacedContent::Sprite(sprite),
                                    });
                                    cur_x += ew + gap_px;
                                } else {
                                    let mut w_u16: Vec<u16> = fallback.encode_utf16().collect();
                                    let mut wc = RECT {
                                        left: 0,
                                        top: 0,
                                        right: max_line_w,
                                        bottom: 0,
                                    };
                                    DrawTextW(
                                        scratch_dc,
                                        &mut w_u16,
                                        &mut wc,
                                        DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_CALCRECT,
                                    );
                                    let ww = wc.right.min(max_line_w);
                                    if cur_x > 0 && cur_x + ww > max_line_w {
                                        cur_line += 1;
                                        cur_x = 0;
                                    }
                                    placed.push(PlacedItem {
                                        line_idx: cur_line,
                                        x_off: cur_x,
                                        w: ww,
                                        content: PlacedContent::Word(fallback),
                                    });
                                    cur_x += ww + gap_px;
                                }
                            }
                            HudBodyToken::Text(word) => {
                                let mut w_u16: Vec<u16> = word.encode_utf16().collect();
                                let mut wc = RECT {
                                    left: 0,
                                    top: 0,
                                    right: max_line_w,
                                    bottom: 0,
                                };
                                DrawTextW(
                                    scratch_dc,
                                    &mut w_u16,
                                    &mut wc,
                                    DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_CALCRECT,
                                );
                                let ww = wc.right.min(max_line_w);
                                if cur_x > 0 && cur_x + ww > max_line_w {
                                    cur_line += 1;
                                    cur_x = 0;
                                }
                                placed.push(PlacedItem {
                                    line_idx: cur_line,
                                    x_off: cur_x,
                                    w: ww,
                                    content: PlacedContent::Word(word),
                                });
                                cur_x += ww + gap_px;
                            }
                        }
                    }

                    let row_h = ((cur_line + 1) * line_step).max(icon_size);
                    let row_top = cursor_y - row_h;
                    if row_top < top_limit {
                        break;
                    }

                    // Draw platform icon aligned with line 1
                    let icon_y = row_top + ((line_step - icon_size) / 2).max(0);
                    draw_platform_icon_aa(dst, wu, hu, line.platform, pad_x, icon_y, icon_size);

                    // Clear this row band once in scratch DIB
                    let band_top = row_top.max(0) as usize;
                    let band_bot = (cursor_y + 2).min(h) as usize;
                    if band_top < band_bot {
                        scratch[band_top * wu * 4..band_bot * wu * 4].fill(0);
                    }

                    // Draw all text segments into scratch DIB, then composite once; blit sprites directly
                    let mut sprites_to_blit: Vec<(i32, i32, i32, i32, CachedEmoteSprite)> =
                        Vec::new();
                    for item in placed {
                        let iy = row_top + item.line_idx * line_step;
                        let ix = text_left + item.x_off;
                        match item.content {
                            PlacedContent::Author(s) | PlacedContent::Word(s) => {
                                let text_y = iy + ((line_step - single_line_h) / 2).max(0);
                                let mut w_u16: Vec<u16> = s.encode_utf16().collect();
                                let mut r = RECT {
                                    left: ix,
                                    top: text_y,
                                    right: (ix + item.w + 4).min(max_right),
                                    bottom: (text_y + single_line_h + 2).min(h),
                                };
                                DrawTextW(
                                    scratch_dc,
                                    &mut w_u16,
                                    &mut r,
                                    DT_LEFT | DT_SINGLELINE | DT_NOPREFIX,
                                );
                            }
                            PlacedContent::Sprite(sprite) => {
                                let ey = iy + ((line_step - emote_h) / 2).max(0);
                                sprites_to_blit.push((ix, ey, item.w, emote_h, sprite));
                            }
                        }
                    }

                    let draw_rect = RECT {
                        left: text_left,
                        top: row_top,
                        right: max_right,
                        bottom: cursor_y,
                    };
                    composite_text_with_shadow(
                        dst,
                        scratch,
                        wu,
                        hu,
                        draw_rect,
                        (text_left + author_w).min(max_right),
                        row_top + line_step,
                        author_col,
                        [246, 249, 255],
                    );

                    for (sx, sy, sw, sh, sprite) in sprites_to_blit {
                        blit_emote_rgba(dst, wu, hu, &sprite, sx, sy, sw, sh);
                    }

                    cursor_y = row_top - 6;
                    continue;
                }

                let full_text = format!("{}: {}", line.author, line.body);
                let mut wide: Vec<u16> = full_text.encode_utf16().collect();

                let mut calc = RECT {
                    left: text_left,
                    top: 0,
                    right: max_right,
                    bottom: 0,
                };
                let measured_h = DrawTextW(
                    scratch_dc,
                    &mut wide,
                    &mut calc,
                    DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_CALCRECT,
                )
                .max(single_line_h);

                let row_h = measured_h.max(icon_size);
                let row_top = cursor_y - row_h;
                if row_top < top_limit {
                    break;
                }

                let author_end_x = (text_left + author_w).min(max_right);

                // Clear only this row's band in scratch DIB for max speed
                let band_top = row_top.max(0) as usize;
                let band_bot = (cursor_y + 2).min(h) as usize;
                if band_top < band_bot {
                    scratch[band_top * wu * 4..band_bot * wu * 4].fill(0);
                }

                let mut draw_rect = RECT {
                    left: text_left,
                    top: row_top,
                    right: max_right,
                    bottom: cursor_y,
                };
                DrawTextW(
                    scratch_dc,
                    &mut wide,
                    &mut draw_rect,
                    DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
                );

                // Draw crisp anti-aliased platform logo aligned with the first line of text
                let icon_y = row_top + ((single_line_h - icon_size) / 2).max(0);
                draw_platform_icon_aa(dst, wu, hu, line.platform, pad_x, icon_y, icon_size);

                // Composite shadowed + colored author & crisp white message body
                composite_text_with_shadow(
                    dst,
                    scratch,
                    wu,
                    hu,
                    draw_rect,
                    author_end_x,
                    row_top + single_line_h,
                    author_col,
                    [246, 249, 255],
                );

                cursor_y = row_top - 6;
            }
        }

        // Apply global user opacity cleanly via BLENDFUNCTION.SourceConstantAlpha
        let global_alpha = (cfg.opacity.clamp(0.20, 1.0) * 255.0).round() as u8;
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: global_alpha,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let pt_dst = POINT {
            x: wr.left,
            y: wr.top,
        };
        let pt_src = POINT { x: 0, y: 0 };
        let sz = SIZE { cx: w, cy: h };

        let _ = UpdateLayeredWindow(
            hwnd,
            Some(screen_dc),
            Some(&pt_dst),
            Some(&sz),
            Some(mem_dc),
            Some(&pt_src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );

        let _ = SelectObject(scratch_dc, old_font);
        let _ = SelectObject(mem_dc, old_dst);
        let _ = SelectObject(scratch_dc, old_scratch);
        let _ = DeleteObject(header_font.into());
        let _ = DeleteObject(body_font.into());
        let _ = DeleteObject(dst_bmp.into());
        let _ = DeleteObject(scratch_bmp.into());
        let _ = DeleteDC(mem_dc);
        let _ = DeleteDC(scratch_dc);
        let _ = ReleaseDC(None, screen_dc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_corner_positions_stay_inside_1080p_monitor() {
        for corner in [
            HudCorner::TopLeft,
            HudCorner::TopRight,
            HudCorner::BottomLeft,
            HudCorner::BottomRight,
        ] {
            let (x, y) = compute_hud_corner_pos(1920, 1080, 380, 300, corner);
            assert!((0..=1920 - 380).contains(&x));
            assert!((0..=1080 - 300).contains(&y));
        }
    }

    #[test]
    fn free_roam_rect_honors_custom_xy_and_clamps_sizes() {
        let cfg = ChatHudConfig {
            pos_x: Some(640),
            pos_y: Some(320),
            width: 500,
            height: 420,
            ..Default::default()
        };
        let (x, y, w, h) = resolve_hud_rect(1920, 1080, &cfg);
        assert_eq!((x, y, w, h), (640, 320, 500, 420));

        // Platform logos sample opaque foreground colors at center
        for platform in [
            ChatPlatform::Twitch,
            ChatPlatform::TikTok,
            ChatPlatform::YouTube,
            ChatPlatform::Kick,
            ChatPlatform::System,
        ] {
            let c = sample_platform_icon(platform, 0.5, 0.5);
            assert!(c[3] > 200, "platform {:?} icon should be opaque at center", platform);
        }
    }

    #[test]
    fn auto_hide_filters_expired_hud_messages_and_schedules_next_expiry() {
        let now = Instant::now();
        let make = |body: &str, age_secs: u64| HudRenderLine {
            platform: ChatPlatform::Twitch,
            author: "viewer".to_owned(),
            author_rgb: [255, 255, 255],
            body: body.to_owned(),
            emotes: Vec::new(),
            received_at: now - Duration::from_secs(age_secs),
        };
        let lines = vec![make("old", 65), make("mid", 45), make("fresh", 5)];

        // 60s auto-hide: drops "old" (65s), keeps "mid" (45s) & "fresh" (5s), wakes in ~15s
        let (active, next_ms) = filter_active_hud_lines(&lines, 60, now);
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].body, "mid");
        assert_eq!(active[1].body, "fresh");
        let ms = next_ms.expect("expected next expiry timer");
        assert!((14_500..=15_500).contains(&ms), "unexpected timer {ms}ms");

        // Never (0s): keeps every message with no timer wakeup
        let (all, none_ms) = filter_active_hud_lines(&lines, 0, now);
        assert_eq!(all.len(), 3);
        assert!(none_ms.is_none());
    }

    #[test]
    fn tokenizes_inline_chat_emotes_and_validates_trusted_cdns() {
        let url = "https://static-cdn.jtvnw.net/emoticons/v2/425618/static/dark/2.0";
        assert!(is_trusted_emote_url(url));
        assert!(is_trusted_emote_url("https://cdn.7tv.app/emote/abc/2x.webp"));
        assert!(!is_trusted_emote_url("https://evil.example.com/x.png"));

        let spans = vec![
            ChatEmoteSpan {
                start_char: 0,
                end_char: 2,
                url: url.to_owned(),
            },
            ChatEmoteSpan {
                start_char: 4,
                end_char: 6,
                url: url.to_owned(),
            },
        ];
        let toks = tokenize_body_with_emotes("LUL LUL nice shot", &spans);
        assert_eq!(
            toks,
            vec![
                HudBodyToken::Emote {
                    fallback: "LUL".to_owned(),
                    url: url.to_owned()
                },
                HudBodyToken::Emote {
                    fallback: "LUL".to_owned(),
                    url: url.to_owned()
                },
                HudBodyToken::Text("nice".to_owned()),
                HudBodyToken::Text("shot".to_owned()),
            ]
        );
    }
}
