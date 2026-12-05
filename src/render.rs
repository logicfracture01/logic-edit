//! Timeline compositor and frame writers.
//!
//! Supported outputs (chosen by extension, never by guessing):
//!   .png .bmp .ppm   one composited frame at --time
//!   .apng            animated PNG
//!   .avi             uncompressed RGB AVI
//!   <dir>/ or %d     PNG frame sequence (resumable: intact frames are kept)
//!
//! Still clips (colour/image) are fully composited with fit, position, scale,
//! opacity, rotation and linear keyframes. Moving-picture decode is the next
//! engine slice and reports E_MEDIA rather than producing a broken file.

use crate::json::Json;
use crate::journal::{Journal, Status};
use crate::limits::LimitPlan;
use crate::media::apng::ApngAnimation;
use crate::media::avi::AviWriter;
use crate::media::avi_mjpeg::MjpegAviWriter;
use crate::media::{self, png, Fit, Image};
use crate::project::{clip_duration, Project};
use crate::util::{parse_time, round, LogicError, Result};
use std::collections::HashMap;
use std::fs::{self, File};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct RenderOptions {
    pub out: String,
    pub time: f64,
    pub from: f64,
    pub to: f64,
    pub fit: Fit,
    pub overwrite: bool,
    /// Encode `.avi` video as MJPEG instead of uncompressed RGB.
    pub mjpeg: bool,
}

