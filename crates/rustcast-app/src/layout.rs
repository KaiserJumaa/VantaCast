//! Pure layout math helpers for the RustCast preview viewport and OBS docks.

/// Computes the largest `[width, height]` rectangle that fits inside `available`
/// while preserving `frame`'s exact aspect ratio. Returns `[0.0, 0.0]` for invalid inputs.
#[cfg(test)]
pub fn fit_rect_preserving_aspect(available: [f32; 2], frame: [u32; 2]) -> [f32; 2] {
    if frame[0] == 0 || frame[1] == 0 {
        return [0.0, 0.0];
    }
    fit_rect_preserving_aspect_ratio(available, frame[0] as f32 / frame[1] as f32)
}

/// Computes the largest `[width, height]` rectangle that fits inside `available`
/// while preserving an arbitrary positive `aspect` ratio (used during smooth 16:9 <-> 9:16 transitions).
pub fn fit_rect_preserving_aspect_ratio(available: [f32; 2], aspect: f32) -> [f32; 2] {
    let avail_w = available[0];
    let avail_h = available[1];
    if avail_w <= 0.0 || avail_h <= 0.0 || !aspect.is_finite() || aspect <= 0.0 {
        return [0.0, 0.0];
    }

    let avail_aspect = avail_w / avail_h;

    if avail_aspect > aspect {
        let h = avail_h;
        let w = h * aspect;
        [w, h]
    } else {
        let w = avail_w;
        let h = w / aspect;
        [w, h]
    }
}

/// Computes bounded `[width, height]` for the anchored Add Source modal sheet so it never
/// stretches to full viewport width on large displays and stays comfortable on narrow windows.
pub fn compute_add_source_modal_size(viewport: [f32; 2]) -> [f32; 2] {
    let w = (viewport[0] - 48.0).clamp(320.0, 620.0);
    let h = (viewport[1] - 64.0).clamp(340.0, 560.0);
    [w, h]
}

/// Computes `(columns, card_width)` for source preview thumbnail cards inside the Add Source modal.
/// Strictly caps card width so thumbnails never balloon on wide screens, and drops to 1 column on narrow sheets.
pub fn compute_source_grid_layout(inner_width: f32, gap: f32) -> (usize, f32) {
    let usable = inner_width.max(180.0);
    if usable < 410.0 {
        (1, usable.clamp(180.0, 320.0))
    } else {
        let card_w = ((usable - gap) / 2.0).clamp(180.0, 285.0);
        (2, card_w)
    }
}

/// Computes safe maximum text wrap width inside the preview canvas so idle hints never overflow
/// narrow 9:16 vertical canvases.
pub fn compute_canvas_idle_wrap_width(canvas_width: f32) -> f32 {
    (canvas_width - 28.0).max(40.0)
}

/// Computes matched-height side-by-side sizes `([land_w, land_h], [vert_w, vert_h])`
/// for the Dual-Canvas viewport (Twitch 16:9 on left + TikTok 9:16 on right) so both
/// preserve exact pixel aspect ratios, fit cleanly inside `available`, and align vertically.
pub fn compute_dual_canvas_sizes(
    available: [f32; 2],
    gap: f32,
    header_h: f32,
    landscape_aspect: f32,
    vertical_aspect: f32,
) -> ([f32; 2], [f32; 2]) {
    let avail_w = (available[0] - gap).max(0.0);
    let avail_h = (available[1] - header_h).max(0.0);
    let sum_aspect = (landscape_aspect + vertical_aspect).max(0.1);
    if avail_w <= 0.0 || avail_h <= 0.0 {
        return ([0.0, 0.0], [0.0, 0.0]);
    }
    let h = (avail_w / sum_aspect).min(avail_h).max(40.0);
    let lw = h * landscape_aspect;
    let vw = h * vertical_aspect;
    ([lw, h], [vw, h])
}

/// Direction for keyboard focus navigation inside the Add Source picker grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridNavDir {
    Left,
    Right,
    Up,
    Down,
}

/// Pure keyboard grid focus movement with bounds clamping for 1-col and 2-col picker grids.
pub fn step_grid_focus(current: usize, total: usize, cols: usize, dir: GridNavDir) -> usize {
    if total == 0 {
        return 0;
    }
    let cols = cols.max(1);
    let cur = current.min(total - 1);
    match dir {
        GridNavDir::Right => (cur + 1).min(total - 1),
        GridNavDir::Left => cur.saturating_sub(1),
        GridNavDir::Down => (cur + cols).min(total - 1),
        GridNavDir::Up => cur.saturating_sub(cols),
    }
}

/// Minimum combined width for the 4 OBS bottom docks before horizontal scrolling engages
/// so Scenes, Sources, Audio Mixer, and Controls never squish or overlap text.
pub const MIN_DOCKS_TOTAL_WIDTH: f32 = 740.0;

