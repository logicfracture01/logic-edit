//! Timeline audio mixer: decodes WAV overlays, resamples, pans and sums into
//! one master buffer. Video-embedded audio joins once the moving-picture
//! decoder lands; overlays are fully supported today.

use crate::json::Json;
use crate::media::wav::{self, Audio};
use crate::project::Project;
use crate::util::{round, LogicError, Result};

pub const DEFAULT_RATE: u32 = 48_000;

#[derive(Clone, Debug)]
pub struct AudioOverlay {
    pub src: String,
    pub start: f64,
    pub in_point: f64,
    pub duration: Option<f64>,
    pub volume: f64,
    pub pan: f64,
    pub fade_in: f64,
    pub fade_out: f64,
    pub mute: bool,
}

pub fn overlays(project: &Project) -> Vec<AudioOverlay> {
    let mut out = Vec::new();
    let Some(list) = project.data.get("audioOverlays").and_then(|v| v.as_arr()) else {
        return out;
    };
    for ov in list {
        let src = ov.get("src").and_then(|v| v.as_str()).unwrap_or("");
        if src.is_empty() {
            continue;
        }
        out.push(AudioOverlay {
            src: src.to_string(),
            start: ov.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0),
            in_point: ov.get("in").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0),
            duration: ov.get("duration").and_then(|v| v.as_f64()),
            volume: ov.get("volume").and_then(|v| v.as_f64()).unwrap_or(1.0),
            pan: ov.get("pan").and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(-1.0, 1.0),
            fade_in: ov.get("fadeIn").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0),
            fade_out: ov.get("fadeOut").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0),
            mute: ov.get("mute").and_then(|v| v.as_bool()).unwrap_or(false),
        });
    }
    out
}

/// Mix every overlay into a stereo (or mono) master at `rate`.
pub fn mix(project: &Project, rate: u32, channels: u16) -> Result<Audio> {
    mix_range(project, rate, channels, 0.0, project.duration())
}

/// Mix only the project time range `[from, to)`. The returned audio starts at
/// `from`, so a 5 s cut of an hour-long timeline allocates 5 s, not an hour.
pub fn mix_range(project: &Project, rate: u32, channels: u16, from: f64, to: f64) -> Result<Audio> {
    if rate < 8000 || rate > 192_000 {
        return Err(LogicError::invalid("audio sample rate must be 8000..192000"));
    }
    if !matches!(channels, 1 | 2) {
        return Err(LogicError::invalid("audio channels must be 1 or 2"));
    }
    let duration = project.duration();
    let from = if from.is_finite() { from.max(0.0) } else { 0.0 };
    let to = if to.is_finite() { to.max(from) } else { duration };
    let from = from.min(duration);
    let to = to.min(duration);
    let range_start = (from * rate as f64).round() as usize;
    let total = (((to - from) * rate as f64).ceil() as usize).max(0);
    let mut master = vec![0f32; total * channels as usize];
    for ov in overlays(project) {
        if ov.mute || ov.volume == 0.0 {
            continue;
        }
        let path = project.resolve(&ov.src);
        let data = std::fs::read(&path).map_err(|e| {
            LogicError::new(
                "E_MEDIA",
                format!("cannot read audio {}: {}", path.display(), e),
            )
        })?;
        let decoded = wav::decode(&data)?;
        let src = if decoded.sample_rate == rate && decoded.channels == channels {
            decoded
        } else {
            wav::convert(&decoded, rate, channels)
        };
        let avail = src.duration();
        let in_point = ov.in_point.min(avail);
        let want = ov.duration.unwrap_or(avail - in_point);
        if want <= 0.0 {
            continue;
        }
        let length = want.min(avail - in_point).min(duration - ov.start);
        if length <= 0.0 {
            continue;
        }
        let start_frame = (ov.start * rate as f64).round() as usize;
        let frames = (length * rate as f64).round() as usize;
        let src_start = (in_point * rate as f64).round() as usize;
        let (lg, rg) = pan_gains(ov.pan);
        let fade_in = ov.fade_in.min(length);
        let fade_out = ov.fade_out.min(length);
        // Start at the first overlay sample inside the requested range.
        let first = range_start.saturating_sub(start_frame);
        if first >= frames {
            continue;
        }
        for i in first..frames {
            let dst = start_frame + i;
            let rel = dst - range_start;
            if rel >= total {
                break;
            }
            let sf = src_start + i;
            if sf >= src.frames() {
                break;
            }
            let t = i as f64 / rate as f64;
            let mut env = 1.0;
            if fade_in > 0.0 && t < fade_in {
                env *= t / fade_in;
            }
            if fade_out > 0.0 {
                let left = length - t;
                if left < fade_out {
                    env *= (left / fade_out).clamp(0.0, 1.0);
                }
            }
            for c in 0..channels as usize {
                let gain = if channels == 1 {
                    ov.volume * env
                } else if c == 0 {
                    ov.volume * lg * env
                } else {
                    ov.volume * rg * env
                };
                let idx = rel * channels as usize + c;
                master[idx] += src.sample(sf, c.min(src.channels.saturating_sub(1) as usize)) * gain as f32;
            }
        }
    }
    // Guard against clipping from stacked tracks without changing quiet mixes.
    let peak = master.iter().fold(0f32, |m, v| m.max(v.abs()));
    if peak > 1.0 {
        let scale = 1.0 / peak;
        for v in master.iter_mut() {
            *v *= scale;
        }
    }
    Ok(Audio {
        sample_rate: rate,
        channels,
        samples: master,
    })
}