impl RenderOptions {
    pub fn from_flags(out: &str) -> RenderOptions {
        RenderOptions {
            out: out.to_string(),
            time: 0.0,
            from: 0.0,
            to: f64::NAN,
            fit: Fit::Contain,
            overwrite: false,
            mjpeg: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Png,
    Jpeg,
    Bmp,
    Ppm,
    Apng,
    Avi,
    Gif,
    Wav,
    Sequence,
}

/// True when the target is a single still image (one frame selected by --time).
pub fn target_is_still(out: &str) -> Result<bool> {
    Ok(matches!(
        format_for(out)?,
        Format::Png | Format::Jpeg | Format::Bmp | Format::Ppm
    ))
}

fn format_for(out: &str) -> Result<Format> {
    if frame_token(out).is_some() || out.ends_with('/') || Path::new(out).extension().is_none() {
        return Ok(Format::Sequence);
    }
    let ext = Path::new(out)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    Ok(match ext.as_str() {
        "png" => Format::Png,
        "jpg" | "jpeg" => Format::Jpeg,
        "bmp" => Format::Bmp,
        "ppm" | "pgm" => Format::Ppm,
        "apng" => Format::Apng,
        "avi" => Format::Avi,
        "gif" => Format::Gif,
        "wav" => Format::Wav,
        "mp4" | "mov" | "mkv" | "webm" => {
            return Err(LogicError::new(
                "E_FORMAT",
                format!(
                    "{} needs an H.264/VP9 encoder, which this build does not have yet; use .apng or .avi (see AGENT.md)",
                    ext
                ),
            ))
        }
        "mp3" | "aac" | "m4a" | "flac" | "ogg" | "opus" => {
            return Err(LogicError::new(
                "E_FORMAT",
                format!(
                    "{} audio encoding is not in this build yet; use .wav (16-bit PCM)",
                    ext
                ),
            ))
        }
        _ => Format::Sequence,
    })
}

pub struct RenderReport {
    pub output: String,
    pub frames: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub format: String,
    pub seconds: f64,
}

impl RenderReport {
    pub fn to_json(&self) -> Json {
        let mut j = Json::obj();
        j.set("output", Json::str(self.output.clone()));
        j.set("format", Json::str(self.format.clone()));
        j.set("frames", Json::Int(self.frames as i64));
        j.set("width", Json::Int(self.width as i64));
        j.set("height", Json::Int(self.height as i64));
        j.set("fps", Json::num(self.fps));
        j.set("duration", Json::num(self.seconds));
        j.set("bytes", Json::Int(file_size(&self.output)));
        j
    }
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn file_size(path: &str) -> i64 {
    fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0)
}

pub fn render(project: &Project, opts: &RenderOptions, limits: &LimitPlan, progress: bool) -> Result<RenderReport> {
    let format = format_for(&opts.out)?;
    let width = project.width().round().max(1.0) as u32;
    let height = project.height().round().max(1.0) as u32;
    media::check_canvas(width, height)?;
    let fps = project.fps();
    if !(fps > 0.0) {
        return Err(LogicError::invalid("project.fps must be > 0"));
    }
    let total = project.duration();
    if total <= 0.0 {
        return Err(LogicError::invalid("timeline is empty: nothing to render"));
    }
    let from = opts.from.max(0.0).min(total);
    let to = if opts.to.is_nan() { total } else { opts.to.min(total) };
    if to <= from {
        return Err(LogicError::invalid("render range is empty"));
    }

    if opts.mjpeg && format != Format::Avi {
        return Err(LogicError::usage(
            "--codec mjpeg is only supported with a .avi output",
        ));
    }
    let out_path = absolute(&project.resolve(&opts.out));
    if !matches!(format, Format::Sequence) && out_path.exists() && !opts.overwrite {
        return Err(LogicError::conflict(format!(
            "output exists: {} (pass --force to overwrite)",
            out_path.display()
        )));
    }

    let state = project.dir.join(crate::project::STATE_DIR);
    let journal = Journal::new(&state);
    let mut plan = Json::obj();
    plan.set("output", Json::str(out_path.to_string_lossy().to_string()));
    plan.set("width", Json::Int(width as i64));
    plan.set("height", Json::Int(height as i64));
    plan.set("fps", Json::num(fps));
    plan.set("from", Json::num(from));
    plan.set("to", Json::num(to));
    plan.set("fit", Json::str(format!("{:?}", opts.fit).to_ascii_lowercase()));
    plan.set("codec", Json::str(if opts.mjpeg { "mjpeg" } else { "rgb" }));
    plan.set("limits", limits.to_json());
    let steps: Vec<&str> = match format {
        Format::Wav => vec!["mix", "finish"],
        Format::Png | Format::Jpeg | Format::Bmp | Format::Ppm => vec!["composite", "finish"],
        Format::Apng | Format::Avi | Format::Gif => vec!["frames", "encode", "finish"],
        Format::Sequence => vec!["frames", "finish"],
    };
    let job = journal.create("render", plan, &steps)?;
    let job_id = job.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    journal.start(&job_id)?;
    journal.mark_step(&job_id, 0, Status::Running, None, None)?;

    let started = std::time::Instant::now();
    let sched = schedule(project);
    let result = match format {
        Format::Png | Format::Jpeg | Format::Bmp | Format::Ppm => {
            render_single(project, &sched, opts, format, width, height, total)
        }
        Format::Apng => render_apng(
            project, &sched, opts, width, height, fps, from, to, progress, limits.workers,
        ),
        Format::Avi => render_avi(
            project, &sched, opts, width, height, fps, from, to, progress, limits.workers,
        ),
        Format::Gif => render_gif(
            project, &sched, opts, width, height, fps, from, to, progress, limits.workers,
        ),
        Format::Wav => render_wav(project, opts, from, to),
        Format::Sequence => render_sequence(
            project, &sched, opts, width, height, fps, from, to, progress, limits.workers,
        ),
    };

    let seconds = round(started.elapsed().as_secs_f64());
    match result {
        Ok((frames, format_name)) => {
            // Steps are ["frames", "encode", "finish"] for encoded formats and
            // ["<produce>", "finish"] otherwise. Only the step that actually
            // writes the target gets the output path.
            let producer = if steps.len() == 3 { 1 } else { 0 };
            let out_text = out_path.to_string_lossy().to_string();
            for (i, _) in steps.iter().enumerate() {
                let output = if i == producer { Some(out_text.as_str()) } else { None };
                journal.mark_step(&job_id, i, Status::Done, output, None)?;
            }
            let mut summary = Json::obj();
            summary.set("frames", Json::Int(frames as i64));
            summary.set("seconds", Json::num(seconds));
            summary.set("format", Json::str(format_name.clone()));
            journal.finish(&job_id, Status::Done, Some(summary), None)?;
            Ok(RenderReport {
                output: out_path.to_string_lossy().to_string(),
                frames,
                width,
                height,
                fps,
                format: format_name,
                seconds,
            })
        }
        Err(e) => {
            let _ = journal.abort(&job_id, &e.message);
            Err(e)
        }
    }
}

fn render_single(
    project: &Project,
    sched: &Schedule,
    opts: &RenderOptions,
    format: Format,
    width: u32,
    height: u32,
    total: f64,
) -> Result<(u64, String)> {
    if !opts.time.is_finite() {
        return Err(LogicError::invalid("render --time must be a finite number"));
    }
    let t = opts.time.clamp(0.0, (total - 1e-6).max(0.0));
    let frame = composite_frame(project, sched, t, width, height, opts.fit, &mut Cache::new())?;
    let out = project.resolve(&opts.out);
    let data = match format {
        Format::Png => png::encode(&frame)?,
        Format::Jpeg => media::jpeg_encode::encode(&frame, 90)?,
        Format::Bmp => media::bmp::encode(&frame),
        _ => media::pnm::encode_ppm(&frame),
    };
    write_atomic(&out, &data)?;
    let name = match format {
        Format::Png => "png",
        Format::Jpeg => "jpeg",
        Format::Bmp => "bmp",
        _ => "ppm",
    };
    Ok((1, name.to_string()))
}

struct Cache {
    images: HashMap<String, std::sync::Arc<Image>>,
    videos: HashMap<String, media::video::Video>,
    /// Last video frame served. Consecutive output frames often ask for the
    /// same source index (low-fps source on a high-fps timeline, or a hold).
    last_frame: Option<(String, usize, std::sync::Arc<Image>)>,
}

impl Cache {
    fn new() -> Cache {
        Cache {
            images: HashMap::new(),
            videos: HashMap::new(),
            last_frame: None,
        }
    }
    fn with_images(images: HashMap<String, std::sync::Arc<Image>>) -> Cache {
        Cache {
            images,
            videos: HashMap::new(),
            last_frame: None,
        }
    }
    fn image(&mut self, path: &str) -> Result<std::sync::Arc<Image>> {
        if let Some(img) = self.images.get(path) {
            return Ok(img.clone());
        }
        let img = std::sync::Arc::new(media::load(path)?);
        self.images.insert(path.to_string(), img.clone());
        Ok(img)
    }
    fn video_info(&mut self, path: &str) -> Result<media::video::VideoInfo> {
        if !self.videos.contains_key(path) {
            let v = media::video::Video::open(Path::new(path))?;
            self.videos.insert(path.to_string(), v);
        }
        Ok(self
            .videos
            .get(path)
            .map(|v| v.info())
            .unwrap_or(media::video::VideoInfo {
                width: 0,
                height: 0,
                fps: 1.0,
                frames: 0,
                format: "?",
            }))
    }
    fn video_frame(&mut self, path: &str, index: usize) -> Result<std::sync::Arc<Image>> {
        if let Some((last_path, last_index, image)) = &self.last_frame {
            if last_path == path && *last_index == index {
                return Ok(image.clone());
            }
        }
        let frame = self
            .videos
            .get(path)
            .ok_or_else(|| LogicError::new("E_MEDIA", "video was not opened"))?
            .frame(index)?;
        self.last_frame = Some((path.to_string(), index, frame.clone()));
        Ok(frame)
    }
}

/// Per-render timeline layout: clip spans and outgoing transition kinds.
struct Schedule {
    spans: Vec<(usize, f64, f64)>,
    transitions: Vec<Option<(String, f64)>>,
}

fn schedule(project: &Project) -> Schedule {
    let clips = project.timeline();
    let overlaps = project.overlaps();
    let mut spans = Vec::with_capacity(clips.len());
    let mut transitions = vec![None; clips.len()];
    let mut start = 0.0;
    for (i, clip) in clips.iter().enumerate() {
        let dur = clip_duration(clip);
        spans.push((i, start, start + dur));
        if overlaps[i] > 0.0 {
            if let Some((kind, _)) = project.transition_after(clip) {
                transitions[i] = Some((kind, overlaps[i]));
            }
        }
        start += dur - overlaps[i];
    }
    Schedule { spans, transitions }
}

/// Composite one frame at absolute timeline time `t`.
fn composite_frame(
    project: &Project,
    schedule: &Schedule,
    t: f64,
    width: u32,
    height: u32,
    fit: Fit,
    cache: &mut Cache,
) -> Result<Image> {
    let bg = media::parse_color(
        project
            .data
            .get("background")
            .and_then(|v| v.as_str())
            .unwrap_or("#000000"),
    )
    .unwrap_or([0, 0, 0, 255]);
    let mut canvas = Image::filled(width, height, bg);

    let clips = project.timeline();
    let spans = &schedule.spans;
    let active: Vec<(usize, f64)> = spans
        .iter()
        .filter(|(_, start, end)| t >= *start && t < *end)
        .map(|(i, start, _)| (*i, t - start))
        .collect();
    if active.is_empty() {
        return Ok(canvas);
    }

    let mut layer: Option<Image> = None;
    for (k, (index, local)) in active.iter().enumerate() {
        let mut current =
            render_clip(project, &clips[*index], *local, width, height, fit, cache)?;
        crate::grade::apply_clip(&mut current, &clips[*index])?;
        let Some(previous) = layer.take() else {
            layer = Some(current);
            continue;
        };
        let prev_index = active[k - 1].0;
        let transition = if *index == prev_index + 1 {
            schedule.transitions[prev_index]
                .as_ref()
                .filter(|(_, d)| t >= spans[*index].1 && *d > 0.0)
                .cloned()
        } else {
            None
        };
        layer = Some(match transition {
            Some((kind, duration)) => {
                let p = (t - spans[*index].1) / duration;
                crate::transition::blend(&previous, &current, &kind, p)?
            }
            None => {
                let mut base = previous;
                for (dst, src) in base
                    .pixels
                    .chunks_exact_mut(4)
                    .zip(current.pixels.chunks_exact(4))
                {
                    media::blend(dst, [src[0], src[1], src[2], src[3]]);
                }
                base
            }
        });
    }
    let layer = layer.unwrap_or_else(|| Image::filled(width, height, bg));
    for (dst, src) in canvas
        .pixels
        .chunks_exact_mut(4)
        .zip(layer.pixels.chunks_exact(4))
    {
        media::blend(dst, [src[0], src[1], src[2], src[3]]);
    }
    Ok(canvas)
}

fn render_clip(
    project: &Project,
    clip: &Json,
    local: f64,
    width: u32,
    height: u32,
    fit: Fit,
    cache: &mut Cache,
) -> Result<Image> {
    let ty = clip.get("type").and_then(|v| v.as_str()).unwrap_or("video");
    let tr = clip.get("transform");
    let scale = transform_number(tr, "scale", local).unwrap_or(1.0).max(0.0001);
    let opacity = transform_number(tr, "opacity", local).unwrap_or(1.0).clamp(0.0, 1.0);
    let rotate = transform_number(tr, "rotate", local).unwrap_or(0.0);

    let mut layer = Image::new(width, height);
    match ty {
        "color" => {
            let raw = clip
                .get("color")
                .and_then(|v| v.as_str())
                .or_else(|| clip.get("src").and_then(|v| v.as_str()))
                .unwrap_or("#000000");
            let c = media::parse_color(raw)?;
            let (rw, rh) = fitted_size_scaled(width, height, scale);
            let (x, y) = position(tr, width, height, rw, rh, local);
            if rotate.abs() < 0.0001 {
                media::fill_rect(&mut layer, x, y, rw, rh, c, opacity);
            } else {
                let mut solid = Image::filled(rw, rh, c);
                apply_opacity(&mut solid, opacity);
                blit_layer(&mut layer, &solid, x, y, rotate, width, height);
            }
        }
        "image" => {
            let src = clip.get("src").and_then(|v| v.as_str()).unwrap_or("");
            if src.is_empty() {
                return Err(LogicError::invalid("image clip has no src"));
            }
            let path = project.resolve(src);
            let image = cache.image(&path.to_string_lossy())?;
            let (w, h) = media::fitted_size(image.width, image.height, width, height, fit);
            let w = ((w as f64 * scale).round() as u32).max(1);
            let h = ((h as f64 * scale).round() as u32).max(1);
            let (x, y) = position(tr, width, height, w, h, local);
            if rotate.abs() < 0.0001 {
                // Scale straight into the layer; no full-size intermediate.
                media::blit(&mut layer, &image, x, y, w, h, opacity);
            } else {
                let mut scaled = Image::new(w, h);
                media::blit(&mut scaled, &image, 0, 0, w, h, 1.0);
                apply_opacity(&mut scaled, opacity);
                blit_layer(&mut layer, &scaled, x, y, rotate, width, height);
            }
        }
        "video" => {
            let src = clip.get("src").and_then(|v| v.as_str()).unwrap_or("");
            if src.is_empty() {
                return Err(LogicError::invalid("video clip has no src"));
            }
            let path = project.resolve(src);
            let key = path.to_string_lossy().to_string();
            let info = cache.video_info(&key)?;
            let in_point = clip.get("in").and_then(|v| v.as_f64()).unwrap_or(0.0).max(0.0);
            let speed = clip.get("speed").and_then(|v| v.as_f64()).unwrap_or(1.0).max(0.0001);
            let at = in_point + local * speed;
            let index = (at * info.fps).floor().max(0.0) as usize;
            let image = cache.video_frame(&key, index)?;
            let (w, h) = media::fitted_size(image.width, image.height, width, height, fit);
            let w = ((w as f64 * scale).round() as u32).max(1);
            let h = ((h as f64 * scale).round() as u32).max(1);
            let (x, y) = position(tr, width, height, w, h, local);
            if rotate.abs() < 0.0001 {
                media::blit(&mut layer, &image, x, y, w, h, opacity);
            } else {
                let mut scaled = Image::new(w, h);
                media::blit(&mut scaled, &image, 0, 0, w, h, 1.0);
                apply_opacity(&mut scaled, opacity);
                blit_layer(&mut layer, &scaled, x, y, rotate, width, height);
            }
        }
        other => {
            return Err(LogicError::invalid(format!(
                "unknown clip type \"{}\"",
                other
            )))
        }
    }
    Ok(layer)
}

fn fitted_size_scaled(width: u32, height: u32, scale: f64) -> (u32, u32) {
    (
        ((width as f64 * scale).round() as u32).max(1),
        ((height as f64 * scale).round() as u32).max(1),
    )
}

fn apply_opacity(img: &mut Image, opacity: f64) {
    if opacity >= 1.0 {
        return;
    }
    for px in img.pixels.chunks_exact_mut(4) {
        px[3] = (px[3] as f64 * opacity).round() as u8;
    }
}

fn blit_layer(dst: &mut Image, src: &Image, x: i32, y: i32, rotate: f64, width: u32, height: u32) {
    if rotate.abs() < 0.0001 {
        media::blit(dst, src, x, y, src.width, src.height, 1.0);
        return;
    }
    // Rotate around the source centre into a canvas-sized layer, then blit.
    let rotated = rotate_image(src, rotate);
    let ox = x + src.width as i32 / 2 - width as i32 / 2;
    let oy = y + src.height as i32 / 2 - height as i32 / 2;
    media::blit(dst, &rotated, ox, oy, rotated.width, rotated.height, 1.0);
}

fn rotate_image(src: &Image, degrees: f64) -> Image {
    let w = src.width;
    let h = src.height;
    let mut out = Image::new(w, h);
    let rad = degrees.to_radians();
    let (sin, cos) = rad.sin_cos();
    let cx = w as f64 / 2.0;
    let cy = h as f64 / 2.0;
    for y in 0..h {
        for x in 0..w {
            let dx = x as f64 + 0.5 - cx;
            let dy = y as f64 + 0.5 - cy;
            // Inverse rotation (screen y grows down).
            let sx = cos * dx - sin * dy + cx - 0.5;
            let sy = sin * dx + cos * dy + cy - 0.5;
            if sx >= -0.5 && sy >= -0.5 && sx < w as f64 - 0.5 && sy < h as f64 - 0.5 {
                let px = bilinear(src, sx, sy);
                let at = ((y * w + x) * 4) as usize;
                out.pixels[at..at + 4].copy_from_slice(&px);
            }
        }
    }
    out
}

fn bilinear(src: &Image, fx: f64, fy: f64) -> [u8; 4] {
    media::sample_bilinear(src, fx, fy)
}

fn position(
    tr: Option<&Json>,
    width: u32,
    height: u32,
    w: u32,
    h: u32,
    local: f64,
) -> (i32, i32) {
    let centered_x = (width as i32 - w as i32) / 2;
    let centered_y = (height as i32 - h as i32) / 2;
    let x = transform_position(tr, "x", local)
        .map(|v| resolve_position(v, width, w))
        .unwrap_or(centered_x);
    let y = transform_position(tr, "y", local)
        .map(|v| resolve_position(v, height, h))
        .unwrap_or(centered_y);
    (x, y)
}

fn resolve_position(v: PositionValue, canvas: u32, size: u32) -> i32 {
    match v {
        PositionValue::Px(px) => px.round() as i32,
        PositionValue::Frac(f) => ((canvas as f64 - size as f64) * f).round() as i32,
        PositionValue::Edge(edge, frac) => {
            let base = match edge {
                Edge::Start => 0.0,
                Edge::End => canvas as f64 - size as f64,
            };
            // A percentage after an edge shifts from it.
            (base + frac * canvas as f64).round() as i32
        }
    }
}

#[derive(Clone, Copy)]
enum PositionValue {
    Px(f64),
    Frac(f64),
    Edge(Edge, f64),
}
#[derive(Clone, Copy)]
enum Edge {
    Start,
    End,
}

fn parse_position(s: &str) -> Option<PositionValue> {
    let t = s.trim();
    if let Some(p) = t.strip_suffix('%') {
        let f: f64 = p.parse().ok()?;
        return Some(PositionValue::Frac(f / 100.0));
    }
    if let Ok(px) = t.parse::<f64>() {
        return Some(PositionValue::Px(px));
    }
    let named = match t {
        "left" | "top" => PositionValue::Edge(Edge::Start, 0.0),
        "center" => PositionValue::Frac(0.5),
        "right" | "bottom" => PositionValue::Edge(Edge::End, 0.0),
        _ => return None,
    };
    Some(named)
}

fn transform_position(tr: Option<&Json>, axis: &str, local: f64) -> Option<PositionValue> {
    let tr = tr?;
    if let Some(v) = keyframe_value(tr, axis, local) {
        return match v {
            Json::Num(n) => Some(PositionValue::Px(n)),
            Json::Int(i) => Some(PositionValue::Px(i as f64)),
            Json::Str(s) => parse_position(&s),
            _ => None,
        };
    }
    match tr.get(axis) {
        Some(Json::Num(n)) => Some(PositionValue::Px(*n)),
        Some(Json::Int(i)) => Some(PositionValue::Px(*i as f64)),
        Some(Json::Str(s)) => parse_position(s),
        _ => None,
    }
}

fn transform_number(tr: Option<&Json>, key: &str, local: f64) -> Option<f64> {
    let tr = tr?;
    if let Some(v) = keyframe_value(tr, key, local) {
        return match v {
            Json::Num(n) => Some(n),
            Json::Int(i) => Some(i as f64),
            Json::Str(s) => s
                .trim_end_matches('%')
                .parse::<f64>()
                .ok()
                .map(|n| if s.ends_with('%') { n / 100.0 } else { n }),
            _ => None,
        };
    }
    match tr.get(key) {
        Some(Json::Num(n)) => Some(*n),
        Some(Json::Int(i)) => Some(*i as f64),
        Some(Json::Str(s)) => s.trim_end_matches('%').parse::<f64>().ok().map(|n| {
            if s.ends_with('%') {
                n / 100.0
            } else {
                n
            }
        }),
        _ => None,
    }
}

/// Linear interpolation over a clip-local keyframe list, clamped at the ends.
fn keyframe_value(tr: &Json, key: &str, local: f64) -> Option<Json> {
    let points = tr.get("keyframes")?.get(key)?.as_arr()?;
    let easing = tr
        .get("easing")
        .and_then(|e| e.get(key))
        .and_then(|v| v.as_str())
        .unwrap_or("linear");
    if points.is_empty() {
        return None;
    }
    // One linear pass, no allocation or sort: find the enclosing pair.
    let mut first: Option<(f64, &Json)> = None;
    let mut last: Option<(f64, &Json)> = None;
    let mut lo: Option<(f64, &Json)> = None;
    let mut hi: Option<(f64, &Json)> = None;
    for p in points {
        let Some(t) = p.get("t").and_then(|v| v.as_f64()) else {
            continue;
        };
        let Some(v) = p.get("v") else { continue };
        if first.map_or(true, |(ft, _)| t < ft) {
            first = Some((t, v));
        }
        if last.map_or(true, |(lt, _)| t > lt) {
            last = Some((t, v));
        }
        if t <= local && lo.map_or(true, |(lt, _)| t > lt) {
            lo = Some((t, v));
        }
        if t >= local && hi.map_or(true, |(ht, _)| t < ht) {
            hi = Some((t, v));
        }
    }
    let (first_t, first_v) = first?;
    let (last_t, last_v) = last?;
    if local <= first_t {
        return Some(first_v.clone());
    }
    if local >= last_t {
        return Some(last_v.clone());
    }
    let (t0, v0) = lo?;
    let (t1, v1) = hi?;
    if t1 <= t0 {
        return Some(v1.clone());
    }
    let mut f = (local - t0) / (t1 - t0);
    match easing {
        "hold" => f = 0.0,
        "smooth" => f = f * f * (3.0 - 2.0 * f),
        _ => {}
    }
    match (v0, v1) {
        (Json::Str(a), Json::Str(b)) => {
            let na = a.trim_end_matches('%').parse::<f64>().ok()?;
            let nb = b.trim_end_matches('%').parse::<f64>().ok()?;
            let v = na + (nb - na) * f;
            if a.ends_with('%') || b.ends_with('%') {
                Some(Json::Str(format!("{}%", v)))
            } else {
                Some(Json::num(v))
            }
        }
        _ => {
            let na = v0.as_f64()?;
            let nb = v1.as_f64()?;
            Some(Json::num(na + (nb - na) * f))
        }
    }
}

/// Stable fingerprint of everything that changes composited pixels. The frame
/// cache must never serve frames from a different timeline, range or fit.
fn cache_fingerprint(
    project: &Project,
    opts: &RenderOptions,
    width: u32,
    height: u32,
    fps: f64,
    from: f64,
) -> String {
    let mut probe = Json::obj();
    probe.set(
        "timeline",
        project
            .data
            .get("timeline")
            .cloned()
            .unwrap_or(Json::Null),
    );
    if let Some(transitions) = project.data.get("transitions") {
        probe.set("transitions", transitions.clone());
    }
    probe.set(
        "background",
        project
            .data
            .get("background")
            .cloned()
            .unwrap_or(Json::Null),
    );
    probe.set("width", Json::Int(width as i64));
    probe.set("height", Json::Int(height as i64));
    probe.set("fps", Json::num(fps));
    probe.set("from", Json::num(from));
    probe.set("fit", Json::str(format!("{:?}", opts.fit).to_ascii_lowercase()));
    let text = probe.stringify();
    // FNV-1a 64: stable across runs and platforms.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:016x}", hash)
}

/// Render frames to PNG cache first; intact files from a killed run are reused.
fn prepare_frames(
    project: &Project,
    sched: &Schedule,
    opts: &RenderOptions,
    width: u32,
    height: u32,
    fps: f64,
    from: f64,
    frames: u32,
    progress: bool,
    workers: usize,
) -> Result<Vec<PathBuf>> {
    let key = format!(
        "{}-{}x{}-{}-{}",
        Path::new(&opts.out)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("out")
            .replace(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_', "_"),
        width,
        height,
        (fps * 1000.0).round() as i64,
        cache_fingerprint(project, opts, width, height, fps, from)
    );
    let dir = project.dir.join(crate::project::STATE_DIR).join("frames").join(key);
    fs::create_dir_all(&dir).map_err(|e| LogicError::io(format!("cache dir: {}", e)))?;
    render_frames(
        project,
        sched,
        opts,
        width,
        height,
        fps,
        from,
        frames,
        progress,
        workers,
        true,
        |i| dir.join(format!("{:06}.png", i + 1)),
    )
}

fn prepare_jpeg_frames(
    project: &Project,
    sched: &Schedule,
    opts: &RenderOptions,
    width: u32,
    height: u32,
    fps: f64,
    from: f64,
    frames: u32,
    progress: bool,
    workers: usize,
) -> Result<Vec<PathBuf>> {
    let key = format!(
        "{}-{}x{}-{}-{}-mjpeg",
        Path::new(&opts.out)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("out")
            .replace(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_', "_"),
        width,
        height,
        (fps * 1000.0).round() as i64,
        cache_fingerprint(project, opts, width, height, fps, from)
    );
    let dir = project.dir.join(crate::project::STATE_DIR).join("frames").join(key);
    fs::create_dir_all(&dir).map_err(|e| LogicError::io(format!("cache dir: {}", e)))?;
    render_encoded_frames(
        project,
        sched,
        opts,
        width,
        height,
        fps,
        from,
        frames,
        progress,
        workers,
        true,
        |i| dir.join(format!("{:06}.jpg", i + 1)),
        jpeg_intact,
        |img| media::jpeg_encode::encode(img, 85),
    )
}

/// Preload every still referenced by an image clip once; workers share the
/// decoded pixels through `Arc` instead of decoding per worker.
fn preload_images(project: &Project) -> Result<HashMap<String, Arc<Image>>> {
    let mut out = HashMap::new();
    for clip in project.timeline() {
        if clip.get("type").and_then(|v| v.as_str()) != Some("image") {
            continue;
        }
        let Some(src) = clip.get("src").and_then(|v| v.as_str()) else {
            continue;
        };
        if src.is_empty() {
            continue;
        }
        let key = project.resolve(src).to_string_lossy().to_string();
        if out.contains_key(&key) {
            continue;
        }
        let img = media::load(&key)?;
        out.insert(key, Arc::new(img));
    }
    Ok(out)
}

/// Render `frames` into `dest(i)` with up to `workers` threads. Frames are
/// independent so output is deterministic; existing intact files are reused.
#[allow(clippy::too_many_arguments)]
fn render_frames<F>(
    project: &Project,
    sched: &Schedule,
    opts: &RenderOptions,
    width: u32,
    height: u32,
    fps: f64,
    from: f64,
    frames: u32,
    progress: bool,
    workers: usize,
    reuse: bool,
    dest: F,
) -> Result<Vec<PathBuf>>
where
    F: Fn(u32) -> PathBuf + Sync,
{
    render_encoded_frames(
        project, sched, opts, width, height, fps, from, frames, progress, workers, reuse, dest,
        frame_intact,
        png::encode,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_encoded_frames<F, I, E>(
    project: &Project,
    sched: &Schedule,
    opts: &RenderOptions,
    width: u32,
    height: u32,
    fps: f64,
    from: f64,
    frames: u32,
    progress: bool,
    workers: usize,
    reuse: bool,
    dest: F,
    intact: I,
    encode: E,
) -> Result<Vec<PathBuf>>
where
    F: Fn(u32) -> PathBuf + Sync,
    I: Fn(&Path) -> bool + Sync,
    E: Fn(&Image) -> Result<Vec<u8>> + Sync,
{
    let paths: Vec<PathBuf> = (0..frames).map(|i| dest(i)).collect();
    let total = frames as usize;
    if total == 0 {
        return Ok(paths);
    }
    let shared = Arc::new(preload_images(project)?);
    let done = AtomicU64::new(0);
    let first_error: Mutex<Option<LogicError>> = Mutex::new(None);
    let workers = workers.max(1).min(total);
    let chunk = total.div_ceil(workers);
    std::thread::scope(|scope| {
        for w in 0..workers {
            let lo = w * chunk;
            let hi = ((w + 1) * chunk).min(total);
            if lo >= hi {
                continue;
            }
            let shared = Arc::clone(&shared);
            let paths = &paths;
            let done = &done;
            let first_error = &first_error;
            let intact = &intact;
            let encode = &encode;
            scope.spawn(move || {
                let mut cache = Cache::with_images((*shared).clone());
                for i in lo..hi {
                    let path = &paths[i];
                    // The cache key already encodes the timeline/range/fit, so
                    // intact frames are valid even with --force or on resume.
                    let ok = if reuse && intact(path) {
                        true
                    } else {
                        let result = (|| -> Result<()> {
                            let t = from + i as f64 / fps;
                            let frame = composite_frame(
                                project, sched, t, width, height, opts.fit, &mut cache,
                            )?;
                            let data = encode(&frame)?;
                            write_atomic(path, &data)
                        })();
                        match result {
                            Ok(()) => true,
                            Err(e) => {
                                if let Ok(mut slot) = first_error.lock() {
                                    if slot.is_none() {
                                        *slot = Some(e);
                                    }
                                }
                                false
                            }
                        }
                    };
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    progress_tick(progress, n, frames as u64);
                    if !ok {
                        return;
                    }
                }
            });
        }
    });
    if let Ok(slot) = first_error.into_inner() {
        if let Some(e) = slot {
            return Err(e);
        }
    }
    Ok(paths)
}

fn clear_cache(paths: &[PathBuf]) {
    if let Some(first) = paths.first() {
        if let Some(dir) = first.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn render_wav(project: &Project, opts: &RenderOptions, from: f64, to: f64) -> Result<(u64, String)> {
    let audio = crate::audio::mix_range(project, crate::audio::DEFAULT_RATE, 2, from, to)?;
    let data = crate::media::wav::encode(&audio);
    let out = project.resolve(&opts.out);
    write_atomic(&out, &data)?;
    Ok((audio.frames() as u64, "wav".to_string()))
}

/// Upper bound on frames from one render. A sane 2 h at 120 fps is 864k; this
/// keeps a corrupt duration/fps from building a multi-billion-entry path vector.
const MAX_FRAMES: f64 = 10_000_000.0;

fn frame_count(from: f64, to: f64, fps: f64) -> u32 {
    let n = ((to - from) * fps).ceil().max(1.0);
    n.min(MAX_FRAMES) as u32
}

fn render_apng(
    project: &Project,
    sched: &Schedule,
    opts: &RenderOptions,
    width: u32,
    height: u32,
    fps: f64,
    from: f64,
    to: f64,
    progress: bool,
    workers: usize,
) -> Result<(u64, String)> {
    let frames = frame_count(from, to, fps);
    let out = project.resolve(&opts.out);
    let paths = prepare_frames(
        project, sched, opts, width, height, fps, from, frames, progress, workers,
    )?;
    let tmp = temp_sibling(&out);
    let file = File::create(&tmp).map_err(|e| LogicError::io(format!("cannot create output: {}", e)))?;
    let mut writer = ApngAnimation::new(BufWriter::new(file), width, height, fps, frames)?;
    for p in &paths {
        let img = png::decode(&fs::read(p).map_err(|e| LogicError::io(format!("cache read: {}", e)))?)?;
        writer.add_frame(&img)?;
    }
    let mut buffered = writer.finish()?;
    buffered
        .flush()
        .map_err(|e| LogicError::io(format!("apng flush: {}", e)))?;
    drop(buffered);
    commit_output(&tmp, &out)?;
    clear_cache(&paths);
    Ok((frames as u64, "apng".to_string()))
}

fn render_avi(
    project: &Project,
    sched: &Schedule,
    opts: &RenderOptions,
    width: u32,
    height: u32,
    fps: f64,
    from: f64,
    to: f64,
    progress: bool,
    workers: usize,
) -> Result<(u64, String)> {
    let frames = frame_count(from, to, fps);
    let out = project.resolve(&opts.out);
    let audio = avi_audio(project, from, to, fps, frames)?;
    if opts.mjpeg {
        // Encode JPEGs in parallel; the writer only concatenates them.
        let paths = prepare_jpeg_frames(
            project, sched, opts, width, height, fps, from, frames, progress, workers,
        )?;
        let tmp = temp_sibling(&out);
        let file =
            File::create(&tmp).map_err(|e| LogicError::io(format!("cannot create output: {}", e)))?;
        let mut writer = MjpegAviWriter::new_with_audio(
            BufWriter::new(file),
            width,
            height,
            fps,
            frames,
            audio,
        )?;
        for p in &paths {
            let jpeg =
                fs::read(p).map_err(|e| LogicError::io(format!("cache read: {}", e)))?;
            writer.add_frame(&jpeg)?;
        }
        let mut buffered = writer.finish()?;
        buffered
            .flush()
            .map_err(|e| LogicError::io(format!("avi flush: {}", e)))?;
        drop(buffered);
        commit_output(&tmp, &out)?;
        clear_cache(&paths);
        return Ok((frames as u64, "avi".to_string()));
    }
    let paths = prepare_frames(
        project, sched, opts, width, height, fps, from, frames, progress, workers,
    )?;
    let tmp = temp_sibling(&out);
    let file =
        File::create(&tmp).map_err(|e| LogicError::io(format!("cannot create output: {}", e)))?;
    let mut writer =
        AviWriter::new_with_audio(BufWriter::new(file), width, height, fps, frames, audio)?;
    for p in &paths {
        let img = png::decode(&fs::read(p).map_err(|e| LogicError::io(format!("cache read: {}", e)))?)?;
        writer.add_frame(&img)?;
    }
    let mut buffered = writer.finish()?;
    buffered
        .flush()
        .map_err(|e| LogicError::io(format!("avi flush: {}", e)))?;
    drop(buffered);
    commit_output(&tmp, &out)?;
    clear_cache(&paths);
    Ok((frames as u64, "avi".to_string()))
}

fn render_gif(
    project: &Project,
    sched: &Schedule,
    opts: &RenderOptions,
    width: u32,
    height: u32,
    fps: f64,
    from: f64,
    to: f64,
    progress: bool,
    workers: usize,
) -> Result<(u64, String)> {
    let frames = frame_count(from, to, fps);
    let out = project.resolve(&opts.out);
    let paths = prepare_frames(
        project, sched, opts, width, height, fps, from, frames, progress, workers,
    )?;
    // Quantize + LZW is per frame, so run it across workers and keep only the
    // header/trailer and concatenation in the main thread. This avoids holding
    // every decoded frame in memory.
    let delay = media::gif::delay_for(fps);
    let parts: Vec<PathBuf> = paths.iter().map(|p| p.with_extension("gifpart")).collect();
    let total = parts.len();
    let done = AtomicU64::new(0);
    let first_error: Mutex<Option<LogicError>> = Mutex::new(None);
    let workers = workers.max(1).min(total.max(1));
    let chunk = total.div_ceil(workers);
    std::thread::scope(|scope| {
        for w in 0..workers {
            let lo = w * chunk;
            let hi = ((w + 1) * chunk).min(total);
            if lo >= hi {
                continue;
            }
            let paths = &paths;
            let parts = &parts;
            let done = &done;
            let first_error = &first_error;
            scope.spawn(move || {
                for i in lo..hi {
                    let result = (|| -> Result<()> {
                        let bytes = fs::read(&paths[i])
                            .map_err(|e| LogicError::io(format!("cache read: {}", e)))?;
                        let img = png::decode(&bytes)?;
                        let block = media::gif::encode_frame(&img, delay)?;
                        write_atomic(&parts[i], &block)
                    })();
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    progress_tick(progress, n, total as u64);
                    if let Err(e) = result {
                        if let Ok(mut slot) = first_error.lock() {
                            if slot.is_none() {
                                *slot = Some(e);
                            }
                        }
                        return;
                    }
                }
            });
        }
    });
    if let Ok(slot) = first_error.into_inner() {
        if let Some(e) = slot {
            return Err(e);
        }
    }
    let tmp = temp_sibling(&out);
    let mut file = BufWriter::new(
        File::create(&tmp).map_err(|e| LogicError::io(format!("cannot create output: {}", e)))?,
    );
    file.write_all(&media::gif::encode_header(width, height, true)?)
        .map_err(|e| LogicError::io(format!("gif header: {}", e)))?;
    for part in &parts {
        let data =
            fs::read(part).map_err(|e| LogicError::io(format!("gif part read: {}", e)))?;
        file.write_all(&data)
            .map_err(|e| LogicError::io(format!("gif write: {}", e)))?;
    }
    file.write_all(&[media::gif::TRAILER])
        .map_err(|e| LogicError::io(format!("gif trailer: {}", e)))?;
    file.flush()
        .map_err(|e| LogicError::io(format!("gif flush: {}", e)))?;
    drop(file);
    commit_output(&tmp, &out)?;
    clear_cache(&paths);
    Ok((frames as u64, "gif".to_string()))
}

/// Mix overlays and trim/pad them to exactly the video duration.
fn avi_audio(
    project: &Project,
    from: f64,
    to: f64,
    fps: f64,
    video_frames: u32,
) -> Result<Option<crate::media::wav::Audio>> {
    if crate::audio::overlays(project).is_empty() {
        return Ok(None);
    }
    let rate = crate::audio::DEFAULT_RATE;
    let mixed = crate::audio::mix_range(project, rate, 2, from, to)?;
    let want_frames = ((video_frames as f64 / fps) * rate as f64).round() as usize;
    let mut samples = Vec::with_capacity(want_frames * 2);
    for i in 0..want_frames {
        for c in 0..2 {
            samples.push(if i < mixed.frames() {
                mixed.sample(i, c)
            } else {
                0.0
            });
        }
    }
    Ok(Some(crate::media::wav::Audio {
        sample_rate: rate,
        channels: 2,
        samples,
    }))
}

fn render_sequence(
    project: &Project,
    sched: &Schedule,
    opts: &RenderOptions,
    width: u32,
    height: u32,
    fps: f64,
    from: f64,
    to: f64,
    progress: bool,
    workers: usize,
) -> Result<(u64, String)> {
    let frames = frame_count(from, to, fps);
    let pattern = if frame_token(&opts.out).is_some() {
        project.resolve(&opts.out)
    } else {
        project.resolve(&opts.out).join("%06d.png")
    };
    let dir = pattern.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| project.dir.clone());
    fs::create_dir_all(&dir).map_err(|e| LogicError::io(format!("cannot create frames dir: {}", e)))?;
    let fingerprint = cache_fingerprint(project, opts, width, height, fps, from);
    let stamp = sequence_stamp(&dir, opts);
    let same = fs::read_to_string(&stamp)
        .ok()
        .and_then(|text| crate::json::parse(&text).ok())
        .and_then(|data| {
            data.get("fingerprint")
                .and_then(|v| v.as_str())
                .map(|v| v == fingerprint)
        })
        .unwrap_or(false);
    // Record the fingerprint first: a crash mid-render still lets the next run
    // resume the same timeline, while a changed timeline forces a rewrite.
    let mut record = Json::obj();
    record.set("fingerprint", Json::str(fingerprint));
    write_atomic(&stamp, record.stringify().as_bytes())?;
    let paths = render_frames(
        project, sched, opts, width, height, fps, from, frames, progress, workers, same,
        |i| frame_path(&pattern, i + 1),
    )?;
    Ok((paths.len() as u64, "sequence".to_string()))
}

/// A short, filesystem-safe tag for a sequence target (used by the stamp file).
fn sequence_tag(out: &str) -> String {
    let stem = Path::new(out)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("frames");
    let mut tag: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if tag.is_empty() {
        tag.push_str("frames");
    }
    tag
}

/// Sidecar recording which render produced a frame directory. When the
/// fingerprint changes (different timeline, range or fit) old intact frames
/// must not be adopted as if they belonged to this render.
fn sequence_stamp(dir: &Path, opts: &RenderOptions) -> PathBuf {
    dir.join(format!(".logic-edit-{}-render.json", sequence_tag(&opts.out)))
}

/// Find a printf-style frame token (`%d`, `%06d`, `%03d`, ...) in `text`.
/// Returns `(byte_start, byte_end, width)`; width 0 means the default 6 digits.
fn frame_token(text: &str) -> Option<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let mut j = i + 1;
            let mut width = 0usize;
            let mut digits = false;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                digits = true;
                width = width.saturating_mul(10).saturating_add((bytes[j] - b'0') as usize);
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'd' {
                return Some((i, j + 1, if digits { width } else { 0 }));
            }
        }
        i += 1;
    }
    None
}

fn frame_path(pattern: &Path, n: u32) -> PathBuf {
    let text = pattern.to_string_lossy();
    match frame_token(&text) {
        Some((start, end, width)) => {
            let number = if width == 0 {
                format!("{:06}", n)
            } else {
                format!("{:0width$}", n, width = width)
            };
            PathBuf::from(format!("{}{}{}", &text[..start], number, &text[end..]))
        }
        None => pattern.to_path_buf(),
    }
}

fn frame_intact(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return false;
    };
    if len < 8 + 12 {
        return false;
    }
    let mut head = [0u8; 8];
    if f.read_exact(&mut head).is_err() || &head != b"\x89PNG\r\n\x1a\n" {
        return false;
    }
    // A PNG written before a crash has no trailing IEND chunk.
    if f.seek(SeekFrom::End(-12)).is_err() {
        return false;
    }
    let mut tail = [0u8; 12];
    f.read_exact(&mut tail).is_ok() && &tail[4..8] == b"IEND"
}

fn jpeg_intact(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return false;
    };
    if len < 4 {
        return false;
    }
    let mut head = [0u8; 2];
    if f.read_exact(&mut head).is_err() || head != [0xFF, 0xD8] {
        return false;
    }
    if f.seek(SeekFrom::End(-2)).is_err() {
        return false;
    }
    let mut tail = [0u8; 2];
    f.read_exact(&mut tail).is_ok() && tail == [0xFF, 0xD9]
}

fn progress_tick(enabled: bool, done: u64, total: u64) {
    if !enabled {
        return;
    }
    let pct = done * 100 / total.max(1);
    let prev = (done.saturating_sub(1)) * 100 / total.max(1);
    if pct != prev || done == total {
        eprintln!("render {}% ({}/{})", pct, done, total);
    }
}

/// Temp path next to `out`, so a failed streaming encode never truncates an
/// existing good output. The name is deterministic, so a crashed run's orphan
/// temp is replaced by the next attempt.
fn temp_sibling(out: &Path) -> PathBuf {
    let mut name = out.file_name().map(|s| s.to_os_string()).unwrap_or_default();
    name.push(".tmp");
    out.with_file_name(name)
}

fn commit_output(tmp: &Path, out: &Path) -> Result<()> {
    fs::rename(tmp, out).map_err(|e| LogicError::io(format!("cannot commit output: {}", e)))
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("out")
    ));
    fs::write(&tmp, data).map_err(|e| LogicError::io(format!("cannot write frame: {}", e)))?;
    fs::rename(&tmp, path).map_err(|e| LogicError::io(format!("cannot commit frame: {}", e)))
}

