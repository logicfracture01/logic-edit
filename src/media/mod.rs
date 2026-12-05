//! Pure-Rust image layer: decode by signature, colour parsing, alpha blending,
//! and scaled blits with contain/cover/stretch fitting.

pub mod apng;
pub mod avi;
pub mod avi_mjpeg;
pub mod avi_reader;
pub mod bmp;
pub mod gif;
pub mod jpeg;
pub mod jpeg_encode;
pub mod png;
pub mod pnm;
pub mod video;
pub mod wav;

pub use png::Image;

use crate::util::{LogicError, Result};

/// Hard ceiling on decoded canvas pixels (100 MP). Guarding here keeps a
/// malformed header from asking for an unbounded allocation; it is well above
/// 8K video and current phone sensors.
pub const MAX_PIXELS: u64 = 100_000_000;

/// Reject empty or absurd canvas dimensions, and checked width*height math.
pub fn check_canvas(width: u32, height: u32) -> Result<()> {
    let pixels = (width as u64).checked_mul(height as u64).unwrap_or(u64::MAX);
    if width == 0 || height == 0 || pixels > MAX_PIXELS {
        return Err(LogicError::invalid(format!(
            "image {}x{} is outside the supported range (max {} pixels)",
            width, height, MAX_PIXELS
        )));
    }
    Ok(())
}

/// Load a still image, sniffing the format by content (never by extension).
pub fn load(path: &str) -> Result<Image> {
    let data = std::fs::read(path)
        .map_err(|e| LogicError::new("E_MEDIA", format!("cannot read {}: {}", path, e)))?;
    if data.len() >= 8 && &data[..8] == b"\x89PNG\r\n\x1a\n" {
        return png::decode(&data);
    }
    if data.len() >= 2 && &data[..2] == b"BM" {
        return bmp::decode(&data);
    }
    if data.len() >= 2 && data[0] == b'P' && matches!(data[1], b'2' | b'3' | b'5' | b'6') {
        return pnm::decode(&data);
    }
    if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 {
        return jpeg::decode(&data);
    }
    Err(LogicError::new(
        "E_MEDIA",
        format!(
            "unsupported image format for {} (PNG, BMP, PPM/PGM, JPEG supported)",
            path
        ),
    ))
}

/// Sniff a still-image format without decoding it.
#[allow(dead_code)]
pub fn sniff_image(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 8 && &data[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("png");
    }
    if data.len() >= 2 && &data[..2] == b"BM" {
        return Some("bmp");
    }
    if data.len() >= 2 && data[0] == b'P' && matches!(data[1], b'2' | b'3' | b'5' | b'6') {
        return Some("pnm");
    }
    if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 {
        return Some("jpeg");
    }
    None
}

pub fn parse_color(s: &str) -> Result<[u8; 4]> {
    let s = s.trim();
    let lower = s.to_ascii_lowercase();
    let named: Option<[u8; 4]> = match lower.as_str() {
        "black" => Some([0, 0, 0, 255]),
        "white" => Some([255, 255, 255, 255]),
        "red" => Some([255, 0, 0, 255]),
        "green" => Some([0, 128, 0, 255]),
        "lime" => Some([0, 255, 0, 255]),
        "blue" => Some([0, 0, 255, 255]),
        "yellow" => Some([255, 255, 0, 255]),
        "cyan" | "aqua" => Some([0, 255, 255, 255]),
        "magenta" | "fuchsia" => Some([255, 0, 255, 255]),
        "gray" | "grey" => Some([128, 128, 128, 255]),
        "orange" => Some([255, 165, 0, 255]),
        "transparent" | "none" => Some([0, 0, 0, 0]),
        _ => None,
    };
    if let Some(c) = named {
        return Ok(c);
    }
    let hex = s.strip_prefix('#').unwrap_or(s);
    if !hex.is_ascii() {
        return Err(LogicError::invalid(format!("bad colour \"{}\"", s)));
    }
    let parse2 = |a: usize| -> Result<u8> {
        u8::from_str_radix(hex.get(a..a + 2).unwrap_or("zz"), 16)
            .map_err(|_| LogicError::invalid(format!("bad colour \"{}\"", s)))
    };
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16)
                .map_err(|_| LogicError::invalid(format!("bad colour \"{}\"", s)))?;
            let g = u8::from_str_radix(&hex[1..2], 16)
                .map_err(|_| LogicError::invalid(format!("bad colour \"{}\"", s)))?;
            let b = u8::from_str_radix(&hex[2..3], 16)
                .map_err(|_| LogicError::invalid(format!("bad colour \"{}\"", s)))?;
            Ok([r * 17, g * 17, b * 17, 255])
        }
        6 => Ok([parse2(0)?, parse2(2)?, parse2(4)?, 255]),
        8 => Ok([parse2(0)?, parse2(2)?, parse2(4)?, parse2(6)?]),
        _ => Err(LogicError::invalid(format!(
            "bad colour \"{}\" (use #rgb, #rrggbb, #rrggbbaa or a name)",
            s
        ))),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    Contain,
    Cover,
    Stretch,
}

