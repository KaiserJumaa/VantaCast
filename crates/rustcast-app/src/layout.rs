//! Pure layout math helpers for the RustCast preview viewport.

/// Computes the largest `[width, height]` rectangle that fits inside `available`
/// while preserving `frame`'s exact aspect ratio. Returns `[0.0, 0.0]` for invalid inputs.
pub fn fit_rect_preserving_aspect(available: [f32; 2], frame: [u32; 2]) -> [f32; 2] {
    let avail_w = available[0];
    let avail_h = available[1];
    if avail_w <= 0.0 || avail_h <= 0.0 || frame[0] == 0 || frame[1] == 0 {
        return [0.0, 0.0];
    }

    let frame_aspect = frame[0] as f32 / frame[1] as f32;
    let avail_aspect = avail_w / avail_h;

    if avail_aspect > frame_aspect {
        let h = avail_h;
        let w = h * frame_aspect;
        [w, h]
    } else {
        let w = avail_w;
        let h = w / frame_aspect;
        [w, h]
    }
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
}
