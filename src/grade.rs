//! Native clip grading: the numeric subset of the JS `grade` object.
//!
//! Supported keys: `brightness` (-1..1, additive), `contrast` (1 = neutral),
//! `saturation` (1 = neutral), `gamma` (1 = neutral), `hue` (degrees),
//! `temperature` and `tint` (-100..100), `shadows` and `highlights` (approximate
//! lift/gain). Values are clamped per pixel, alpha is preserved.
//!
//! `grade.curves` and clip `cdl` are ffmpeg expression syntax; they are rejected
//! with `E_INVALID` instead of being ignored.

use super::media::Image;
use crate::json::Json;
use crate::util::{LogicError, Result};

pub const KEYS: &[&str] = &[
    "brightness",
    "contrast",
    "saturation",
    "gamma",
    "hue",
    "temperature",
    "tint",
    "shadows",
    "highlights",
];

fn number(grade: &Json, key: &str) -> Option<f64> {
    grade.get(key).and_then(|v| v.as_f64())
}

/// `Some(reason)` when a clip carries effects this build cannot render.
pub fn unsupported(clip: &Json) -> Option<&'static str> {
    if clip.get("cdl").is_some() {
        return Some("clip.cdl is not supported natively; remove it or bake it");
    }
    if clip
        .get("grade")
        .and_then(|g| g.get("curves"))
        .is_some()
    {
        return Some("grade.curves uses ffmpeg expression syntax; remove it or bake it");
    }
    None
}

/// Apply the clip's grade to a composited layer, if it has one.
pub fn apply_clip(img: &mut Image, clip: &Json) -> Result<()> {
    if let Some(reason) = unsupported(clip) {
        return Err(LogicError::invalid(reason));
    }
    let Some(grade) = clip.get("grade") else {
        return Ok(());
    };
    if grade.as_obj().is_none() {
        return Err(LogicError::invalid("clip.grade must be an object"));
    }
    apply(img, grade)
}

