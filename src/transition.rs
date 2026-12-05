//! Native transition blending between two composited layers.
//!
//! A transition is stored on the clip that precedes it:
//! `{"after": "<clip id>", "type": "fade", "duration": 0.5}`.
//! The following clip starts `duration` seconds before the outgoing clip ends,
//! so the project duration shrinks by the overlap.
//!
//! Only the types listed in [`TYPES`] are rendered. Everything else fails with
//! `E_INVALID` instead of silently cutting.

use super::media::Image;
use crate::util::{LogicError, Result};

/// Transition types this engine can render without external codecs.
///
/// `fade`, `crossfade` and `dissolve` are the same alpha crossfade.
pub const TYPES: &[&str] = &[
    "fade",
    "crossfade",
    "dissolve",
    "fadeblack",
    "fadewhite",
    "wipeleft",
    "wiperight",
    "wipeup",
    "wipedown",
    "slideleft",
    "slideright",
    "slideup",
    "slidedown",
    "circleopen",
    "circleclose",
    "zoomin",
];

pub fn supported(kind: &str) -> bool {
    TYPES.contains(&kind)
}

fn lerp_px(a: [u8; 4], b: [u8; 4], p: f64) -> [u8; 4] {
    let mut out = [0u8; 4];
    for c in 0..4 {
        out[c] = (a[c] as f64 * (1.0 - p) + b[c] as f64 * p)
            .round()
            .clamp(0.0, 255.0) as u8;
    }
    out
}