impl Fit {
    pub fn parse(s: &str) -> Result<Fit> {
        Ok(match s {
            "contain" | "fit" | "decrease" => Fit::Contain,
            "cover" | "crop" | "fill" => Fit::Cover,
            "stretch" | "exact" => Fit::Stretch,
            other => {
                return Err(LogicError::invalid(format!(
                    "unknown fit \"{}\" (contain|cover|stretch)",
                    other
                )))
            }
        })
    }
}

/// Destination rectangle for a source of `sw x sh` inside `dw x dh`.
pub fn fitted_size(sw: u32, sh: u32, dw: u32, dh: u32, fit: Fit) -> (u32, u32) {
    if sw == 0 || sh == 0 {
        return (1, 1);
    }
    let sx = dw as f64 / sw as f64;
    let sy = dh as f64 / sh as f64;
    let s = match fit {
        Fit::Contain => sx.min(sy),
        Fit::Cover => sx.max(sy),
        Fit::Stretch => 0.0,
    };
    if fit == Fit::Stretch {
        return (dw.max(1), dh.max(1));
    }
    (
        ((sw as f64 * s).round() as u32).max(1),
        ((sh as f64 * s).round() as u32).max(1),
    )
}

pub fn blend(dst: &mut [u8], src: [u8; 4]) {
    let sa = src[3] as u32;
    if sa == 0 {
        return;
    }
    if sa == 255 {
        dst[..4].copy_from_slice(&src);
        return;
    }
    // Straight (unpremultiplied) source-over:
    //   a_out = as + ad*(1-as)
    //   c_out = (cs*as + cd*ad*(1-as)) / a_out
    let da = dst[3] as u32;
    let inv = 255 - sa;
    let out_a = sa + da * inv / 255;
    if out_a == 0 {
        dst[..4].copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    for i in 0..3 {
        let num = src[i] as u32 * sa * 255 + dst[i] as u32 * da * inv;
        dst[i] = ((num + out_a * 255 / 2) / (out_a * 255)).min(255) as u8;
    }
    dst[3] = out_a.min(255) as u8;
}

/// Bilinear sample of `src` at fractional pixel coordinates, alpha-weighted.
pub fn sample_bilinear(src: &Image, fx: f64, fy: f64) -> [u8; 4] {
    let x0 = fx.floor().max(0.0) as i64;
    let y0 = fy.floor().max(0.0) as i64;
    let x1 = (x0 + 1).min(src.width as i64 - 1);
    let y1 = (y0 + 1).min(src.height as i64 - 1);
    let x0 = x0.min(src.width as i64 - 1) as u32;
    let y0 = y0.min(src.height as i64 - 1) as u32;
    let tx = (fx - x0 as f64).clamp(0.0, 1.0);
    let ty = (fy - y0 as f64).clamp(0.0, 1.0);
    let p00 = src.pixel(x0, y0);
    let p10 = src.pixel(x1 as u32, y0);
    let p01 = src.pixel(x0, y1 as u32);
    let p11 = src.pixel(x1 as u32, y1 as u32);
    // Interpolate in premultiplied space so transparent pixels do not bleed
    // their (undefined) colour into an opaque neighbour.
    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;
    let a00 = p00[3] as f64 / 255.0;
    let a10 = p10[3] as f64 / 255.0;
    let a01 = p01[3] as f64 / 255.0;
    let a11 = p11[3] as f64 / 255.0;
    let sum_a = w00 * a00 + w10 * a10 + w01 * a01 + w11 * a11;
    let mut out = [0u8; 4];
    if sum_a <= 0.0 {
        return out;
    }
    for c in 0..3 {
        let v = w00 * a00 * p00[c] as f64
            + w10 * a10 * p10[c] as f64
            + w01 * a01 * p01[c] as f64
            + w11 * a11 * p11[c] as f64;
        out[c] = (v / sum_a).round().clamp(0.0, 255.0) as u8;
    }
    out[3] = (sum_a * 255.0).round().clamp(0.0, 255.0) as u8;
    out
}

/// Draw `src` into `dst` at `(x, y)` with size `(w, h)`, honouring alpha.
pub fn blit(dst: &mut Image, src: &Image, x: i32, y: i32, w: u32, h: u32, opacity: f64) {
    if w == 0 || h == 0 || src.width == 0 || src.height == 0 {
        return;
    }
    let opacity = opacity.clamp(0.0, 1.0);
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w as i32).min(dst.width as i32);
    let y1 = (y + h as i32).min(dst.height as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    for dy in y0..y1 {
        let sy = ((dy - y) as f64 + 0.5) * src.height as f64 / h as f64 - 0.5;
        for dx in x0..x1 {
            let sx = ((dx - x) as f64 + 0.5) * src.width as f64 / w as f64 - 0.5;
            let mut px = sample_bilinear(src, sx, sy);
            if opacity < 1.0 {
                px[3] = (px[3] as f64 * opacity).round() as u8;
            }
            let at = ((dy as u32 * dst.width + dx as u32) * 4) as usize;
            blend(&mut dst.pixels[at..at + 4], px);
        }
    }
}

/// Fill an axis-aligned rectangle with a solid colour, honouring alpha.
pub fn fill_rect(dst: &mut Image, x: i32, y: i32, w: u32, h: u32, rgba: [u8; 4], opacity: f64) {
    if w == 0 || h == 0 || rgba[3] == 0 {
        return;
    }
    let opacity = opacity.clamp(0.0, 1.0);
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w as i32).min(dst.width as i32);
    let y1 = (y + h as i32).min(dst.height as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let mut px = rgba;
    if opacity < 1.0 {
        px[3] = (px[3] as f64 * opacity).round() as u8;
    }
    if px[3] == 0 {
        return;
    }
    for dy in y0..y1 {
        let row = (dy as usize) * (dst.width as usize);
        for dx in x0..x1 {
            let at = (row + dx as usize) * 4;
            blend(&mut dst.pixels[at..at + 4], px);
        }
    }
}

/// Draw an image into a canvas region using contain/cover/stretch.
#[allow(dead_code)]
pub fn draw_fit(
    dst: &mut Image,
    src: &Image,
    region: (i32, i32, u32, u32),
    fit: Fit,
    opacity: f64,
) {
    let (rx, ry, rw, rh) = region;
    let (w, h) = fitted_size(src.width, src.height, rw, rh, fit);
    // For cover, crop by letting the blit overflow the region is not possible
    // without a clip; instead scale then center, clipping to the canvas below.
    let x = rx + (rw as i32 - w as i32) / 2;
    let y = ry + (rh as i32 - h as i32) / 2;
    if fit == Fit::Cover {
        let tmp_w = w;
        let tmp_h = h;
        // Render into a temp canvas of the target size with negative offsets.
        let mut tmp = Image::new(rw.max(1), rh.max(1));
        blit(
            &mut tmp,
            src,
            (rw as i32 - tmp_w as i32) / 2,
            (rh as i32 - tmp_h as i32) / 2,
            tmp_w,
            tmp_h,
            opacity,
        );
        blit(dst, &tmp, rx, ry, rw, rh, 1.0);
        return;
    }
    blit(dst, src, x, y, w, h, opacity);
}

#[allow(dead_code)]
pub fn scale_to(src: &Image, w: u32, h: u32, fit: Fit) -> Image {
    let (dw, dh) = (w.max(1), h.max(1));
    let mut out = Image::new(dw, dh);
    draw_fit(&mut out, src, (0, 0, dw, dh), fit, 1.0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canvas_limits_reject_absurd_sizes() {
        assert!(check_canvas(0, 1).is_err());
        assert!(check_canvas(1, 0).is_err());
        assert!(check_canvas(65535, 65535).is_err());
        assert!(check_canvas(7680, 4320).is_ok());
    }

    #[test]
    fn decoders_reject_every_truncation_without_panicking() {
        let img = Image::filled(8, 8, [10, 20, 30, 255]);
        let png_data = png::encode(&img).unwrap();
        let jpeg_data = jpeg_encode::encode(&img, 80).unwrap();
        let bmp_data = bmp::encode(&img);
        let ppm_data = pnm::encode_ppm(&img);
        let gif_data = gif::encode(&[img.clone()], 5.0, true).unwrap();
        let wav_data = wav::encode(&wav::Audio {
            sample_rate: 8000,
            channels: 1,
            samples: vec![0.0; 16],
        });
        let avi_data = {
            let mut w = avi::AviWriter::new(Vec::new(), 8, 8, 5.0, 2).unwrap();
            w.add_frame(&img).unwrap();
            w.add_frame(&img).unwrap();
            w.finish().unwrap()
        };
        for end in 0..png_data.len() {
            let _ = png::decode(&png_data[..end]);
        }
        for end in 0..jpeg_data.len() {
            let _ = jpeg::decode(&jpeg_data[..end]);
        }
        for end in 0..bmp_data.len() {
            let _ = bmp::decode(&bmp_data[..end]);
        }
        for end in 0..ppm_data.len() {
            let _ = pnm::decode(&ppm_data[..end]);
        }
        for end in 0..gif_data.len() {
            let _ = gif::decode(&gif_data[..end]);
        }
        for end in 0..wav_data.len() {
            let _ = wav::decode(&wav_data[..end]);
        }
        for end in 0..avi_data.len() {
            let _ = avi_reader::AviReader::parse(avi_data[..end].to_vec());
        }
        // Trailing bytes after a complete file must be ignored or rejected,
        // never indexed past the end.
        for extra in [1usize, 2, 3, 7, 13, 64] {
            for fill in [0x00u8, 0x7F, 0xFF] {
                let tail = std::iter::repeat_n(fill, extra);
                let mut g = png_data.clone();
                g.extend(tail.clone());
                let _ = png::decode(&g);
                let mut g = jpeg_data.clone();
                g.extend(tail.clone());
                let _ = jpeg::decode(&g);
                let mut g = bmp_data.clone();
                g.extend(tail.clone());
                let _ = bmp::decode(&g);
                let mut g = ppm_data.clone();
                g.extend(tail.clone());
                let _ = pnm::decode(&g);
                let mut g = gif_data.clone();
                g.extend(tail.clone());
                let _ = gif::decode(&g);
                let mut g = wav_data.clone();
                g.extend(tail.clone());
                let _ = wav::decode(&g);
                let mut g = avi_data.clone();
                g.extend(tail);
                let _ = avi_reader::AviReader::parse(g);
            }
        }
    }

    #[test]
    fn colours() {
        assert_eq!(parse_color("#ff0000").unwrap(), [255, 0, 0, 255]);
        assert_eq!(parse_color("#f00").unwrap(), [255, 0, 0, 255]);
        assert_eq!(parse_color("#00ff0080").unwrap(), [0, 255, 0, 128]);
        assert_eq!(parse_color("transparent").unwrap()[3], 0);
        assert!(parse_color("#12345").is_err());
        assert!(parse_color("chartreuse").is_err());
        // Multibyte input must be rejected, not panic on a byte slice.
        assert!(parse_color("#√√√").is_err());
        assert!(parse_color("\u{1f3a8}\u{1f3a8}\u{1f3a8}").is_err());
    }

    #[test]
    fn fitting_math() {
        assert_eq!(fitted_size(100, 50, 200, 200, Fit::Contain), (200, 100));
        assert_eq!(fitted_size(100, 50, 200, 200, Fit::Cover), (400, 200));
        assert_eq!(fitted_size(100, 50, 200, 200, Fit::Stretch), (200, 200));
    }

    #[test]
    fn bilinear_does_not_bleed_transparent_colour() {
        let mut img = Image::new(2, 1);
        img.pixels[0..4].copy_from_slice(&[255, 0, 0, 255]);
        img.pixels[4..8].copy_from_slice(&[0, 0, 255, 0]);
        let mid = sample_bilinear(&img, 0.5, 0.0);
        // Premultiplied sampling keeps the opaque red and halves alpha.
        assert!(mid[0] > 250, "{mid:?}");
        assert!(mid[2] < 5, "{mid:?}");
        assert!((mid[3] as i32 - 128).abs() <= 2, "{mid:?}");
    }

    #[test]
    fn blending_respects_alpha() {
        let mut dst = [0u8, 0, 0, 255];
        blend(&mut dst, [255, 255, 255, 128]);
        assert!(dst[0] > 120 && dst[0] < 135);
        assert_eq!(dst[3], 255);
        let mut clear = [0u8, 0, 0, 0];
        blend(&mut clear, [10, 20, 30, 0]);
        assert_eq!(clear, [0, 0, 0, 0]);
    }

    #[test]
    fn contain_letterboxes_and_centers() {
        let mut dst = Image::filled(4, 4, [0, 0, 0, 255]);
        let src = Image::filled(2, 1, [255, 0, 0, 255]);
        draw_fit(&mut dst, &src, (0, 0, 4, 4), Fit::Contain, 1.0);
        // 2x1 in 4x4 -> 4x2 at y=1..3; corners stay black, middle is red.
        assert_eq!(dst.pixel(0, 0), [0, 0, 0, 255]);
        assert_eq!(dst.pixel(1, 1)[0], 255);
    }

    #[test]
    fn cover_fills_region() {
        let mut dst = Image::new(4, 4);
        let src = Image::filled(1, 2, [0, 255, 0, 255]);
        draw_fit(&mut dst, &src, (0, 0, 4, 4), Fit::Cover, 1.0);
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(dst.pixel(x, y), [0, 255, 0, 255]);
            }
        }
    }
}