/// Parse `--range a:b` with time syntax on both sides.
pub fn parse_range(s: &str) -> Result<(f64, f64)> {
    let (a, b) = s
        .split_once(':')
        .ok_or_else(|| LogicError::usage("--range needs start:end"))?;
    let from = parse_time(a)?;
    let to = parse_time(b)?;
    if to <= from {
        return Err(LogicError::invalid("--range end must be after start"));
    }
    Ok((from, to))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::make_clip;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn tempdir() -> PathBuf {
        let n = N.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "le-render-{}-{}-{}",
            std::process::id(),
            n,
            crate::util::short_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn plan() -> LimitPlan {
        LimitPlan {
            cpus: vec![0],
            workers: 1,
            threads_per_worker: 1,
            mem_limit: 256 * 1024 * 1024,
            mem_per_worker: 256 * 1024 * 1024,
            mem_enforced: false,
            nice: 10,
            gpu: "off".into(),
            cpu_time_secs: None,
        }
    }

    fn still_project(dir: &Path) -> Project {
        let mut p = Project::create(dir, Some("r"), Some(4.0), Some(4.0), Some(10.0)).unwrap();
        p.add_clip(make_clip(None, Some("color"), 1.0, "#ff0000").unwrap(), None)
            .unwrap();
        p.save().unwrap();
        p
    }

    #[test]
    fn renders_single_frame_png() {
        let dir = tempdir();
        let p = still_project(&dir);
        let mut opts = RenderOptions::from_flags("frame.png");
        opts.time = 0.5;
        let report = render(&p, &opts, &plan(), false).unwrap();
        assert_eq!(report.frames, 1);
        let img = png::decode(&fs::read(dir.join("frame.png")).unwrap()).unwrap();
        assert_eq!(img.width, 4);
        assert_eq!(img.pixel(0, 0), [255, 0, 0, 255]);
        let jobs = Journal::new(&dir.join(".logic-edit")).list();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].get("status").unwrap().as_str(), Some("done"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn renders_apng_and_avi() {
        let dir = tempdir();
        let p = still_project(&dir);
        let mut opts = RenderOptions::from_flags("clip.apng");
        opts.to = 1.0;
        let r = render(&p, &opts, &plan(), false).unwrap();
        assert_eq!(r.frames, 10);
        let data = fs::read(dir.join("clip.apng")).unwrap();
        assert!(String::from_utf8_lossy(&data).contains("acTL"));

        let opts = RenderOptions::from_flags("clip.avi");
        let r = render(&p, &opts, &plan(), false).unwrap();
        assert_eq!(r.format, "avi");
        assert!(fs::metadata(dir.join("clip.avi")).unwrap().len() > 100);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn keyframe_easing_smooth_hold_linear() {
        let dir = tempdir();
        let mut p = Project::create(&dir, Some("r"), Some(4.0), Some(4.0), Some(10.0)).unwrap();
        let clip = p
            .add_clip(make_clip(None, Some("color"), 2.0, "#ff0000").unwrap(), None)
            .unwrap();
        let id = clip.get("id").and_then(|v| v.as_str()).unwrap().to_string();
        {
            let c = p.clip_mut(&id).unwrap();
            let mut keyframes = Json::obj();
            keyframes.set(
                "opacity",
                Json::Arr(vec![
                    {
                        let mut k = Json::obj();
                        k.set("t", Json::num(0.0));
                        k.set("v", Json::num(0.0));
                        k
                    },
                    {
                        let mut k = Json::obj();
                        k.set("t", Json::num(1.0));
                        k.set("v", Json::num(1.0));
                        k
                    },
                ]),
            );
            let mut tr = Json::obj();
            tr.set("keyframes", keyframes);
            let mut easing = Json::obj();
            easing.set("opacity", Json::str("smooth"));
            tr.set("easing", easing);
            c.set("transform", tr);
        }
        p.save().unwrap();

        let mut opts = RenderOptions::from_flags("smooth.png");
        opts.time = 0.25;
        render(&p, &opts, &plan(), false).unwrap();
        let smooth = png::decode(&fs::read(dir.join("smooth.png")).unwrap()).unwrap();
        assert_eq!(smooth.pixel(1, 1)[0], 40);

        {
            let c = p.clip_mut(&id).unwrap();
            c.get_mut("transform")
                .unwrap()
                .get_mut("easing")
                .unwrap()
                .set("opacity", Json::str("hold"));
        }
        let mut opts = RenderOptions::from_flags("hold.png");
        opts.time = 0.75;
        render(&p, &opts, &plan(), false).unwrap();
        let hold = png::decode(&fs::read(dir.join("hold.png")).unwrap()).unwrap();
        assert_eq!(hold.pixel(1, 1), [0, 0, 0, 255]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn renders_clip_grade() {
        let dir = tempdir();
        let mut p = Project::create(&dir, Some("r"), Some(4.0), Some(4.0), Some(10.0)).unwrap();
        let clip = p
            .add_clip(make_clip(None, Some("color"), 1.0, "#ff0000").unwrap(), None)
            .unwrap();
        let id = clip.get("id").and_then(|v| v.as_str()).unwrap();
        let mut grade = Json::obj();
        grade.set("saturation", Json::num(0.0));
        p.clip_mut(id).unwrap().set("grade", grade);
        p.save().unwrap();
        let mut opts = RenderOptions::from_flags("g.png");
        opts.time = 0.5;
        render(&p, &opts, &plan(), false).unwrap();
        let img = png::decode(&fs::read(dir.join("g.png")).unwrap()).unwrap();
        let px = img.pixel(1, 1);
        assert_eq!(px[0], px[1]);
        assert_eq!(px[1], px[2]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_non_finite_time_and_truncated_cache_frames() {
        let dir = tempdir();
        let p = still_project(&dir);
        let mut opts = RenderOptions::from_flags("nan.png");
        opts.time = f64::NAN;
        assert!(render(&p, &opts, &plan(), false).is_err());

        let good = dir.join("good.png");
        fs::write(&good, png::encode(&Image::filled(1, 1, [0, 0, 0, 255])).unwrap()).unwrap();
        assert!(frame_intact(&good));
        let bad = dir.join("bad.png");
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[0u8; 40]);
        fs::write(&bad, &bytes).unwrap();
        assert!(!frame_intact(&bad));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn renders_crossfade_between_colours() {
        let dir = tempdir();
        let mut p = Project::create(&dir, Some("r"), Some(4.0), Some(4.0), Some(10.0)).unwrap();
        let a = p
            .add_clip(make_clip(None, Some("color"), 1.0, "#ff0000").unwrap(), None)
            .unwrap();
        let _b = p
            .add_clip(make_clip(None, Some("color"), 1.0, "#0000ff").unwrap(), None)
            .unwrap();
        p.set_transition(
            a.get("id").and_then(|v| v.as_str()).unwrap(),
            "fade",
            0.5,
        )
        .unwrap();
        p.save().unwrap();
        assert_eq!(p.duration(), 1.5);

        let mut opts = RenderOptions::from_flags("mid.png");
        opts.time = 0.75;
        render(&p, &opts, &plan(), false).unwrap();
        let mid = png::decode(&fs::read(dir.join("mid.png")).unwrap()).unwrap();
        assert_eq!(mid.pixel(2, 2), [128, 0, 128, 255]);

        let opts = RenderOptions::from_flags("clip.avi");
        let r = render(&p, &opts, &plan(), false).unwrap();
        assert_eq!(r.frames, 15);
        assert!(dir.join("clip.avi").exists());

        p.save().unwrap();
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn renders_mjpeg_avi() {
        let dir = tempdir();
        let p = still_project(&dir);
        let mut opts = RenderOptions::from_flags("clip-mjpeg.avi");
        opts.mjpeg = true;
        opts.to = 0.3;
        let r = render(&p, &opts, &plan(), false).unwrap();
        assert_eq!(r.frames, 3);
        let data = fs::read(dir.join("clip-mjpeg.avi")).unwrap();
        assert!(String::from_utf8_lossy(&data).contains("MJPG"));
        let reader = crate::media::avi_reader::AviReader::parse(data).unwrap();
        let px = reader.frame(1).unwrap().pixel(2, 2);
        assert!(px[0] > 240 && px[1] < 15 && px[2] < 15, "got {px:?}");

        let mut bad = RenderOptions::from_flags("clip.png");
        bad.mjpeg = true;
        assert!(render(&p, &bad, &plan(), true).is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn avi_carries_audio_when_overlays_exist() {
        let dir = tempdir();
        let mut p = still_project(&dir);
        let tone = crate::media::wav::Audio {
            sample_rate: 48000,
            channels: 2,
            samples: vec![0.1; 48000 * 2],
        };
        fs::write(dir.join("tone.wav"), crate::media::wav::encode(&tone)).unwrap();
        crate::audio::add_overlay(&mut p, "tone.wav", 0.0, 0.0, None, 1.0, 0.0, 2).unwrap();
        let opts = RenderOptions::from_flags("with-audio.avi");
        let r = render(&p, &opts, &plan(), false).unwrap();
        assert_eq!(r.frames, 10);
        let data = fs::read(dir.join("with-audio.avi")).unwrap();
        let text = String::from_utf8_lossy(&data);
        assert!(text.contains("auds"));
        assert!(text.contains("01wb"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn wav_render_honours_the_range() {
        let dir = tempdir();
        let mut p = still_project(&dir);
        let tone = crate::media::wav::Audio {
            sample_rate: 48000,
            channels: 2,
            samples: vec![0.2; 48000 * 2],
        };
        fs::write(dir.join("tone.wav"), crate::media::wav::encode(&tone)).unwrap();
        crate::audio::add_overlay(&mut p, "tone.wav", 0.0, 0.0, None, 1.0, 0.0, 2).unwrap();
        let mut opts = RenderOptions::from_flags("cut.wav");
        opts.from = 0.25;
        opts.to = 0.75;
        let r = render(&p, &opts, &plan(), false).unwrap();
        assert_eq!(r.format, "wav");
        assert_eq!(r.frames, 24000, "0.5 s at 48 kHz");
        let data = fs::read(dir.join("cut.wav")).unwrap();
        let back = crate::media::wav::decode(&data).unwrap();
        assert_eq!(back.frames(), 24000);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn printf_sequence_patterns_are_sequences() {
        let dir = tempdir();
        let p = still_project(&dir);
        let mut opts = RenderOptions::from_flags("shots/frame_%06d.png");
        opts.to = 0.3;
        let r = render(&p, &opts, &plan(), false).unwrap();
        assert_eq!(r.format, "sequence");
        assert!(dir.join("shots/frame_000001.png").exists());
        assert!(
            !dir.join("shots/frame_%06d.png").is_dir(),
            "pattern must not become a literal directory"
        );
        let mut narrow = RenderOptions::from_flags("shots/f%03d.png");
        narrow.to = 0.2;
        render(&p, &narrow, &plan(), false).unwrap();
        assert!(dir.join("shots/f001.png").exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sequence_resumes() {
        let dir = tempdir();
        let p = still_project(&dir);
        let opts = RenderOptions::from_flags("frames");
        let r = render(&p, &opts, &plan(), false).unwrap();
        assert_eq!(r.frames, 10);
        let first = dir.join("frames").join("000001.png");
        assert!(first.exists());
        let r2 = render(&p, &opts, &plan(), false).unwrap();
        assert_eq!(r2.frames, 10);
        assert!(png::decode(&fs::read(&first).unwrap()).is_ok());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn renders_gif_and_decodes_video_clips() {
        let dir = tempdir();
        let p = still_project(&dir);
        // Render a 2-frame AVI from coloured clips, then use it as a video clip.
        let opts = RenderOptions::from_flags("src.avi");
        let r = render(&p, &opts, &plan(), false).unwrap();
        assert_eq!(r.format, "avi");

        let mut gif_opts = RenderOptions::from_flags("anim.gif");
        gif_opts.to = 0.4;
        let g = render(&p, &gif_opts, &plan(), false).unwrap();
        assert_eq!(g.format, "gif");
        let data = fs::read(dir.join("anim.gif")).unwrap();
        assert_eq!(&data[..6], b"GIF89a");

        // Import both as moving-picture clips and render one frame.
        let mut vp = Project::create(&dir.join("v"), Some("v"), Some(4.0), Some(4.0), Some(10.0))
            .unwrap();
        fs::create_dir_all(dir.join("v")).unwrap();
        fs::copy(dir.join("src.avi"), dir.join("v/src.avi")).unwrap();
        fs::copy(dir.join("anim.gif"), dir.join("v/anim.gif")).unwrap();
        vp.add_clip(
            make_clip(Some("src.avi"), Some("video"), 0.4, "").unwrap(),
            None,
        )
        .unwrap();
        vp.add_clip(
            make_clip(Some("anim.gif"), Some("video"), 0.4, "").unwrap(),
            None,
        )
        .unwrap();
        vp.save().unwrap();
        let mut opts = RenderOptions::from_flags("frame.png");
        opts.time = 0.1;
        let r = render(&vp, &opts, &plan(), false).unwrap();
        assert_eq!(r.frames, 1);
        let img = png::decode(&fs::read(dir.join("v/frame.png")).unwrap()).unwrap();
        assert_eq!(img.pixel(0, 0), [255, 0, 0, 255]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn refuses_existing_output_and_mp4() {
        let dir = tempdir();
        let p = still_project(&dir);
        fs::write(dir.join("out.png"), b"x").unwrap();
        let opts = RenderOptions::from_flags("out.png");
        assert!(render(&p, &opts, &plan(), false).is_err());
        let opts = RenderOptions::from_flags("out.mp4");
        assert!(render(&p, &opts, &plan(), false).is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn transforms_position_and_opacity() {
        let dir = tempdir();
        let p = still_project(&dir);
        let mut clip = make_clip(None, Some("color"), 1.0, "#00ff00").unwrap();
        let mut tr = Json::obj();
        tr.set("x", Json::str("left"));
        tr.set("y", Json::str("top"));
        tr.set("scale", Json::num(0.5));
        tr.set("opacity", Json::num(0.5));
        clip.set("transform", tr);
        let mut data = p.data.clone();
        data.set("background", Json::str("#ff0000"));
        data.set("timeline", Json::Arr(vec![clip]));
        let p2 = Project {
            file: p.file.clone(),
            dir: p.dir.clone(),
            data,
        };
        let mut cache = Cache::new();
        let sched = schedule(&p2);
        let frame = composite_frame(&p2, &sched, 0.5, 4, 4, Fit::Contain, &mut cache).unwrap();
        let px = frame.pixel(0, 0);
        assert!(px[0].abs_diff(128) <= 1, "red blend: {:?}", px);
        assert!(px[1].abs_diff(128) <= 1, "green blend: {:?}", px);
        assert_eq!(frame.pixel(3, 3), [255, 0, 0, 255]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn keyframes_interpolate() {
        let mut tr = Json::obj();
        let mut kf = Vec::new();
        let mut a = Json::obj();
        a.set("t", Json::Int(0));
        a.set("v", Json::num(0.0));
        let mut b = Json::obj();
        b.set("t", Json::Int(1));
        b.set("v", Json::num(1.0));
        kf.push(a);
        kf.push(b);
        let mut keys = Json::obj();
        keys.set("opacity", Json::Arr(kf));
        tr.set("keyframes", keys);
        let mut clip = Json::obj();
        clip.set("transform", tr);
        assert_eq!(transform_number(clip.get("transform"), "opacity", 0.5), Some(0.5));
        assert_eq!(transform_number(clip.get("transform"), "opacity", -1.0), Some(0.0));
    }

    #[test]
    fn still_target_detection() {
        assert!(target_is_still("a.png").unwrap());
        assert!(target_is_still("a.jpg").unwrap());
        assert!(target_is_still("a.bmp").unwrap());
        assert!(!target_is_still("a.avi").unwrap());
        assert!(!target_is_still("a.gif").unwrap());
        assert!(!target_is_still("frames/%06d.png").unwrap());
        assert!(!target_is_still("a.wav").unwrap());
    }

    #[test]
    fn cache_fingerprint_follows_timeline_and_range() {
        let dir = tempdir();
        let mut p = still_project(&dir);
        let opts = RenderOptions::from_flags("a.avi");
        let a = cache_fingerprint(&p, &opts, 4, 4, 10.0, 0.0);
        let b = cache_fingerprint(&p, &opts, 4, 4, 10.0, 0.5);
        assert_ne!(a, b, "range must change the fingerprint");
        let id = p
            .timeline()
            .first()
            .and_then(|c| c.get("id"))
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        p.clip_mut(&id).unwrap().set("color", Json::str("#0000ff"));
        let c = cache_fingerprint(&p, &opts, 4, 4, 10.0, 0.0);
        assert_ne!(a, c, "timeline edits must change the fingerprint");
        let d = cache_fingerprint(&p, &opts, 4, 4, 10.0, 0.0);
        assert_eq!(c, d, "fingerprint must be stable");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sequence_rerender_does_not_adopt_frames_from_another_timeline() {
        let dir = tempdir();
        let mut p = still_project(&dir);
        let mut opts = RenderOptions::from_flags("frames");
        opts.to = 0.5;
        render(&p, &opts, &plan(), false).unwrap();
        let first = png::decode(&fs::read(dir.join("frames/000001.png")).unwrap()).unwrap();
        assert_eq!(first.pixel(1, 1), [255, 0, 0, 255]);

        let id = p
            .timeline()
            .first()
            .and_then(|c| c.get("id"))
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        p.clip_mut(&id).unwrap().set("color", Json::str("#0000ff"));
        p.save().unwrap();
        render(&p, &opts, &plan(), false).unwrap();
        let again = png::decode(&fs::read(dir.join("frames/000001.png")).unwrap()).unwrap();
        assert_eq!(again.pixel(1, 1), [0, 0, 255, 255]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn failed_frame_preparation_leaves_no_target_file() {
        let dir = tempdir();
        let mut p = Project::create(&dir, Some("r"), Some(4.0), Some(4.0), Some(10.0)).unwrap();
        let mut clip = make_clip(Some("missing.png"), Some("image"), 0.5, "x").unwrap();
        clip.set("src", Json::str("missing.png"));
        p.add_clip(clip, None).unwrap();
        let mut opts = RenderOptions::from_flags("clip.avi");
        opts.to = 0.5;
        assert!(render(&p, &opts, &plan(), false).is_err());
        assert!(!dir.join("clip.avi").exists(), "failed render left an empty file");
        fs::remove_dir_all(&dir).ok();
    }
}
