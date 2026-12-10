//! Safe, bounds-checked BT.709 color space conversions between BGRA8 and NV12.

use crate::{expected_nv12_len, validate_even_dimensions, CodecError, Nv12Frame};

/// Converts a BGRA8 frame (`src_w x src_h`, row pitch `src_stride`) into tightly-packed
/// BT.709 studio-range NV12 (`dst_w x dst_h`) stored in `out_nv12`.
///
/// Both `dst_w` and `dst_h` must be positive and even. When `dst_w != src_w` or
/// `dst_h != src_h`, performs fast box/nearest downsampling on the fly.
pub fn bgra_to_nv12(
    src_bgra: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst_w: u32,
    dst_h: u32,
    out_nv12: &mut Vec<u8>,
) -> Result<(), CodecError> {
    if src_w == 0 || src_h == 0 {
        return Err(CodecError::InvalidDimensions {
            width: src_w,
            height: src_h,
        });
    }
    validate_even_dimensions(dst_w, dst_h)?;

    let min_row_bytes = (src_w as usize)
        .checked_mul(4)
        .ok_or(CodecError::InvalidDimensions {
            width: src_w,
            height: src_h,
        })?;
    if src_stride < min_row_bytes {
        return Err(CodecError::InvalidBufferSize {
            expected: min_row_bytes,
            actual: src_stride,
        });
    }
    let required_src_bytes = src_stride
        .checked_mul((src_h as usize) - 1)
        .and_then(|v| v.checked_add(min_row_bytes))
        .ok_or(CodecError::InvalidDimensions {
            width: src_w,
            height: src_h,
        })?;
    if src_bgra.len() < required_src_bytes {
        return Err(CodecError::InvalidBufferSize {
            expected: required_src_bytes,
            actual: src_bgra.len(),
        });
    }

    let nv12_len = expected_nv12_len(dst_w, dst_h)?;
    out_nv12.resize(nv12_len, 0);

    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let y_plane_len = dw * dh;
    let (y_plane, uv_plane) = out_nv12.split_at_mut(y_plane_len);

    if src_w == dst_w && src_h == dst_h && src_w.is_multiple_of(2) && src_h.is_multiple_of(2) {
        convert_same_size_bt709(src_bgra, src_stride, dw, dh, y_plane, uv_plane);
    } else {
        convert_scaled_bt709(
            src_bgra,
            src_w as usize,
            src_h as usize,
            src_stride,
            dw,
            dh,
            y_plane,
            uv_plane,
        );
    }

    Ok(())
}

#[inline(always)]
fn rgb_to_y_bt709(r: i32, g: i32, b: i32) -> u8 {
    // Studio swing BT.709: Y = ((47*R + 157*G + 16*B + 128) >> 8) + 16
    let y = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
    y.clamp(16, 235) as u8
}

#[inline(always)]
fn rgb_to_uv_bt709(r: i32, g: i32, b: i32) -> (u8, u8) {
    // Studio swing BT.709:
    // U = ((-26*R - 87*G + 112*B + 128) >> 8) + 128
    // V = ((112*R - 102*G - 10*B + 128) >> 8) + 128
    let u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
    let v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
    (u.clamp(16, 240) as u8, v.clamp(16, 240) as u8)
}

