//! Fast Win32 GDI/PrintWindow thumbnail snapshots for the Add Source visual picker.

use std::ffi::c_void;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GetDC, GetDIBits, GetMonitorInfoW, HALFTONE, HMONITOR, MONITORINFO,
    ReleaseDC, SRCCOPY, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindowVisible};
use windows_capture::monitor::Monitor;

pub const THUMB_WIDTH: u32 = 240;
pub const THUMB_HEIGHT: u32 = 135;

/// Small downscaled RGBA8 snapshot used for source picker preview cards.
#[derive(Debug, Clone)]
pub struct ThumbnailImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Captures a fast downscaled snapshot of the 0-based active monitor.
pub fn capture_monitor_thumbnail(monitor_index: usize) -> Option<ThumbnailImage> {
    let monitors = Monitor::enumerate().ok()?;
    let active: Vec<Monitor> = monitors
        .into_iter()
        .filter(|m| m.width().unwrap_or(0) > 0 && m.height().unwrap_or(0) > 0)
        .collect();
    let monitor = active.into_iter().nth(monitor_index)?;

    let hmon = HMONITOR(monitor.as_raw_hmonitor());
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };

    // SAFETY: Win32 GDI handles are paired with ReleaseDC/DeleteDC/DeleteObject before return.
    unsafe {
        if !GetMonitorInfoW(hmon, &mut info).as_bool() {
            return None;
        }
        let r = info.rcMonitor;
        let src_w = r.right - r.left;
        let src_h = r.bottom - r.top;
        if src_w <= 0 || src_h <= 0 {
            return None;
        }

        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let bmp = CreateCompatibleBitmap(screen_dc, THUMB_WIDTH as i32, THUMB_HEIGHT as i32);
        let old = SelectObject(mem_dc, bmp.into());

        SetStretchBltMode(mem_dc, HALFTONE);
        let _ = SetBrushOrgEx(mem_dc, 0, 0, None);
        let _ = StretchBlt(
            mem_dc,
            0,
            0,
            THUMB_WIDTH as i32,
            THUMB_HEIGHT as i32,
            Some(screen_dc),
            r.left,
            r.top,
            src_w,
            src_h,
            SRCCOPY,
        );

        let rgba = read_bitmap_rgba(mem_dc, bmp, THUMB_WIDTH, THUMB_HEIGHT);

        SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);

        rgba.map(|rgba| ThumbnailImage {
            width: THUMB_WIDTH,
            height: THUMB_HEIGHT,
            rgba,
        })
    }
}

/// Captures a fast downscaled snapshot of an open top-level window using `PrintWindow`.
pub fn capture_window_thumbnail(hwnd_raw: isize) -> Option<ThumbnailImage> {
    if hwnd_raw == 0 {
        return None;
    }
    let hwnd = HWND(hwnd_raw as *mut c_void);

    // SAFETY: Win32 GDI handles are paired with ReleaseDC/DeleteDC/DeleteObject before return.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
        let src_w = rect.right - rect.left;
        let src_h = rect.bottom - rect.top;
        if !(16..=8192).contains(&src_w) || !(16..=8192).contains(&src_h) {
            return None;
        }

        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return None;
        }

        // Capture full window into a temporary DC via PW_RENDERFULLCONTENT (2)
        let src_dc = CreateCompatibleDC(Some(screen_dc));
        let src_bmp = CreateCompatibleBitmap(screen_dc, src_w, src_h);
        let old_src = SelectObject(src_dc, src_bmp.into());

        // PW_RENDERFULLCONTENT = 2 renders modern DWM/DirectX/Chromium windows cleanly
        let ok = PrintWindow(hwnd, src_dc, PRINT_WINDOW_FLAGS(2)).as_bool()
            || PrintWindow(hwnd, src_dc, PRINT_WINDOW_FLAGS(0)).as_bool();

        let result = if ok {
            // Fit aspect ratio cleanly inside THUMB_WIDTH x THUMB_HEIGHT
            let scale = (THUMB_WIDTH as f32 / src_w as f32).min(THUMB_HEIGHT as f32 / src_h as f32);
            let dst_w = ((src_w as f32 * scale).round() as i32).clamp(1, THUMB_WIDTH as i32);
            let dst_h = ((src_h as f32 * scale).round() as i32).clamp(1, THUMB_HEIGHT as i32);
            let dst_x = (THUMB_WIDTH as i32 - dst_w) / 2;
            let dst_y = (THUMB_HEIGHT as i32 - dst_h) / 2;

            let dst_dc = CreateCompatibleDC(Some(screen_dc));
            let dst_bmp =
                CreateCompatibleBitmap(screen_dc, THUMB_WIDTH as i32, THUMB_HEIGHT as i32);
            let old_dst = SelectObject(dst_dc, dst_bmp.into());

            SetStretchBltMode(dst_dc, HALFTONE);
            let _ = SetBrushOrgEx(dst_dc, 0, 0, None);
            let _ = StretchBlt(
                dst_dc,
                dst_x,
                dst_y,
                dst_w,
                dst_h,
                Some(src_dc),
                0,
                0,
                src_w,
                src_h,
                SRCCOPY,
            );

            let rgba = read_bitmap_rgba(dst_dc, dst_bmp, THUMB_WIDTH, THUMB_HEIGHT);

            SelectObject(dst_dc, old_dst);
            let _ = DeleteObject(dst_bmp.into());
            let _ = DeleteDC(dst_dc);

            rgba.map(|rgba| ThumbnailImage {
                width: THUMB_WIDTH,
                height: THUMB_HEIGHT,
                rgba,
            })
        } else {
            None
        };

        SelectObject(src_dc, old_src);
        let _ = DeleteObject(src_bmp.into());
        let _ = DeleteDC(src_dc);
        ReleaseDC(None, screen_dc);

        result
    }
}

unsafe fn read_bitmap_rgba(
    dc: windows::Win32::Graphics::Gdi::HDC,
    bmp: windows::Win32::Graphics::Gdi::HBITMAP,
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32), // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut buf = vec![0u8; (width as usize) * (height as usize) * 4];
    let rows = unsafe {
        GetDIBits(
            dc,
            bmp,
            0,
            height,
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if rows == 0 {
        return None;
    }

    // GDI returns BGRA with 0 alpha — convert in-place to opaque RGBA
    let (chunks, _) = buf.as_chunks_mut::<4>();
    for px in chunks {
        px.swap(0, 2);
        px[3] = 255;
    }
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_primary_monitor_thumbnail_returns_expected_rgba_size() {
        let thumb = capture_monitor_thumbnail(0).expect("primary monitor thumbnail should succeed");
        assert_eq!(thumb.width, THUMB_WIDTH);
        assert_eq!(thumb.height, THUMB_HEIGHT);
        assert_eq!(
            thumb.rgba.len(),
            (THUMB_WIDTH as usize) * (THUMB_HEIGHT as usize) * 4
        );
    }

    #[test]
    fn capture_window_thumbnail_rejects_null_hwnd() {
        assert!(capture_window_thumbnail(0).is_none());
    }
}