/// Apply grade values to `img` in place.
pub fn apply(img: &mut Image, grade: &Json) -> Result<()> {
    let brightness = number(grade, "brightness").unwrap_or(0.0).clamp(-1.0, 1.0);
    let contrast = number(grade, "contrast").unwrap_or(1.0).max(0.0);
    let saturation = number(grade, "saturation").unwrap_or(1.0).max(0.0);
    let gamma = number(grade, "gamma").unwrap_or(1.0);
    if !(gamma > 0.0) || !gamma.is_finite() {
        return Err(LogicError::invalid("grade.gamma must be > 0"));
    }
    let hue = number(grade, "hue").unwrap_or(0.0);
    let temperature = number(grade, "temperature").unwrap_or(0.0).clamp(-100.0, 100.0);
    let tint = number(grade, "tint").unwrap_or(0.0).clamp(-100.0, 100.0);
    let shadows = number(grade, "shadows").unwrap_or(0.0).clamp(-1.0, 1.0);
    let highlights = number(grade, "highlights").unwrap_or(0.0).clamp(-1.0, 1.0);

    let neutral = brightness == 0.0
        && contrast == 1.0
        && saturation == 1.0
        && gamma == 1.0
        && hue == 0.0
        && temperature == 0.0
        && tint == 0.0
        && shadows == 0.0
        && highlights == 0.0;
    if neutral {
        return Ok(());
    }

    let (hue_sin, hue_cos) = hue.to_radians().sin_cos();
    let m = [
        0.213 + hue_cos * 0.787 - hue_sin * 0.213,
        0.715 - hue_cos * 0.715 - hue_sin * 0.715,
        0.072 - hue_cos * 0.072 + hue_sin * 0.928,
        0.213 - hue_cos * 0.213 + hue_sin * 0.143,
        0.715 + hue_cos * 0.285 + hue_sin * 0.140,
        0.072 - hue_cos * 0.072 - hue_sin * 0.283,
        0.213 - hue_cos * 0.213 - hue_sin * 0.787,
        0.715 - hue_cos * 0.715 + hue_sin * 0.715,
        0.072 + hue_cos * 0.928 + hue_sin * 0.072,
    ];
    let temp_shift = temperature / 100.0 * 0.35 * 255.0;
    let tint_shift = tint / 100.0 * 0.25 * 255.0;
    let gamma_inv = 1.0 / gamma;

    for px in img.pixels.chunks_exact_mut(4) {
        let mut c = [px[0] as f64, px[1] as f64, px[2] as f64];
        // eq: brightness, contrast, saturation, gamma.
        for v in c.iter_mut() {
            *v += brightness * 255.0;
            *v = (*v - 128.0) * contrast + 128.0;
        }
        let luma = 0.299 * c[0] + 0.587 * c[1] + 0.114 * c[2];
        for v in c.iter_mut() {
            *v = luma + (*v - luma) * saturation;
            *v = (*v / 255.0).max(0.0).powf(gamma_inv) * 255.0;
        }
        if hue != 0.0 {
            let r = c[0];
            let g = c[1];
            let b = c[2];
            c = [
                m[0] * r + m[1] * g + m[2] * b,
                m[3] * r + m[4] * g + m[5] * b,
                m[6] * r + m[7] * g + m[8] * b,
            ];
        }
        c[0] += temp_shift;
        c[2] -= temp_shift;
        c[1] += tint_shift;
        // Approximate shadows/highlights as lift at the dark end and gain at the
        // bright end, mirroring the JS curve endpoints.
        for v in c.iter_mut() {
            let t = (*v / 255.0).clamp(0.0, 1.0);
            *v += shadows * 0.08 * 255.0 * (1.0 - t);
            *v += highlights * 0.02 * 255.0 * t;
        }
        for i in 0..3 {
            px[i] = c[i].round().clamp(0.0, 255.0) as u8;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(rgba: [u8; 4]) -> Image {
        Image::filled(4, 4, rgba)
    }

    fn grade(pairs: &[(&str, f64)]) -> Json {
        let mut g = Json::obj();
        for (k, v) in pairs {
            g.set(k, Json::num(*v));
        }
        g
    }

    #[test]
    fn neutral_is_a_no_op() {
        let mut a = img([200, 100, 50, 255]);
        apply(&mut a, &grade(&[("contrast", 1.0), ("saturation", 1.0)])).unwrap();
        assert_eq!(a.pixel(1, 1), [200, 100, 50, 255]);
    }

    #[test]
    fn saturation_zero_is_luma_and_alpha_survives() {
        let mut a = img([255, 0, 0, 77]);
        apply(&mut a, &grade(&[("saturation", 0.0)])).unwrap();
        let px = a.pixel(1, 1);
        assert_eq!(px[0], px[1]);
        assert_eq!(px[1], px[2]);
        assert_eq!(px[3], 77);
        assert!((px[0] as i32 - 76).abs() <= 1, "{px:?}");
    }

    #[test]
    fn brightness_contrast_gamma_and_temperature() {
        let mut a = img([100, 100, 100, 255]);
        apply(&mut a, &grade(&[("brightness", 0.2)])).unwrap();
        assert!(a.pixel(0, 0)[0] > 100);
        let mut b = img([200, 200, 200, 255]);
        apply(&mut b, &grade(&[("contrast", 2.0)])).unwrap();
        assert_eq!(b.pixel(0, 0)[0], 255);
        let mut c = img([64, 64, 64, 255]);
        apply(&mut c, &grade(&[("gamma", 2.0)])).unwrap();
        assert!(c.pixel(0, 0)[0] > 64);
        let mut d = img([100, 100, 100, 255]);
        apply(&mut d, &grade(&[("temperature", 100.0)])).unwrap();
        let px = d.pixel(0, 0);
        assert!(px[0] > 100 && px[2] < 100, "{px:?}");
    }

    #[test]
    fn curves_and_cdl_are_rejected() {
        let mut clip = Json::obj();
        clip.set("grade", grade(&[("curves", 0.0)]));
        assert!(apply_clip(&mut img([0, 0, 0, 255]), &clip).is_err());
        let mut clip = Json::obj();
        clip.set("cdl", Json::obj());
        assert!(apply_clip(&mut img([0, 0, 0, 255]), &clip).is_err());
    }
}
