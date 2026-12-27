//! Fast zero-allocation pixel (RGBA8 -> NV12 BT.709) and audio (f32 -> i16 LE) converters.

use crate::EncodeError;

/// Packs two `u32` values into a `u64` attribute as expected by Windows Media Foundation
/// (`MF_MT_FRAME_SIZE`, `MF_MT_FRAME_RATE`).
#[inline]
pub const fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// Converts packed RGBA8 pixels into NV12 (Y plane + interleaved UV plane, BT.709 studio swing).
/// Reuses `nv12_out` to avoid per-frame allocations. Dimensions must be even and non-zero.
pub fn rgba_to_nv12(
    rgba: &[u8],
    width: u32,
    height: u32,
    nv12_out: &mut Vec<u8>,
) -> Result<(), EncodeError> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(EncodeError::InvalidDimensions { width, height });
    }
    let w = width as usize;
    let h = height as usize;
    let expected_rgba = w * h * 4;
    if rgba.len() != expected_rgba {
        return Err(EncodeError::InvalidFrameBuffer {
            expected: expected_rgba,
            actual: rgba.len(),
        });
    }

    let y_len = w * h;
    let uv_len = y_len / 2;
    nv12_out.resize(y_len + uv_len, 0);

    let (y_plane, uv_plane) = nv12_out.split_at_mut(y_len);

    // Process 2x2 pixel blocks so Y and subsampled UV are computed in a single cache-friendly pass.
    for row_pair in 0..(h / 2) {
        let y0 = row_pair * 2;
        let y1 = y0 + 1;
        let row0_rgba = &rgba[(y0 * w * 4)..((y0 + 1) * w * 4)];
        let row1_rgba = &rgba[(y1 * w * 4)..((y1 + 1) * w * 4)];
        let (row0_y, row1_y) = y_plane[(y0 * w)..((y1 + 1) * w)].split_at_mut(w);
        let uv_row = &mut uv_plane[(row_pair * w)..((row_pair + 1) * w)];

        for col_pair in 0..(w / 2) {
            let x0 = col_pair * 2;
            let x1 = x0 + 1;
            let p00 = x0 * 4;
            let p01 = x1 * 4;

            let (r00, g00, b00) = (row0_rgba[p00] as i32, row0_rgba[p00 + 1] as i32, row0_rgba[p00 + 2] as i32);
            let (r01, g01, b01) = (row0_rgba[p01] as i32, row0_rgba[p01 + 1] as i32, row0_rgba[p01 + 2] as i32);
            let (r10, g10, b10) = (row1_rgba[p00] as i32, row1_rgba[p00 + 1] as i32, row1_rgba[p00 + 2] as i32);
            let (r11, g11, b11) = (row1_rgba[p01] as i32, row1_rgba[p01 + 1] as i32, row1_rgba[p01 + 2] as i32);

            // BT.709 limited range: Y = ((47*R + 157*G + 16*B + 128) >> 8) + 16
            row0_y[x0] = (((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16).clamp(16, 235) as u8;
            row0_y[x1] = (((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16).clamp(16, 235) as u8;
            row1_y[x0] = (((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16).clamp(16, 235) as u8;
            row1_y[x1] = (((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16).clamp(16, 235) as u8;

            // Average 2x2 block RGB for smooth chroma subsampling
            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

            // BT.709 limited range:
            // U = ((-26*R - 87*G + 112*B + 128) >> 8) + 128
            // V = ((112*R - 102*G - 10*B + 128) >> 8) + 128
            let u = (((-26 * r_avg - 87 * g_avg + 112 * b_avg + 128) >> 8) + 128).clamp(16, 240) as u8;
            let v = (((112 * r_avg - 102 * g_avg - 10 * b_avg + 128) >> 8) + 128).clamp(16, 240) as u8;

            uv_row[x0] = u;
            uv_row[x1] = v;
        }
    }

    Ok(())
}

/// Converts normalized `f32` PCM samples (`[-1.0, 1.0]`) into packed 16-bit signed LE PCM bytes.
pub fn f32_pcm_to_i16_le(samples: &[f32], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(samples.len() * 2);
    for &s in samples {
        let clamped = if s.is_finite() {
            s.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let scaled = (clamped * 32767.0).round() as i16;
        out.extend_from_slice(&scaled.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_u64_combines_high_and_low_words() {
        assert_eq!(pack_u64(1920, 1080), (1920u64 << 32) | 1080u64);
    }

    #[test]
    fn rgba_to_nv12_converts_black_and_white_accurately() {
        // 4x2 pure black RGBA
        let black = vec![0u8; 4 * 2 * 4];
        let mut nv12 = Vec::new();
        rgba_to_nv12(&black, 4, 2, &mut nv12).expect("valid 4x2 frame");
        assert_eq!(nv12.len(), 12); // 8 Y + 4 UV
        assert!(nv12[..8].iter().all(|&y| y == 16));
        assert!(nv12[8..].iter().all(|&uv| uv == 128));

        // 4x2 pure white RGBA
        let white = vec![255u8; 4 * 2 * 4];
        rgba_to_nv12(&white, 4, 2, &mut nv12).expect("valid 4x2 frame");
        assert!(nv12[..8].iter().all(|&y| y == 235));
        assert!(nv12[8..].iter().all(|&uv| (uv as i32 - 128).abs() <= 1));
    }

    #[test]
    fn rgba_to_nv12_rejects_odd_dimensions() {
        let buf = vec![0u8; 3 * 2 * 4];
        let mut out = Vec::new();
        let err = rgba_to_nv12(&buf, 3, 2, &mut out).unwrap_err();
        assert!(matches!(err, EncodeError::InvalidDimensions { width: 3, height: 2 }));
    }

    #[test]
    fn f32_pcm_to_i16_le_clamps_and_encodes_correctly() {
        let mut out = Vec::new();
        f32_pcm_to_i16_le(&[0.0, 1.0, -1.0, 2.5, f32::NAN], &mut out);
        assert_eq!(out.len(), 10);
        assert_eq!(i16::from_le_bytes([out[0], out[1]]), 0);
        assert_eq!(i16::from_le_bytes([out[2], out[3]]), 32767);
        assert_eq!(i16::from_le_bytes([out[4], out[5]]), -32767);
        assert_eq!(i16::from_le_bytes([out[6], out[7]]), 32767);
        assert_eq!(i16::from_le_bytes([out[8], out[9]]), 0);
    }
}
