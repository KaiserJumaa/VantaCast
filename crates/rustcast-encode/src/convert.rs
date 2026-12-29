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

    // Process 2x2 pixel blocks using exact slice chunks (zero bounds checks -> LLVM SIMD auto-vectorization).
    // BT.709 studio-swing coefficients are mathematically bounded for R,G,B in 0..=255:
    //   Y in [16, 235], U in [16, 240], V in [16, 240] — no per-pixel branches or clamps needed.
    let row_rgba_bytes = w * 4;
    for row_pair in 0..(h / 2) {
        let y0 = row_pair * 2;
        let row0_rgba = &rgba[(y0 * row_rgba_bytes)..((y0 + 1) * row_rgba_bytes)];
        let row1_rgba = &rgba[((y0 + 1) * row_rgba_bytes)..((y0 + 2) * row_rgba_bytes)];
        let (row0_y, row1_y) = y_plane[(y0 * w)..((y0 + 2) * w)].split_at_mut(w);
        let uv_row = &mut uv_plane[(row_pair * w)..((row_pair + 1) * w)];

        let (r0_chunks, _) = row0_rgba.as_chunks::<8>();
        let (r1_chunks, _) = row1_rgba.as_chunks::<8>();
        let (y0_chunks, _) = row0_y.as_chunks_mut::<2>();
        let (y1_chunks, _) = row1_y.as_chunks_mut::<2>();
        let (uv_chunks, _) = uv_row.as_chunks_mut::<2>();

        for ((((px0, px1), y0_pair), y1_pair), uv_pair) in r0_chunks
            .iter()
            .zip(r1_chunks.iter())
            .zip(y0_chunks.iter_mut())
            .zip(y1_chunks.iter_mut())
            .zip(uv_chunks.iter_mut())
        {
            let (r00, g00, b00) = (px0[0] as i32, px0[1] as i32, px0[2] as i32);
            let (r01, g01, b01) = (px0[4] as i32, px0[5] as i32, px0[6] as i32);
            let (r10, g10, b10) = (px1[0] as i32, px1[1] as i32, px1[2] as i32);
            let (r11, g11, b11) = (px1[4] as i32, px1[5] as i32, px1[6] as i32);

            y0_pair[0] = (((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16) as u8;
            y0_pair[1] = (((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16) as u8;
            y1_pair[0] = (((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16) as u8;
            y1_pair[1] = (((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16) as u8;

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

            uv_pair[0] = (((-26 * r_avg - 86 * g_avg + 112 * b_avg + 128) >> 8) + 128) as u8;
            uv_pair[1] = (((112 * r_avg - 102 * g_avg - 10 * b_avg + 128) >> 8) + 128) as u8;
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

        // Verify all 8 RGB color cube corners stay strictly inside studio swing [16..=235] / [16..=240]
        for r in [0u8, 255] {
            for g in [0u8, 255] {
                for b in [0u8, 255] {
                    let frame: Vec<u8> = (0..4).flat_map(|_| [r, g, b, 255]).collect();
                    rgba_to_nv12(&frame, 2, 2, &mut nv12).expect("valid 2x2 color");
                    assert!(nv12[..4].iter().all(|&y| (16..=235).contains(&y)));
                    assert!(nv12[4..].iter().all(|&uv| (16..=240).contains(&uv)));
                }
            }
        }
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
