//! Native Win32 transparent, always-on-top, click-through In-Game Chat HUD for 1-monitor streamers.
//!
//! Architecture:
//! - Runs a dedicated zero-idle-CPU Win32 message thread (`GetMessageW`, sleeps at 0.0% CPU until
//!   a new chat message or config update arrives).
//! - Uses `WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` (+ `WS_EX_TRANSPARENT`
//!   when click-through is enabled) so it NEVER steals focus or mouse clicks from fullscreen/borderless games.
//! - Uses `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` when `hide_from_capture` is enabled so
//!   only YOU see the HUD on your single monitor while your stream stays clean!

use crate::config::{ChatHudConfig, HudCorner};
use rustcast_chat::{ChatPlatform, UnifiedChatMessage};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DT_LEFT, DT_NOPREFIX, DT_WORDBREAK, DeleteObject,
    DrawTextW, EndPaint, FONT_CHARSET, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY,
    FW_BOLD, FW_NORMAL, FillRect, InvalidateRect, PAINTSTRUCT, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE, GetClientRect,
    GetMessageW, GetSystemMetrics, GetWindowLongW, HTCAPTION, HWND_TOPMOST, LWA_ALPHA, MSG,
    PostMessageW, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetLayeredWindowAttributes,
    SetWindowDisplayAffinity, SetWindowLongW, SetWindowPos, ShowWindow, TranslateMessage,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_APP, WM_DESTROY, WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::PCWSTR;

const WM_HUD_UPDATE: u32 = WM_APP + 17;
const WM_HUD_QUIT: u32 = WM_APP + 18;

#[derive(Clone)]
struct HudRenderLine {
    platform: ChatPlatform,
    author: String,
    author_rgb: [u8; 3],
    body: String,
}

struct HudSharedState {
    config: ChatHudConfig,
    lines: Vec<HudRenderLine>,
    /// Incremented when corner/width/height changed so the HUD repositions cleanly
    /// without overriding manual drags when only chat messages arrive.
    geometry_gen: u64,
}

static GLOBAL_HUD_STATE: OnceLock<Arc<Mutex<HudSharedState>>> = OnceLock::new();

fn hud_state() -> &'static Arc<Mutex<HudSharedState>> {
    GLOBAL_HUD_STATE.get_or_init(|| {
        Arc::new(Mutex::new(HudSharedState {
            config: ChatHudConfig::default(),
            lines: Vec::new(),
            geometry_gen: 1,
        }))
    })
}

/// Computes `(x, y)` screen coordinates for anchoring the Chat HUD to one of the 4 monitor corners.
pub fn compute_hud_corner_pos(
    screen_w: i32,
    screen_h: i32,
    hud_w: i32,
    hud_h: i32,
    corner: HudCorner,
) -> (i32, i32) {
    let margin_x = 18;
    let margin_top = 42;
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

/// Handle to the background native Win32 1-monitor transparent Chat HUD window.
pub struct ChatOverlayHud {
    hwnd_raw: Arc<AtomicIsize>,
    worker: Option<JoinHandle<()>>,
    last_config: ChatHudConfig,
    last_msg_count: usize,
    last_msg_tail: String,
}

impl ChatOverlayHud {
    pub fn start(initial_cfg: ChatHudConfig) -> Self {
        if let Ok(mut guard) = hud_state().lock() {
            guard.config = initial_cfg.clone();
            guard.geometry_gen = guard.geometry_gen.wrapping_add(1);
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
            last_msg_tail: String::new(),
        }
    }

    /// Synchronizes config & latest unified chat messages to the transparent overlay window
    /// only when something actually changed (0.0% idle CPU).
    pub fn sync(&mut self, cfg: &ChatHudConfig, messages: &[UnifiedChatMessage]) {
        let cfg_changed = *cfg != self.last_config;
        let tail_key = messages
            .last()
            .map(|m| format!("{}:{}", m.author, m.body))
            .unwrap_or_default();
        let msgs_changed = messages.len() != self.last_msg_count || tail_key != self.last_msg_tail;

        if !cfg_changed && !msgs_changed {
            return;
        }

        let geom_changed = cfg.corner != self.last_config.corner
            || cfg.width != self.last_config.width
            || cfg.height != self.last_config.height;

        self.last_config = cfg.clone();
        self.last_msg_count = messages.len();
        self.last_msg_tail = tail_key;

        if let Ok(mut guard) = hud_state().lock() {
            guard.config = cfg.clone();
            if geom_changed {
                guard.geometry_gen = guard.geometry_gen.wrapping_add(1);
            }
            let start = messages.len().saturating_sub(14);
            guard.lines = messages[start..]
                .iter()
                .map(|m| HudRenderLine {
                    platform: m.platform,
                    author: m.author.clone(),
                    author_rgb: m.author_rgb,
                    body: m.body.clone(),
                })
                .collect();
        }

        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_HUD_UPDATE, WPARAM(0), LPARAM(0));
            }
        }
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