/// Bilinear sample with edge clamping, used by `zoomin`.
fn sample(img: &Image, fx: f64, fy: f64) -> [u8; 4] {
    let x0 = fx.floor().clamp(0.0, img.width as f64 - 1.0) as u32;
    let y0 = fy.floor().clamp(0.0, img.height as f64 - 1.0) as u32;
    let x1 = (x0 + 1).min(img.width - 1);
    let y1 = (y0 + 1).min(img.height - 1);
    let tx = (fx - x0 as f64).clamp(0.0, 1.0);
    let ty = (fy - y0 as f64).clamp(0.0, 1.0);
    let p00 = img.pixel(x0, y0);
    let p10 = img.pixel(x1, y0);
    let p01 = img.pixel(x0, y1);
    let p11 = img.pixel(x1, y1);
    let mut out = [0u8; 4];
    for c in 0..4 {
        let top = p00[c] as f64 * (1.0 - tx) + p10[c] as f64 * tx;
        let bot = p01[c] as f64 * (1.0 - tx) + p11[c] as f64 * tx;
        out[c] = (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8;
    }
    out
}

/// Blend `a` (outgoing) into `b` (incoming) at progress `p` in `0..=1`.
pub fn blend(a: &Image, b: &Image, kind: &str, p: f64) -> Result<Image> {
    if a.width != b.width || a.height != b.height {
        return Err(LogicError::invalid("transition layers differ in size"));
    }
    if !supported(kind) {
        return Err(LogicError::invalid(format!(
            "unknown transition \"{}\" (supported: {})",
            kind,
            TYPES.join(", ")
        )));
    }
    let p = p.clamp(0.0, 1.0);
    let w = a.width as usize;
    let h = a.height as usize;
    let mut out = Image::new(a.width, a.height);
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let pa = [a.pixels[i], a.pixels[i + 1], a.pixels[i + 2], a.pixels[i + 3]];
            let pb = [b.pixels[i], b.pixels[i + 1], b.pixels[i + 2], b.pixels[i + 3]];
            let px = match kind {
                "fade" | "crossfade" | "dissolve" => lerp_px(pa, pb, p),
                "fadeblack" | "fadewhite" => {
                    let dip = if kind == "fadeblack" {
                        [0, 0, 0, 255]
                    } else {
                        [255, 255, 255, 255]
                    };
                    if p < 0.5 {
                        lerp_px(pa, dip, p * 2.0)
                    } else {
                        lerp_px(dip, pb, (p - 0.5) * 2.0)
                    }
                }
                "wiperight" => {
                    if (x as f64) < p * w as f64 {
                        pb
                    } else {
                        pa
                    }
                }
                "wipeleft" => {
                    if (x as f64) >= (1.0 - p) * w as f64 {
                        pb
                    } else {
                        pa
                    }
                }
                "wipedown" => {
                    if (y as f64) < p * h as f64 {
                        pb
                    } else {
                        pa
                    }
                }
                "wipeup" => {
                    if (y as f64) >= (1.0 - p) * h as f64 {
                        pb
                    } else {
                        pa
                    }
                }
                "slideright" | "slideleft" | "slideup" | "slidedown" => {
                    let (ox, oy) = match kind {
                        "slideright" => (-(w as f64) * (1.0 - p), 0.0),
                        "slideleft" => (w as f64 * (1.0 - p), 0.0),
                        "slidedown" => (0.0, -(h as f64) * (1.0 - p)),
                        _ => (0.0, h as f64 * (1.0 - p)),
                    };
                    let sx = x as f64 - ox;
                    let sy = y as f64 - oy;
                    if sx >= 0.0 && sx < w as f64 && sy >= 0.0 && sy < h as f64 {
                        let j = ((sy as usize) * w + sx as usize) * 4;
                        [
                            b.pixels[j],
                            b.pixels[j + 1],
                            b.pixels[j + 2],
                            b.pixels[j + 3],
                        ]
                    } else {
                        pa
                    }
                }
                "circleopen" | "circleclose" => {
                    let cx = w as f64 / 2.0;
                    let cy = h as f64 / 2.0;
                    let dx = x as f64 + 0.5 - cx;
                    let dy = y as f64 + 0.5 - cy;
                    let max_r = (cx * cx + cy * cy).sqrt();
                    let r = (dx * dx + dy * dy).sqrt();
                    let reveal = if kind == "circleopen" {
                        r < p * max_r
                    } else {
                        r > (1.0 - p) * max_r
                    };
                    if reveal {
                        pb
                    } else {
                        pa
                    }
                }
                "zoomin" => {
                    // Incoming fades in while shrinking from 125% to 100%.
                    let scale = 1.0 + 0.25 * (1.0 - p);
                    let cx = w as f64 / 2.0;
                    let cy = h as f64 / 2.0;
                    let sx = cx + (x as f64 + 0.5 - cx) / scale - 0.5;
                    let sy = cy + (y as f64 + 0.5 - cy) / scale - 0.5;
                    let zoomed = sample(b, sx, sy);
                    lerp_px(pa, zoomed, p)
                }
                _ => unreachable!(),
            };
            out.pixels[i..i + 4].copy_from_slice(&px);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(w: u32, h: u32, rgba: [u8; 4]) -> Image {
        Image::filled(w, h, rgba)
    }

    #[test]
    fn crossfade_midpoint_is_halfway() {
        let a = rect(8, 8, [200, 0, 0, 255]);
        let b = rect(8, 8, [0, 0, 200, 255]);
        let mid = blend(&a, &b, "fade", 0.5).unwrap().pixel(4, 4);
        assert_eq!(mid, [100, 0, 100, 255]);
        let start = blend(&a, &b, "fade", 0.0).unwrap().pixel(4, 4);
        assert_eq!(start, [200, 0, 0, 255]);
    }

    #[test]
    fn fadeblack_dips_through_black() {
        let a = rect(8, 8, [200, 40, 10, 255]);
        let b = rect(8, 8, [10, 40, 200, 255]);
        let mid = blend(&a, &b, "fadeblack", 0.5).unwrap().pixel(4, 4);
        assert_eq!(mid, [0, 0, 0, 255]);
    }

    #[test]
    fn wipes_and_slides_reveal_opposite_corners() {
        let a = rect(16, 16, [255, 0, 0, 255]);
        let b = rect(16, 16, [0, 255, 0, 255]);
        let right = blend(&a, &b, "wiperight", 0.5).unwrap();
        assert_eq!(right.pixel(2, 8), [0, 255, 0, 255]);
        assert_eq!(right.pixel(13, 8), [255, 0, 0, 255]);
        let left = blend(&a, &b, "wipeleft", 0.5).unwrap();
        assert_eq!(left.pixel(2, 8), [255, 0, 0, 255]);
        assert_eq!(left.pixel(13, 8), [0, 255, 0, 255]);
        let slide = blend(&a, &b, "slideleft", 0.5).unwrap();
        assert_eq!(slide.pixel(13, 8), [0, 255, 0, 255]);
        assert_eq!(slide.pixel(2, 8), [255, 0, 0, 255]);
        let slide = blend(&a, &b, "slideright", 0.5).unwrap();
        assert_eq!(slide.pixel(2, 8), [0, 255, 0, 255]);
        assert_eq!(slide.pixel(13, 8), [255, 0, 0, 255]);
    }

    #[test]
    fn unknown_transition_is_rejected() {
        let a = rect(4, 4, [0, 0, 0, 255]);
        let b = rect(4, 4, [0, 0, 0, 255]);
        assert!(blend(&a, &b, "pixelize", 0.5).is_err());
    }
}