fn pan_gains(pan: f64) -> (f64, f64) {
    // Linear balance: centre keeps unity on both sides.
    ((1.0 - pan.max(0.0)), (1.0 + pan.min(0.0)))
}

pub fn add_overlay(
    project: &mut Project,
    src: &str,
    start: f64,
    in_point: f64,
    duration: Option<f64>,
    volume: f64,
    pan: f64,
    track: i64,
) -> Result<Json> {
    add_overlay_opts(project, src, start, in_point, duration, volume, pan, track, false)
}

#[allow(clippy::too_many_arguments)]
pub fn add_overlay_opts(
    project: &mut Project,
    src: &str,
    start: f64,
    in_point: f64,
    duration: Option<f64>,
    volume: f64,
    pan: f64,
    track: i64,
    mute: bool,
) -> Result<Json> {
    let abs = project.resolve(src);
    let data = std::fs::read(&abs)
        .map_err(|e| LogicError::new("E_MEDIA", format!("cannot read audio {}: {}", abs.display(), e)))?;
    let decoded = wav::decode(&data)?;
    if decoded.frames() == 0 {
        return Err(LogicError::new("E_MEDIA", "audio file has no samples"));
    }
    if start < 0.0 || in_point < 0.0 {
        return Err(LogicError::invalid("audio start/in must be >= 0"));
    }
    let available = decoded.duration() - in_point;
    let duration = match duration {
        Some(d) => {
            if d <= 0.0 {
                return Err(LogicError::invalid("audio duration must be > 0"));
            }
            d.min(available.max(0.0))
        }
        None => available.max(0.0),
    };
    if duration <= 0.0 {
        return Err(LogicError::invalid("audio in-point is past the end of the file"));
    }
    if !(-1.0..=1.0).contains(&pan) {
        return Err(LogicError::invalid("audio pan must be -1..1"));
    }
    if volume < 0.0 {
        return Err(LogicError::invalid("audio volume must be >= 0"));
    }
    let mut ov = Json::obj();
    ov.set("src", Json::str(project.relativize(&abs.to_string_lossy())));
    ov.set("start", Json::num(round(start)));
    ov.set("in", Json::num(round(in_point)));
    ov.set("duration", Json::num(round(duration)));
    ov.set("volume", Json::num(round(volume)));
    ov.set("pan", Json::num(round(pan)));
    ov.set("track", Json::Int(track));
    ov.set("label", Json::str(src));
    if mute {
        ov.set("mute", Json::Bool(true));
    }
    let list = project
        .data
        .get_mut("audioOverlays")
        .and_then(|v| v.as_arr_mut());
    match list {
        Some(list) => list.push(ov.clone()),
        None => {
            project.data.set("audioOverlays", Json::Arr(vec![ov.clone()]));
        }
    }
    if let Some(list) = project.data.get_mut("audioOverlays").and_then(|v| v.as_arr_mut()) {
        list.sort_by(|a, b| {
            let ta = a.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let tb = b.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0);
            ta.partial_cmp(&tb).unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    Ok(ov)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::make_clip;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn tempdir() -> PathBuf {
        let n = N.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "le-audio-{}-{}-{}",
            std::process::id(),
            n,
            crate::util::short_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sine(rate: u32, seconds: f64, hz: f64) -> Audio {
        let frames = (rate as f64 * seconds) as usize;
        let mut samples = Vec::with_capacity(frames);
        for f in 0..frames {
            samples.push(
                (2.0 * std::f64::consts::PI * hz * f as f64 / rate as f64).sin() as f32 * 0.5,
            );
        }
        Audio {
            sample_rate: rate,
            channels: 1,
            samples,
        }
    }

    #[test]
    fn mixes_overlay_at_offset_with_volume() {
        let dir = tempdir();
        let p = Project::create(&dir, None, None, None, None).unwrap();
        fs::write(dir.join("a.wav"), wav::encode(&sine(48000, 1.0, 440.0))).unwrap();
        let mut p = p;
        p.add_clip(make_clip(None, Some("color"), 2.0, "#000000").unwrap(), None)
            .unwrap();
        let ov = add_overlay(&mut p, "a.wav", 0.5, 0.0, None, 0.5, 0.0, 2).unwrap();
        assert_eq!(ov.get("start").unwrap().as_f64(), Some(0.5));
        let mixed = mix(&p, 48000, 2).unwrap();
        assert_eq!(mixed.frames(), 96000);
        // Silence before the overlay, signal after.
        let rms = |start: usize| -> f32 {
            let mut sum = 0f32;
            for i in 0..1000 {
                let v = mixed.sample(start + i, 0);
                sum += v * v;
            }
            (sum / 1000.0).sqrt()
        };
        assert!(rms(1000) < 1e-4, "expected silence before the overlay");
        assert!(rms(30000) > 0.1, "expected signal inside the overlay");
        assert!(rms(80000) < 1e-4, "expected silence after the overlay");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mix_range_allocates_and_clips_only_the_range() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        p.add_clip(make_clip(None, Some("color"), 4.0, "#000000").unwrap(), None)
            .unwrap();
        let flat = Audio {
            sample_rate: 48000,
            channels: 2,
            samples: vec![0.25; 48000 * 2 * 4],
        };
        fs::write(dir.join("a.wav"), wav::encode(&flat)).unwrap();
        add_overlay(&mut p, "a.wav", 0.0, 0.0, None, 1.0, 0.0, 2).unwrap();
        let ranged = mix_range(&p, 48000, 2, 1.0, 2.0).unwrap();
        assert_eq!(ranged.frames(), 48000);
        assert!((ranged.sample(0, 0) - 0.25).abs() < 1e-6);
        assert!((ranged.sample(47999, 1) - 0.25).abs() < 1e-6);
        // A range before a late overlay stays silent but still has the right size.
        {
            let list = p
                .data
                .get_mut("audioOverlays")
                .and_then(|v| v.as_arr_mut())
                .unwrap();
            list[0].set("start", Json::num(3.0));
        }
        let silent = mix_range(&p, 48000, 2, 0.0, 1.0).unwrap();
        assert_eq!(silent.frames(), 48000);
        assert!(silent.samples.iter().all(|v| *v == 0.0));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn linear_fade_in_and_out() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        p.add_clip(make_clip(None, Some("color"), 3.0, "#000000").unwrap(), None)
            .unwrap();
        let flat = Audio {
            sample_rate: 48000,
            channels: 1,
            samples: vec![0.5; 48000 * 2],
        };
        fs::write(dir.join("a.wav"), wav::encode(&flat)).unwrap();
        add_overlay(&mut p, "a.wav", 0.0, 0.0, None, 1.0, 0.0, 2).unwrap();
        {
            let list = p
                .data
                .get_mut("audioOverlays")
                .and_then(|v| v.as_arr_mut())
                .unwrap();
            list[0].set("fadeIn", Json::num(1.0));
            list[0].set("fadeOut", Json::num(1.0));
        }
        let mixed = mix(&p, 48000, 2).unwrap();
        let at = |t: f64| mixed.sample((t * 48000.0) as usize, 0);
        assert!((at(0.5) - 0.25).abs() < 0.02, "{}", at(0.5));
        assert!((at(1.0) - 0.5).abs() < 0.02, "{}", at(1.0));
        assert!((at(1.5) - 0.25).abs() < 0.02, "{}", at(1.5));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn panning_shifts_balance() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        p.add_clip(make_clip(None, Some("color"), 1.0, "#000000").unwrap(), None)
            .unwrap();
        fs::write(dir.join("a.wav"), wav::encode(&sine(48000, 0.5, 220.0))).unwrap();
        add_overlay(&mut p, "a.wav", 0.0, 0.0, None, 1.0, 1.0, 2).unwrap();
        let mixed = mix(&p, 48000, 2).unwrap();
        let mut left = 0f32;
        let mut right = 0f32;
        for i in 0..1000 {
            left += mixed.sample(i, 0).abs();
            right += mixed.sample(i, 1).abs();
        }
        assert!(right > left, "left={} right={}", left, right);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_missing_and_bad() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        assert!(add_overlay(&mut p, "nope.wav", 0.0, 0.0, None, 1.0, 0.0, 2).is_err());
        fs::write(dir.join("x.wav"), b"junk").unwrap();
        assert!(add_overlay(&mut p, "x.wav", 0.0, 0.0, None, 1.0, 0.0, 2).is_err());
        fs::remove_dir_all(&dir).ok();
    }
}