fn platform_tag_and_color(p: ChatPlatform) -> (&'static str, COLORREF) {
    match p {
        ChatPlatform::Twitch => ("TW", rgb(169, 112, 255)),
        ChatPlatform::TikTok => ("TT", rgb(254, 44, 85)),
        ChatPlatform::YouTube => ("YT", rgb(239, 68, 68)),
        ChatPlatform::Kick => ("KK", rgb(83, 252, 24)),
        ChatPlatform::System => ("VC", rgb(34, 211, 238)),
    }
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

        // Translucent window alpha (60..245 so text stays legible and see-through)
        let alpha = (cfg.opacity.clamp(0.20, 0.96) * 255.0).round() as u8;
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);

        // Hide from Display Capture so viewers don't see a duplicate chat box on stream!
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
            let w = cfg.width.clamp(220, 640);
            let h = cfg.height.clamp(140, 620);
            let (x, y) = compute_hud_corner_pos(sw, sh, w, h, cfg.corner);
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
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            );
            let _ = InvalidateRect(Some(hwnd), None, true);
        } else {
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
            350,
            260,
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

unsafe extern "system" fn hud_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_NCHITTEST => {
            // When unlocked (click_through == false), dragging anywhere moves the HUD smoothly!
            let click_through = hud_state()
                .lock()
                .map(|g| g.config.click_through)
                .unwrap_or(true);
            if click_through {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            } else {
                LRESULT(HTCAPTION as isize)
            }
        }
        WM_PAINT => {
            unsafe { paint_hud(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn paint_hud(hwnd: HWND) {
    let (cfg, lines) = match hud_state().lock() {
        Ok(g) => (g.config.clone(), g.lines.clone()),
        Err(_) => return,
    };

    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_invalid() {
            return;
        }

        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);

        // Obsidian dark glass background
        let bg_brush = CreateSolidBrush(rgb(9, 12, 18));
        FillRect(hdc, &client, bg_brush);
        let _ = DeleteObject(bg_brush.into());

        // Crisp 1px perimeter border (cyan when movable/unlocked, slate when locked click-through)
        let border_col = if cfg.click_through {
            rgb(44, 52, 68)
        } else {
            rgb(34, 211, 238)
        };
        let border_brush = CreateSolidBrush(border_col);
        let top_bar = RECT {
            left: 0,
            top: 0,
            right: client.right,
            bottom: 2,
        };
        let bot_bar = RECT {
            left: 0,
            top: (client.bottom - 1).max(0),
            right: client.right,
            bottom: client.bottom,
        };
        let left_bar = RECT {
            left: 0,
            top: 0,
            right: 1,
            bottom: client.bottom,
        };
        let right_bar = RECT {
            left: (client.right - 1).max(0),
            top: 0,
            right: client.right,
            bottom: client.bottom,
        };
        FillRect(hdc, &top_bar, border_brush);
        FillRect(hdc, &bot_bar, border_brush);
        FillRect(hdc, &left_bar, border_brush);
        FillRect(hdc, &right_bar, border_brush);
        let _ = DeleteObject(border_brush.into());

        let _ = SetBkMode(hdc, TRANSPARENT);
        let font_face = to_wide("Segoe UI");
        let font_h = cfg.font_size.clamp(12, 24);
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
            FONT_QUALITY(5), // CLEARTYPE_QUALITY
            0,
            PCWSTR(font_face.as_ptr()),
        );
        let body_font = CreateFontW(
            font_h,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            FONT_CHARSET(0),
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            FONT_QUALITY(5),
            0,
            PCWSTR(font_face.as_ptr()),
        );

        // Compact HUD header strip
        let hdr_bg = CreateSolidBrush(rgb(15, 19, 27));
        let hdr_rect = RECT {
            left: 1,
            top: 2,
            right: (client.right - 1).max(1),
            bottom: 24,
        };
        FillRect(hdc, &hdr_rect, hdr_bg);
        let _ = DeleteObject(hdr_bg.into());

        let old_font = SelectObject(hdc, header_font.into());
        SetTextColor(
            hdc,
            if cfg.click_through {
                rgb(127, 138, 159)
            } else {
                rgb(34, 211, 238)
            },
        );
        let hdr_text = if cfg.click_through {
            "VANTACAST CHAT HUD  (CLICK-THROUGH)"
        } else {
            "VANTACAST CHAT HUD  (DRAG TO MOVE)"
        };
        let mut hdr_w: Vec<u16> = hdr_text.encode_utf16().collect();
        let mut hdr_text_rect = RECT {
            left: 10,
            top: 5,
            right: (client.right - 8).max(10),
            bottom: 22,
        };
        DrawTextW(hdc, &mut hdr_w, &mut hdr_text_rect, DT_LEFT | DT_NOPREFIX);

        // Draw newest messages bottom-to-top so latest chat is always visible at the bottom!
        let _ = SelectObject(hdc, body_font.into());
        let pad_x = 10;
        let max_right = (client.right - pad_x).max(pad_x + 40);
        let mut cursor_y = client.bottom - 8;

        if lines.is_empty() {
            SetTextColor(hdc, rgb(127, 138, 159));
            let mut empty_w: Vec<u16> = "Waiting for Twitch, YouTube, Kick, or TikTok chat..."
                .encode_utf16()
                .collect();
            let mut r = RECT {
                left: pad_x,
                top: 34,
                right: max_right,
                bottom: client.bottom - 8,
            };
            DrawTextW(
                hdc,
                &mut empty_w,
                &mut r,
                DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
            );
        } else {
            for line in lines.iter().rev() {
                if cursor_y <= 30 {
                    break;
                }
                let (tag, tag_col) = platform_tag_and_color(line.platform);
                let full_text = format!("[{tag}] {}: {}", line.author, line.body);
                let mut wide: Vec<u16> = full_text.encode_utf16().collect();

                // Measure wrapped height first
                let mut calc = RECT {
                    left: pad_x + 7,
                    top: 0,
                    right: max_right,
                    bottom: 0,
                };
                // DT_CALCRECT = 0x0400
                let measured_h = DrawTextW(
                    hdc,
                    &mut wide,
                    &mut calc,
                    DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | windows::Win32::Graphics::Gdi::DT_CALCRECT,
                )
                .max(font_h);

                let row_top = cursor_y - measured_h;
                if row_top < 28 {
                    break;
                }

                // Crisp 3px platform accent bar on the left of each message
                let bar_brush = CreateSolidBrush(tag_col);
                let bar_rect = RECT {
                    left: pad_x,
                    top: row_top + 2,
                    right: pad_x + 3,
                    bottom: cursor_y - 2,
                };
                FillRect(hdc, &bar_rect, bar_brush);
                let _ = DeleteObject(bar_brush.into());

                // Draw crisp message text (subtle tint using author/body contrast)
                let author_prefix = format!("[{tag}] {}: ", line.author);
                let mut draw_rect = RECT {
                    left: pad_x + 7,
                    top: row_top,
                    right: max_right,
                    bottom: cursor_y,
                };
                // Shadow pass (1px offset for crisp legibility over bright games)
                SetTextColor(hdc, rgb(0, 0, 0));
                let mut shadow_rect = RECT {
                    left: draw_rect.left + 1,
                    top: draw_rect.top + 1,
                    right: draw_rect.right + 1,
                    bottom: draw_rect.bottom + 1,
                };
                DrawTextW(
                    hdc,
                    &mut wide,
                    &mut shadow_rect,
                    DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
                );

                // Foreground crisp white body
                SetTextColor(hdc, rgb(237, 241, 247));
                DrawTextW(
                    hdc,
                    &mut wide,
                    &mut draw_rect,
                    DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
                );

                // Overlay colored "[TAG] Author:" prefix on first line
                let mut pref_w: Vec<u16> = author_prefix.encode_utf16().collect();
                let author_col = if line.platform == ChatPlatform::System {
                    rgb(34, 211, 238)
                } else {
                    rgb(line.author_rgb[0], line.author_rgb[1], line.author_rgb[2])
                };
                SetTextColor(hdc, author_col);
                let mut pref_rect = RECT {
                    left: pad_x + 7,
                    top: row_top,
                    right: max_right,
                    bottom: row_top + font_h + 4,
                };
                DrawTextW(hdc, &mut pref_w, &mut pref_rect, DT_LEFT | DT_NOPREFIX);

                cursor_y = row_top - 6;
            }
        }

        let _ = SelectObject(hdc, old_font);
        let _ = DeleteObject(header_font.into());
        let _ = DeleteObject(body_font.into());
        let _ = EndPaint(hwnd, &ps);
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
            let (x, y) = compute_hud_corner_pos(1920, 1080, 350, 260, corner);
            assert!(x >= 0 && x + 350 <= 1920, "x={x} out of bounds for {corner:?}");
            assert!(y >= 0 && y + 260 <= 1080, "y={y} out of bounds for {corner:?}");
        }
    }
}