fn convert_same_size_bt709(
    src_bgra: &[u8],
    src_stride: usize,
    w: usize,
    h: usize,
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
) {
    for by in 0..(h / 2) {
        let sy0 = by * 2;
        let src_row0 = &src_bgra[sy0 * src_stride..sy0 * src_stride + w * 4];
        let src_row1 = &src_bgra[(sy0 + 1) * src_stride..(sy0 + 1) * src_stride + w * 4];
        let (y_row0, y_row1) = y_plane[sy0 * w..sy0 * w + w * 2].split_at_mut(w);
        let uv_row = &mut uv_plane[by * w..by * w + w];

        let s0_chunks = src_row0.as_chunks::<8>().0;
        let s1_chunks = src_row1.as_chunks::<8>().0;
        let y0_chunks = y_row0.as_chunks_mut::<2>().0;
        let y1_chunks = y_row1.as_chunks_mut::<2>().0;
        let uv_chunks = uv_row.as_chunks_mut::<2>().0;

        for ((((s0, s1), y0), y1), uv) in s0_chunks
            .iter()
            .zip(s1_chunks.iter())
            .zip(y0_chunks.iter_mut())
            .zip(y1_chunks.iter_mut())
            .zip(uv_chunks.iter_mut())
        {
            let b00 = s0[0] as i32;
            let g00 = s0[1] as i32;
            let r00 = s0[2] as i32;

            let b01 = s0[4] as i32;
            let g01 = s0[5] as i32;
            let r01 = s0[6] as i32;

            let b10 = s1[0] as i32;
            let g10 = s1[1] as i32;
            let r10 = s1[2] as i32;

            let b11 = s1[4] as i32;
            let g11 = s1[5] as i32;
            let r11 = s1[6] as i32;

            y0[0] = rgb_to_y_bt709(r00, g00, b00);
            y0[1] = rgb_to_y_bt709(r01, g01, b01);
            y1[0] = rgb_to_y_bt709(r10, g10, b10);
            y1[1] = rgb_to_y_bt709(r11, g11, b11);

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
            let (u, v) = rgb_to_uv_bt709(r_avg, g_avg, b_avg);
            uv[0] = u;
            uv[1] = v;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn convert_scaled_bt709(
    src_bgra: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst_w: usize,
    dst_h: usize,
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
) {
    // Precompute source X coordinates for fast inner-loop lookup.
    let x_map: Vec<usize> = (0..dst_w)
        .map(|dx| ((dx * src_w) / dst_w).min(src_w - 1) * 4)
        .collect();
    let x_pairs = x_map.as_chunks::<2>().0;

    for by in 0..(dst_h / 2) {
        let dy0 = by * 2;
        let dy1 = dy0 + 1;
        let sy0 = ((dy0 * src_h) / dst_h).min(src_h - 1);
        let sy1 = ((dy1 * src_h) / dst_h).min(src_h - 1);

        let src_row0 = &src_bgra[sy0 * src_stride..sy0 * src_stride + src_w * 4];
        let src_row1 = &src_bgra[sy1 * src_stride..sy1 * src_stride + src_w * 4];
        let (y_row0, y_row1) = y_plane[dy0 * dst_w..dy0 * dst_w + dst_w * 2].split_at_mut(dst_w);
        let uv_row = &mut uv_plane[by * dst_w..by * dst_w + dst_w];

        let y0_chunks = y_row0.as_chunks_mut::<2>().0;
        let y1_chunks = y_row1.as_chunks_mut::<2>().0;
        let uv_chunks = uv_row.as_chunks_mut::<2>().0;

        for (((&[o0, o1], y0), y1), uv) in x_pairs
            .iter()
            .zip(y0_chunks.iter_mut())
            .zip(y1_chunks.iter_mut())
            .zip(uv_chunks.iter_mut())
        {
            let b00 = src_row0[o0] as i32;
            let g00 = src_row0[o0 + 1] as i32;
            let r00 = src_row0[o0 + 2] as i32;

            let b01 = src_row0[o1] as i32;
            let g01 = src_row0[o1 + 1] as i32;
            let r01 = src_row0[o1 + 2] as i32;

            let b10 = src_row1[o0] as i32;
            let g10 = src_row1[o0 + 1] as i32;
            let r10 = src_row1[o0 + 2] as i32;

            let b11 = src_row1[o1] as i32;
            let g11 = src_row1[o1 + 1] as i32;
            let r11 = src_row1[o1 + 2] as i32;

            y0[0] = rgb_to_y_bt709(r00, g00, b00);
            y0[1] = rgb_to_y_bt709(r01, g01, b01);
            y1[0] = rgb_to_y_bt709(r10, g10, b10);
            y1[1] = rgb_to_y_bt709(r11, g11, b11);

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
            let (u, v) = rgb_to_uv_bt709(r_avg, g_avg, b_avg);
            uv[0] = u;
            uv[1] = v;
        }
    }
}

/// Converts a tightly-packed BT.709 NV12 frame into RGBA8 (used for verification and tests).
pub fn nv12_to_rgba(nv12: &Nv12Frame) -> Result<Vec<u8>, CodecError> {
    let (y_plane, uv_plane) = nv12.planes()?;
    let w = nv12.width as usize;
    let h = nv12.height as usize;
    let mut rgba = vec![255u8; w * h * 4];

    for y in 0..h {
        let uv_row = (y / 2) * w;
        for x in 0..w {
            let y_val = y_plane[y * w + x] as f32;
            let uv_idx = uv_row + (x & !1);
            let u_val = uv_plane[uv_idx] as f32;
            let v_val = uv_plane[uv_idx + 1] as f32;

            let c = (y_val - 16.0) * 1.164_383_6;
            let d = u_val - 128.0;
            let e = v_val - 128.0;

            let r = (c + 1.792_741 * e).round().clamp(0.0, 255.0) as u8;
            let g = (c - 0.213_248_6 * d - 0.532_909_3 * e)
                .round()
                .clamp(0.0, 255.0) as u8;
            let b = (c + 2.112_401_8 * d).round().clamp(0.0, 255.0) as u8;

            let out = (y * w + x) * 4;
            rgba[out] = r;
            rgba[out + 1] = g;
            rgba[out + 2] = b;
            rgba[out + 3] = 255;
        }
    }

    Ok(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_bgra_with_stride(w: u32, h: u32, stride: usize, b: u8, g: u8, r: u8) -> Vec<u8> {
        let mut buf = vec![0xAAu8; stride * (h as usize)];
        for y in 0..(h as usize) {
            for x in 0..(w as usize) {
                let off = y * stride + x * 4;
                buf[off] = b;
                buf[off + 1] = g;
                buf[off + 2] = r;
                buf[off + 3] = 255;
            }
        }
        buf
    }

    #[test]
    fn bt709_solid_colors_roundtrip_accurately() {
        let colors = [
            (0u8, 0u8, 0u8),       // Black
            (255u8, 255u8, 255u8), // White
            (0u8, 0u8, 255u8),     // Red (BGRA)
            (0u8, 255u8, 0u8),     // Green
            (255u8, 0u8, 0u8),     // Blue
        ];
        let mut nv12_buf = Vec::new();
        for &(b, g, r) in &colors {
            let bgra = solid_bgra_with_stride(16, 16, 16 * 4 + 16, b, g, r);
            bgra_to_nv12(&bgra, 16, 16, 16 * 4 + 16, 16, 16, &mut nv12_buf).unwrap();
            let frame = Nv12Frame {
                width: 16,
                height: 16,
                data: nv12_buf.clone(),
            };
            let rgba = nv12_to_rgba(&frame).unwrap();
            let dr = (rgba[0] as i32 - r as i32).abs();
            let dg = (rgba[1] as i32 - g as i32).abs();
            let db = (rgba[2] as i32 - b as i32).abs();
            assert!(
                dr <= 4 && dg <= 4 && db <= 4,
                "color ({r},{g},{b}) roundtripped to ({},{},{})",
                rgba[0],
                rgba[1],
                rgba[2]
            );
        }
    }

    #[test]
    fn downscale_1080p_to_720p_works() {
        let bgra = solid_bgra_with_stride(1920, 1080, 1920 * 4, 200, 100, 50);
        let mut out = Vec::new();
        bgra_to_nv12(&bgra, 1920, 1080, 1920 * 4, 1280, 720, &mut out).unwrap();
        assert_eq!(out.len(), 1280 * 720 * 3 / 2);
    }

    #[test]
    fn rejects_invalid_dimensions_and_short_buffers() {
        let mut out = Vec::new();
        let bgra = vec![0u8; 64 * 64 * 4];
        assert!(matches!(
            bgra_to_nv12(&bgra, 64, 64, 64 * 4, 63, 64, &mut out),
            Err(CodecError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            bgra_to_nv12(&bgra[..10], 64, 64, 64 * 4, 64, 64, &mut out),
            Err(CodecError::InvalidBufferSize { .. })
        ));
    }
}