/// Computes exact widths for the 4 OBS bottom docks (Scenes, Sources, Audio Mixer, Controls)
/// so their sum plus 3 gaps fits exactly inside `available_width` without overflowing.
pub fn compute_dock_widths(available_width: f32, gap: f32) -> [f32; 4] {
    let usable = (available_width - gap * 3.0).max(0.0);
    let w0 = usable * 0.20;
    let w1 = usable * 0.25;
    let w2 = usable * 0.31;
    let w3 = (usable - w0 - w1 - w2).max(0.0);
    [w0, w1, w2, w3]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_16_by_9_inside_wide_viewport() {
        let fitted = fit_rect_preserving_aspect([1200.0, 450.0], [1920, 1080]);
        assert!((fitted[0] - 800.0).abs() < 0.01, "got {:?}", fitted);
        assert!((fitted[1] - 450.0).abs() < 0.01, "got {:?}", fitted);
    }

    #[test]
    fn fits_ultrawide_21_by_9_inside_narrow_viewport() {
        let fitted = fit_rect_preserving_aspect([840.0, 600.0], [3440, 1440]);
        let expected_h = 840.0 / (3440.0 / 1440.0);
        assert!((fitted[0] - 840.0).abs() < 0.01, "got {:?}", fitted);
        assert!((fitted[1] - expected_h).abs() < 0.01, "got {:?}", fitted);
    }

    #[test]
    fn returns_zero_for_zero_or_negative_dimensions() {
        assert_eq!(fit_rect_preserving_aspect([0.0, 500.0], [1920, 1080]), [0.0, 0.0]);
        assert_eq!(fit_rect_preserving_aspect([800.0, -10.0], [1920, 1080]), [0.0, 0.0]);
        assert_eq!(fit_rect_preserving_aspect([800.0, 600.0], [0, 1080]), [0.0, 0.0]);
    }

    #[test]
    fn dock_widths_plus_gaps_never_exceed_available_width() {
        let avail = 1040.0;
        let gap = 8.0;
        let widths = compute_dock_widths(avail, gap);
        let total: f32 = widths.iter().sum::<f32>() + gap * 3.0;
        assert!((total - avail).abs() < 0.01, "total {} vs avail {}", total, avail);
        assert!(widths.iter().all(|&w| w > 100.0));
    }

    #[test]
    fn add_source_modal_and_cards_never_explode_on_wide_or_ultrawide_screens() {
        for vp in [[960.0, 600.0], [1360.0, 820.0], [1920.0, 1080.0], [2560.0, 1440.0]] {
            let [mw, mh] = compute_add_source_modal_size(vp);
            assert!((320.0..=620.0).contains(&mw), "modal width {mw} out of bounds for {vp:?}");
            assert!((340.0..=560.0).contains(&mh), "modal height {mh} out of bounds for {vp:?}");

            let inner_w = mw - 36.0;
            let (cols, card_w) = compute_source_grid_layout(inner_w, 10.0);
            assert_eq!(cols, 2);
            assert!((180.0..=285.0).contains(&card_w), "card_w={card_w}");
            assert!(card_w * 2.0 + 10.0 <= inner_w + 0.5);
        }

        // Narrow sheet collapses cleanly to 1 column
        let (cols, card_w) = compute_source_grid_layout(340.0, 10.0);
        assert_eq!(cols, 1);
        assert!(card_w <= 320.0);
    }

    #[test]
    fn vertical_9_by_16_canvas_idle_wrap_stays_inside_canvas_bounds() {
        let fitted_9x16 = fit_rect_preserving_aspect([1000.0, 440.0], [1080, 1920]);
        let wrap_w = compute_canvas_idle_wrap_width(fitted_9x16[0]);
        assert!(wrap_w < fitted_9x16[0], "wrap_w={wrap_w} must stay inside canvas width {}", fitted_9x16[0]);
        assert!(wrap_w >= 180.0, "wrap_w={wrap_w} should remain readable");
    }

    #[test]
    fn keyboard_grid_navigation_clamps_cleanly_in_1_and_2_columns() {
        assert_eq!(step_grid_focus(0, 0, 2, GridNavDir::Down), 0);
        assert_eq!(step_grid_focus(0, 5, 2, GridNavDir::Left), 0);
        assert_eq!(step_grid_focus(0, 5, 2, GridNavDir::Right), 1);
        assert_eq!(step_grid_focus(1, 5, 2, GridNavDir::Down), 3);
        assert_eq!(step_grid_focus(3, 5, 2, GridNavDir::Down), 4);
        assert_eq!(step_grid_focus(4, 5, 2, GridNavDir::Up), 2);
        // 1-column narrow layout
        assert_eq!(step_grid_focus(1, 4, 1, GridNavDir::Down), 2);
        assert_eq!(step_grid_focus(2, 4, 1, GridNavDir::Up), 1);
    }

    #[test]
    fn dual_canvas_sizes_fit_side_by_side_with_matched_height_and_exact_aspect() {
        let gap = 16.0;
        let header_h = 26.0;
        let ([lw, lh], [vw, vh]) =
            compute_dual_canvas_sizes([1000.0, 460.0], gap, header_h, 16.0 / 9.0, 9.0 / 16.0);
        assert!((lh - vh).abs() < 0.01, "heights must match: {lh} vs {vh}");
        assert!(lw + gap + vw <= 1000.5, "total width exceeded available");
        assert!(lh + header_h <= 460.5, "total height exceeded available");
        assert!(((lw / lh) - (16.0 / 9.0)).abs() < 0.01);
        assert!(((vw / vh) - (9.0 / 16.0)).abs() < 0.01);
    }

    #[test]
    fn top_bar_live_budget_fits_cleanly_at_1280_and_1440_width() {
        // Worst-case live top bar: Brand(96) + LIVE 1/1 76:36(124) + 16:9/9:16(108)
        // + Output(106) + Connect(84) + Privacy (2)(108) + HUD: On(88)
        // + Telemetry(156) + Game Mode(104) + Rail(64) + margins/gaps(92)
        let worst_case_live_w: f32 =
            96.0 + 124.0 + 108.0 + 106.0 + 84.0 + 108.0 + 88.0 + 156.0 + 104.0 + 64.0 + 92.0;
        assert!(
            worst_case_live_w <= 1260.0,
            "top bar live width {worst_case_live_w}px must fit comfortably inside 1280px & 1440px"
        );
    }
}
