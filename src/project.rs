//! Project file model: load/save, validation, timeline edits, history, checkpoints.
//!
//! The on-disk schema is identical to the JS implementation (version 1), so
//! existing `project.json` files open unchanged.

use crate::json::{self, Json};
use crate::util::{iso_from_secs, iso_now, round, short_id, LogicError, Result};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const PROJECT_FILE: &str = "project.json";
pub const STATE_DIR: &str = ".logic-edit";
pub const VERSION: i64 = 1;

pub struct Project {
    pub file: PathBuf,
    pub dir: PathBuf,
    pub data: Json,
}

fn fs_err(what: &str, e: std::io::Error) -> LogicError {
    LogicError::io(format!("{}: {}", what, e))
}

pub fn find_project_file(start: &Path) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("LOGIC_EDIT_PROJECT") {
        let p = PathBuf::from(p);
        return if p.exists() { Some(p) } else { None };
    }
    let mut dir = if start.as_os_str().is_empty() {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        start.to_path_buf()
    };
    if dir.is_file() {
        dir.pop();
    }
    loop {
        let candidate = dir.join(PROJECT_FILE);
        if candidate.exists() {
            return Some(candidate);
        }
        if !dir.pop() {
            return None;
        }
    }
}

pub fn default_project(name: &str) -> Json {
    let now = iso_now();
    let mut p = Json::obj();
    p.set("version", Json::Int(VERSION));
    p.set("name", Json::str(name));
    p.set("width", Json::Int(1920));
    p.set("height", Json::Int(1080));
    p.set("fps", Json::Int(30));
    p.set("background", Json::str("#000000"));
    p.set("timeline", Json::Arr(Vec::new()));
    p.set("markers", Json::Arr(Vec::new()));
    p.set("created", Json::str(now.clone()));
    p.set("modified", Json::str(now));
    p
}

impl Project {
    pub fn load(file: &Path) -> Result<Project> {
        let raw = fs::read_to_string(file)
            .map_err(|e| LogicError::io(format!("cannot read project: {}", e)))?;
        let data = json::parse(&raw).map_err(|e| {
            LogicError::invalid(format!("project.json is not valid JSON: {}", e))
        })?;
        validate(&data)?;
        let dir = file
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        Ok(Project {
            file: file.to_path_buf(),
            dir,
            data,
        })
    }

    pub fn open(start: &Path) -> Result<Project> {
        match find_project_file(start) {
            Some(f) => Project::load(&f),
            None => Err(LogicError::not_found(
                "no project.json found here (run `logic-edit init` first)",
            )),
        }
    }

    pub fn create(dir: &Path, name: Option<&str>, width: Option<f64>, height: Option<f64>, fps: Option<f64>) -> Result<Project> {
        fs::create_dir_all(dir).map_err(|e| fs_err("cannot create project directory", e))?;
        let file = dir.join(PROJECT_FILE);
        if file.exists() {
            return Err(LogicError::conflict(format!(
                "a project already exists here: {}",
                file.display()
            )));
        }
        let base = name
            .map(|s| s.to_string())
            .or_else(|| dir.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| "untitled".to_string());
        let mut data = default_project(&base);
        if let Some(w) = width {
            data.set("width", Json::num(w));
        }
        if let Some(h) = height {
            data.set("height", Json::num(h));
        }
        if let Some(f) = fps {
            data.set("fps", Json::num(f));
        }
        let project = Project {
            file,
            dir: dir.to_path_buf(),
            data,
        };
        project.save()?;
        Ok(project)
    }

    pub fn save(&self) -> Result<()> {
        let mut data = self.data.clone();
        data.set("modified", Json::str(iso_now()));
        validate(&data)?;
        let body = data.pretty();
        let tmp = self.file.with_extension("json.tmp");
        fs::write(&tmp, &body).map_err(|e| fs_err("cannot write project", e))?;
        fs::rename(&tmp, &self.file).map_err(|e| fs_err("cannot commit project", e))?;
        let state = self.dir.join(STATE_DIR);
        if fs::create_dir_all(&state).is_ok() {
            let _ = fs::write(state.join("autosave.json"), &body);
        }
        Ok(())
    }

    /// Save even when the in-memory `modified` field must not change.
    fn write_snapshot(&self, path: &Path, data: &Json) -> Result<()> {
        fs::create_dir_all(path.parent().unwrap_or(&self.dir))
            .map_err(|e| fs_err("cannot create state directory", e))?;
        fs::write(path, data.pretty()).map_err(|e| fs_err("cannot write snapshot", e))
    }

    pub fn resolve(&self, p: &str) -> PathBuf {
        let path = Path::new(p);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.dir.join(path)
        }
    }

    #[allow(dead_code)]
    pub fn relativize(&self, p: &str) -> String {
        let abs = if Path::new(p).is_absolute() {
            PathBuf::from(p)
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(p)
        };
        let abs = normalize(&abs);
        let base = if self.dir.is_absolute() {
            self.dir.clone()
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(&self.dir)
        };
        let dir = normalize(&base);
        match abs.strip_prefix(&dir) {
            Ok(rel) if !rel.as_os_str().is_empty() => rel.to_string_lossy().to_string(),
            _ => abs.to_string_lossy().to_string(),
        }
    }

    // ---- timeline ----
    pub fn timeline(&self) -> &Vec<Json> {
        self.data
            .get("timeline")
            .and_then(|v| v.as_arr())
            .expect("validated timeline")
    }

    fn timeline_mut(&mut self) -> &mut Vec<Json> {
        self.data
            .get_mut("timeline")
            .and_then(|v| v.as_arr_mut())
            .expect("validated timeline")
    }

    pub fn width(&self) -> f64 {
        self.data.get("width").and_then(|v| v.as_f64()).unwrap_or(1920.0)
    }
    pub fn height(&self) -> f64 {
        self.data.get("height").and_then(|v| v.as_f64()).unwrap_or(1080.0)
    }
    pub fn fps(&self) -> f64 {
        self.data.get("fps").and_then(|v| v.as_f64()).unwrap_or(30.0)
    }
    pub fn name(&self) -> &str {
        self.data.get("name").and_then(|v| v.as_str()).unwrap_or("")
    }

    pub fn with_starts(&self) -> Vec<Json> {
        let overlaps = self.overlaps();
        let mut t = 0.0;
        let mut rows = Vec::new();
        for (index, clip) in self.timeline().iter().enumerate() {
            let mut row = clip.clone();
            row.set("index", Json::Int(index as i64));
            row.set("start", Json::num(round(t)));
            rows.push(row);
            t += clip_duration(clip) - overlaps[index];
        }
        rows
    }

    /// Overlap contributed by each clip's outgoing transition, indexed by clip.
    /// Computed in one pass so callers do not clone the transition list per clip.
    pub fn overlaps(&self) -> Vec<f64> {
        let clips = self.timeline();
        let mut out = vec![0.0; clips.len()];
        if clips.len() < 2 {
            return out;
        }
        let mut index: HashMap<&str, usize> = HashMap::new();
        for (i, c) in clips.iter().enumerate() {
            if let Some(id) = c.get("id").and_then(|v| v.as_str()) {
                index.insert(id, i);
            }
        }
        if let Some(list) = self.data.get("transitions").and_then(|v| v.as_arr()) {
            for tr in list {
                let Some(id) = tr.get("after").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(&i) = index.get(id) else { continue };
                let Some(next) = clips.get(i + 1) else { continue };
                let max = clip_duration(&clips[i]).min(clip_duration(next)) * 0.9;
                let d = tr.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
                out[i] = d.clamp(0.0, max);
            }
        }
        out
    }

    /// Transition records, in timeline order.
    pub fn transitions(&self) -> Vec<Json> {
        self.data
            .get("transitions")
            .and_then(|v| v.as_arr())
            .cloned()
            .unwrap_or_default()
    }

    /// Overlap in seconds created by the transition after `clip`.
    pub fn overlap_after(&self, clip: &Json) -> f64 {
        let id = clip.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if id.is_empty() {
            return 0.0;
        }
        let Some(i) = self
            .timeline()
            .iter()
            .position(|c| c.get("id").and_then(|v| v.as_str()) == Some(id))
        else {
            return 0.0;
        };
        let Some(next) = self.timeline().get(i + 1).cloned() else {
            return 0.0;
        };
        let d = self
            .transitions()
            .iter()
            .find(|tr| tr.get("after").and_then(|v| v.as_str()) == Some(id))
            .and_then(|tr| tr.get("duration"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let max = clip_duration(clip).min(clip_duration(&next)) * 0.9;
        d.clamp(0.0, max)
    }

    /// `(type, duration)` of the transition after `clip`, if one renders.
    pub fn transition_after(&self, clip: &Json) -> Option<(String, f64)> {
        let id = clip.get("id").and_then(|v| v.as_str())?;
        let tr = self
            .transitions()
            .into_iter()
            .find(|tr| tr.get("after").and_then(|v| v.as_str()) == Some(id))?;
        let kind = tr.get("type").and_then(|v| v.as_str()).unwrap_or("fade");
        let duration = self.overlap_after(clip);
        if duration <= 0.0 {
            return None;
        }
        Some((kind.to_string(), duration))
    }

    /// Replace the transition after `after`. Duration must fit inside 90% of
    /// the shorter adjacent clip; longer values are rejected.
    pub fn set_transition(&mut self, after: &str, kind: &str, duration: f64) -> Result<Json> {
        if !crate::transition::supported(kind) {
            return Err(LogicError::invalid(format!(
                "unknown transition \"{}\" (supported: {})",
                kind,
                crate::transition::TYPES.join(", ")
            )));
        }
        if !(duration > 0.0) || !duration.is_finite() {
            return Err(LogicError::invalid("transition duration must be > 0"));
        }
        let (i, clip) = self
            .find_clip(after)
            .map(|(i, c)| (i, c.clone()))
            .ok_or_else(|| LogicError::not_found(format!("no clip with id \"{}\"", after)))?;
        let next = self
            .timeline()
            .get(i + 1)
            .cloned()
            .ok_or_else(|| LogicError::invalid("a transition needs a following clip"))?;
        let max = clip_duration(&clip).min(clip_duration(&next)) * 0.9;
        if duration > max + 1e-9 {
            return Err(LogicError::invalid(format!(
                "transition is too long (max {}s between these clips)",
                round(max)
            )));
        }
        let mut entry = Json::obj();
        entry.set("after", Json::str(after));
        entry.set("type", Json::str(kind));
        entry.set("duration", Json::num(round(duration)));
        self.remove_transition(after);
        self.ensure_transitions().push(entry.clone());
        Ok(entry)
    }

    /// Drop the transition after `after`, returning whether one existed.
    pub fn remove_transition(&mut self, after: &str) -> bool {
        let Some(list) = self.transitions_mut() else {
            return false;
        };
        let before = list.len();
        list.retain(|tr| tr.get("after").and_then(|v| v.as_str()) != Some(after));
        list.len() != before
    }

    pub fn clear_transitions(&mut self) {
        self.data.set("transitions", Json::Arr(Vec::new()));
    }

    fn ensure_transitions(&mut self) -> &mut Vec<Json> {
        if self.data.get("transitions").and_then(|v| v.as_arr()).is_none() {
            self.data.set("transitions", Json::Arr(Vec::new()));
        }
        self.data
            .get_mut("transitions")
            .and_then(|v| v.as_arr_mut())
            .expect("transitions array was just created")
    }

    fn transitions_mut(&mut self) -> Option<&mut Vec<Json>> {
        if self.data.get("transitions").and_then(|v| v.as_arr()).is_none() {
            return None;
        }
        self.data.get_mut("transitions").and_then(|v| v.as_arr_mut())
    }

    pub fn duration(&self) -> f64 {
        let total: f64 = self
            .timeline()
            .iter()
            .map(clip_duration)
            .sum::<f64>()
            - self.overlaps().iter().sum::<f64>();
        round(total.max(0.0))
    }

    pub fn add_clip(&mut self, mut clip: Json, index: Option<usize>) -> Result<Json> {
        if clip.get("id").is_none() {
            clip.set("id", Json::str(short_id()));
        }
        if clip.get("type").is_none() {
            clip.set("type", Json::str("video"));
        }
        if clip.get("duration").is_none() {
            return Err(LogicError::invalid("clip.duration is required"));
        }
        validate_clip(&clip, self.timeline().len())?;
        let at = match index {
            Some(i) => i.min(self.timeline().len()),
            None => self.timeline().len(),
        };
        self.timeline_mut().insert(at, clip.clone());
        self.normalize_transitions();
        Ok(clip)
    }

    pub fn remove_clip(&mut self, id: &str) -> Result<Json> {
        let clips = self.timeline_mut();
        let Some(i) = clips
            .iter()
            .position(|c| c.get("id").and_then(|v| v.as_str()) == Some(id))
        else {
            return Err(LogicError::not_found(format!("no clip with id \"{}\"", id)));
        };
        let removed = clips.remove(i);
        if let Some(trs) = self.data.get_mut("transitions").and_then(|v| v.as_arr_mut()) {
            trs.retain(|tr| {
                tr.get("after").and_then(|v| v.as_str()) != Some(id)
                    && tr.get("before").and_then(|v| v.as_str()) != Some(id)
            });
        }
        self.normalize_transitions();
        Ok(removed)
    }

    pub fn move_clip(&mut self, id: &str, to: usize) -> Result<usize> {
        let clips = self.timeline_mut();
        let Some(from) = clips
            .iter()
            .position(|c| c.get("id").and_then(|v| v.as_str()) == Some(id))
        else {
            return Err(LogicError::not_found(format!("no clip with id \"{}\"", id)));
        };
        let clip = clips.remove(from);
        let at = to.min(clips.len());
        clips.insert(at, clip);
        self.normalize_transitions();
        Ok(at)
    }

    pub fn clip_mut(&mut self, id: &str) -> Result<&mut Json> {
        let at = self
            .timeline()
            .iter()
            .position(|c| c.get("id").and_then(|v| v.as_str()) == Some(id))
            .ok_or_else(|| LogicError::not_found(format!("no clip with id \"{}\"", id)))?;
        Ok(&mut self.timeline_mut()[at])
    }

    pub fn find_clip(&self, id: &str) -> Option<(usize, &Json)> {
        self.timeline()
            .iter()
            .enumerate()
            .find(|(_, c)| c.get("id").and_then(|v| v.as_str()) == Some(id))
    }

    /// Trim, keeping the source in-point aligned with the timeline cut.
    pub fn trim_clip(&mut self, id: &str, start: f64, end: Option<f64>) -> Result<()> {
        let (_, clip) = self
            .find_clip(id)
            .ok_or_else(|| LogicError::not_found(format!("no clip with id \"{}\"", id)))?;
        let duration = clip_duration(clip);
        let cur_in = clip.get("in").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if start < 0.0 {
            return Err(LogicError::invalid("trim start must be >= 0"));
        }
        let end = end.unwrap_or(duration);
        if end <= start {
            return Err(LogicError::invalid("trim end must be after start"));
        }
        if end > duration + 1e-9 {
            return Err(LogicError::invalid(format!(
                "trim end {} exceeds clip duration {}",
                end, duration
            )));
        }
        let new_dur = round(end - start);
        let speed = clip.get("speed").and_then(|v| v.as_f64()).unwrap_or(1.0);
        let new_in = round(cur_in + start * speed);
        let clip = self
            .timeline_mut()
            .iter_mut()
            .find(|c| c.get("id").and_then(|v| v.as_str()) == Some(id))
            .unwrap();
        clip.set("in", Json::num(new_in));
        clip.set("duration", Json::num(new_dur));
        // A shorter clip may no longer support its old outgoing transition.
        self.normalize_transitions();
        Ok(())
    }

    /// Split at a timeline offset measured from the clip's start.
    pub fn split_clip(&mut self, id: &str, at: f64) -> Result<(String, String)> {
        let (index, clip) = self
            .find_clip(id)
            .ok_or_else(|| LogicError::not_found(format!("no clip with id \"{}\"", id)))?;
        let duration = clip_duration(clip);
        if at <= 0.0 || at >= duration {
            return Err(LogicError::invalid(format!(
                "split point must be between 0 and {}",
                duration
            )));
        }
        let speed = clip.get("speed").and_then(|v| v.as_f64()).unwrap_or(1.0);
        let start_in = clip.get("in").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let mut left = clip.clone();
        let mut right = clip.clone();
        let left_id = short_id();
        let right_id = short_id();
        if let Some(tr) = clip.get("transform") {
            let (lt, rt) = Self::split_keyframes(tr, at);
            if lt.get("keyframes").is_some() || rt.get("keyframes").is_some() {
                left.set("transform", lt);
                right.set("transform", rt);
            }
        }
        left.set("id", Json::str(left_id.clone()));
        left.set("duration", Json::num(round(at)));
        right.set("id", Json::str(right_id.clone()));
        right.set("in", Json::num(round(start_in + at * speed)));
        right.set("duration", Json::num(round(duration - at)));
        let clips = self.timeline_mut();
        clips[index] = left;
        clips.insert(index + 1, right);
        // A transition that followed the original clip now follows the right half.
        if let Some(trs) = self.data.get_mut("transitions").and_then(|v| v.as_arr_mut()) {
            for tr in trs.iter_mut() {
                if tr.get("after").and_then(|v| v.as_str()) == Some(id) {
                    tr.set("after", Json::str(right_id.clone()));
                }
            }
        }
        self.normalize_transitions();
        Ok((left_id, right_id))
    }

    /// Drop transitions that no longer have a following clip, clamp durations
    /// to 90% of the (possibly changed) neighbours, and drop duplicates.
    fn normalize_transitions(&mut self) {
        let clips: Vec<(String, f64)> = self
            .timeline()
            .iter()
            .map(|c| {
                (
                    c.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    clip_duration(c),
                )
            })
            .collect();
        let index_of = |id: &str| clips.iter().position(|(cid, _)| cid == id);
        let Some(list) = self.data.get_mut("transitions").and_then(|v| v.as_arr_mut()) else {
            return;
        };
        if list.is_empty() {
            return;
        }
        let old = std::mem::take(list);
        let mut seen = HashSet::new();
        for mut tr in old {
            let after = tr
                .get("after")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let Some(i) = index_of(&after) else { continue };
            if i + 1 >= clips.len() || !seen.insert(after.clone()) {
                continue;
            }
            let max = clips[i].1.min(clips[i + 1].1) * 0.9;
            let d = tr.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if !(d > 0.0) || !d.is_finite() || max <= 0.0 {
                continue;
            }
            tr.set("duration", Json::num(round(d.min(max))));
            list.push(tr);
        }
    }

    /// Split clip-local keyframes at `at`, shifting the right half back to 0.
    fn split_keyframes(tr: &Json, at: f64) -> (Json, Json) {
        let mut left = tr.clone();
        let mut right = tr.clone();
        let Some(kf) = tr.get("keyframes").and_then(|v| v.as_obj()) else {
            return (left, right);
        };
        let mut left_kf = Json::obj();
        let mut right_kf = Json::obj();
        for (prop, arr) in kf {
            let Some(points) = arr.as_arr() else { continue };
            let mut pts: Vec<(f64, Json)> = points
                .iter()
                .filter_map(|p| {
                    let t = p.get("t").and_then(|v| v.as_f64())?;
                    let v = p.get("v")?.clone();
                    Some((t, v))
                })
                .collect();
            if pts.is_empty() {
                continue;
            }
            pts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            let easing = tr
                .get("easing")
                .and_then(|e| e.get(prop))
                .and_then(|v| v.as_str())
                .unwrap_or("linear");
            let mut l: Vec<Json> = Vec::new();
            let mut r: Vec<Json> = Vec::new();
            for (t, v) in &pts {
                if *t < at - 1e-9 {
                    l.push(keyframe_point(*t, v));
                } else if *t > at + 1e-9 {
                    r.push(keyframe_point(t - at, v));
                }
            }
            // Value exactly at the cut, so the animation stays continuous.
            let mut boundary: Option<Json> = pts
                .iter()
                .find(|(t, _)| (*t - at).abs() <= 1e-9)
                .map(|(_, v)| v.clone());
            if boundary.is_none() {
                let before = pts.iter().rev().find(|(t, _)| *t < at);
                let after = pts.iter().find(|(t, _)| *t > at);
                boundary = match (before, after) {
                    (Some((t0, v0)), Some((t1, v1))) => {
                        let f = if *t1 > *t0 { (at - *t0) / (*t1 - *t0) } else { 0.0 };
                        interpolate_value(v0, v1, ease_value(easing, f))
                    }
                    (Some((_, v)), None) | (None, Some((_, v))) => Some(v.clone()),
                    (None, None) => None,
                };
            }
            if let Some(v) = boundary {
                l.push(keyframe_point(at, &v));
                r.push(keyframe_point(0.0, &v));
            }
            l.sort_by(|a, b| ky_t(a).partial_cmp(&ky_t(b)).unwrap_or(std::cmp::Ordering::Equal));
            r.sort_by(|a, b| ky_t(a).partial_cmp(&ky_t(b)).unwrap_or(std::cmp::Ordering::Equal));
            if !l.is_empty() {
                left_kf.set(prop, Json::Arr(l));
            }
            if !r.is_empty() {
                right_kf.set(prop, Json::Arr(r));
            }
        }
        left.set("keyframes", left_kf);
        right.set("keyframes", right_kf);
        (left, right)
    }

    pub fn undo(&mut self) -> Result<String> {
        let files = snapshots(&self.dir.join(STATE_DIR).join("undo"));
        let Some(last) = files.last() else {
            return Err(LogicError::conflict("nothing to undo"));
        };
        let data = read_snapshot(last)?;
        self.write_snapshot(&self.next_snapshot_path("redo"), &self.data)?;
        fs::remove_file(last).map_err(|e| fs_err("cannot remove undo snapshot", e))?;
        self.data = data;
        self.save()?;
        Ok(file_name(last))
    }

    pub fn redo(&mut self) -> Result<String> {
        let files = snapshots(&self.dir.join(STATE_DIR).join("redo"));
        let Some(last) = files.last() else {
            return Err(LogicError::conflict("nothing to redo"));
        };
        let data = read_snapshot(last)?;
        self.write_snapshot(&self.next_snapshot_path("undo"), &self.data)?;
        fs::remove_file(last).map_err(|e| fs_err("cannot remove redo snapshot", e))?;
        self.data = data;
        self.save()?;
        Ok(file_name(last))
    }

    /// Record current state before a mutation; clears redo.
    pub fn snapshot(&self) -> Result<()> {
        let path = self.next_snapshot_path("undo");
        self.write_snapshot(&path, &self.data)?;
        let redo = self.dir.join(STATE_DIR).join("redo");
        if redo.exists() {
            let _ = fs::remove_dir_all(&redo);
        }
        Ok(())
    }

    fn next_snapshot_path(&self, kind: &str) -> PathBuf {
        let dir = self.dir.join(STATE_DIR).join(kind);
        let n = snapshots(&dir).len() + 1;
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        dir.join(format!("{:04}-{}.json", n, epoch))
    }

    pub fn history(&self) -> Vec<Json> {
        snapshots(&self.dir.join(STATE_DIR).join("undo"))
            .into_iter()
            .map(|f| {
                let name = file_name(&f);
                let epoch = name
                    .trim_end_matches(".json")
                    .rsplit('-')
                    .next()
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                let mut row = Json::obj();
                row.set("name", Json::str(name));
                row.set("at", Json::str(iso_from_secs(epoch / 1000)));
                row
            })
            .collect()
    }

    pub fn checkpoint(&self, name: &str) -> Result<PathBuf> {
        if !valid_checkpoint_name(name) {
            return Err(LogicError::invalid(format!(
                "invalid checkpoint name \"{}\"",
                name
            )));
        }
        let file = self.dir.join(STATE_DIR).join("checkpoints").join(format!("{}.json", name));
        self.write_snapshot(&file, &self.data)?;
        Ok(file)
    }

    pub fn restore_checkpoint(&mut self, name: &str) -> Result<()> {
        if !valid_checkpoint_name(name) {
            return Err(LogicError::invalid(format!(
                "invalid checkpoint name \"{}\"",
                name
            )));
        }
        let file = self.dir.join(STATE_DIR).join("checkpoints").join(format!("{}.json", name));
        if !file.exists() {
            return Err(LogicError::not_found(format!(
                "no checkpoint named \"{}\"",
                name
            )));
        }
        let data = read_snapshot(&file)?;
        validate(&data)?;
        self.snapshot()?;
        self.data = data;
        self.save()
    }

    pub fn checkpoints(&self) -> Vec<Json> {
        let dir = self.dir.join(STATE_DIR).join("checkpoints");
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some("json") {
                    continue;
                }
                let mut row = Json::obj();
                row.set(
                    "name",
                    Json::str(p.file_stem().unwrap_or_default().to_string_lossy().to_string()),
                );
                let at = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| iso_from_secs(d.as_secs() as i64))
                    .unwrap_or_else(iso_now);
                row.set("at", Json::str(at));
                out.push(row);
            }
        }
        out.sort_by(|a, b| {
            let ka = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let kb = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
            ka.cmp(kb)
        });
        out
    }

    pub fn add_marker(&mut self, time: f64, name: &str) -> Result<Json> {
        if time < 0.0 {
            return Err(LogicError::invalid("marker time must be >= 0"));
        }
        let mut marker = Json::obj();
        marker.set("id", Json::str(short_id()));
        marker.set("time", Json::num(round(time)));
        marker.set("name", Json::str(name));
        let markers = self
            .data
            .get_mut("markers")
            .and_then(|v| v.as_arr_mut())
            .expect("validated markers");
        markers.push(marker.clone());
        markers.sort_by(|a, b| {
            let ta = a.get("time").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let tb = b.get("time").and_then(|v| v.as_f64()).unwrap_or(0.0);
            ta.partial_cmp(&tb).unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(marker)
    }
}

fn valid_checkpoint_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

fn snapshots(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

fn read_snapshot(path: &Path) -> Result<Json> {
    let raw = fs::read_to_string(path).map_err(|e| fs_err("cannot read snapshot", e))?;
    let data = json::parse(&raw).map_err(|e| LogicError::invalid(format!("bad snapshot: {}", e)))?;
    validate(&data)?;
    Ok(data)
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

#[allow(dead_code)]
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn clip_duration(clip: &Json) -> f64 {
    round(clip.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0))
}

#[allow(dead_code)]
pub fn clip_id(clip: &Json) -> &str {
    clip.get("id").and_then(|v| v.as_str()).unwrap_or("")
}

pub fn validate(data: &Json) -> Result<()> {
    if data.as_obj().is_none() {
        return Err(LogicError::invalid("project is empty"));
    }
    if data.get("timeline").and_then(|v| v.as_arr()).is_none() {
        return Err(LogicError::invalid("project.timeline must be an array"));
    }
    for key in ["width", "height", "fps"] {
        match data.get(key).and_then(|v| v.as_f64()) {
            Some(n) if n > 0.0 && n.is_finite() => {}
            _ => {
                return Err(LogicError::invalid(format!(
                    "project.{} must be a positive number",
                    key
                )))
            }
        }
    }
    let timeline = data.get("timeline").and_then(|v| v.as_arr()).unwrap();
    let mut ids = HashSet::new();
    for (i, clip) in timeline.iter().enumerate() {
        validate_clip(clip, i)?;
        let id = clip.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if !ids.insert(id.to_string()) {
            return Err(LogicError::invalid(format!(
                "clip #{}: duplicate id \"{}\"",
                i + 1,
                id
            )));
        }
    }
    if let Some(list) = data.get("transitions").and_then(|v| v.as_arr()) {
        let mut afters = HashSet::new();
        for (i, tr) in list.iter().enumerate() {
            let where_ = format!("transition #{}", i + 1);
            let after = tr.get("after").and_then(|v| v.as_str()).unwrap_or("");
            if !afters.insert(after.to_string()) {
                return Err(LogicError::invalid(format!(
                    "{}: more than one transition after \"{}\"",
                    where_, after
                )));
            }
            let Some(at) = timeline
                .iter()
                .position(|c| c.get("id").and_then(|v| v.as_str()) == Some(after))
            else {
                return Err(LogicError::invalid(format!(
                    "{}: after \"{}\" is not a clip",
                    where_, after
                )));
            };
            if at + 1 >= timeline.len() {
                return Err(LogicError::invalid(format!(
                    "{}: clip \"{}\" has no following clip",
                    where_, after
                )));
            }
            match tr.get("duration").and_then(|v| v.as_f64()) {
                Some(d) if d > 0.0 && d.is_finite() => {}
                _ => {
                    return Err(LogicError::invalid(format!(
                        "{}: duration must be > 0",
                        where_
                    )))
                }
            }
        }
    }
    Ok(())
}

fn ky_t(p: &Json) -> f64 {
    p.get("t").and_then(|v| v.as_f64()).unwrap_or(0.0)
}

fn keyframe_point(t: f64, v: &Json) -> Json {
    let mut p = Json::obj();
    p.set("t", Json::num(round(t)));
    p.set("v", v.clone());
    p
}

fn ease_value(easing: &str, f: f64) -> f64 {
    match easing {
        "hold" => 0.0,
        "smooth" => f * f * (3.0 - 2.0 * f),
        _ => f,
    }
}

fn value_number(v: &Json) -> Option<(f64, bool)> {
    match v {
        Json::Num(n) => Some((*n, false)),
        Json::Int(i) => Some((*i as f64, false)),
        Json::Str(s) => Some((s.trim_end_matches('%').parse().ok()?, s.ends_with('%'))),
        _ => None,
    }
}

fn interpolate_value(a: &Json, b: &Json, f: f64) -> Option<Json> {
    let (na, pa) = value_number(a)?;
    let (nb, pb) = value_number(b)?;
    let v = na + (nb - na) * f;
    if pa || pb {
        Some(Json::str(format!("{}%", round(v))))
    } else {
        Some(Json::num(round(v)))
    }
}

fn validate_clip(clip: &Json, i: usize) -> Result<()> {
    let where_ = format!("clip #{}", i + 1);
    if clip.get("id").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
        return Err(LogicError::invalid(format!("{}: missing id", where_)));
    }
    match clip.get("duration").and_then(|v| v.as_f64()) {
        Some(d) if d > 0.0 && d.is_finite() => {}
        _ => return Err(LogicError::invalid(format!("{}: duration must be > 0", where_))),
    }
    let ty = clip.get("type").and_then(|v| v.as_str()).unwrap_or("video");
    if !matches!(ty, "video" | "image" | "color") {
        return Err(LogicError::invalid(format!(
            "{}: unknown type \"{}\"",
            where_, ty
        )));
    }
    if ty != "color" && clip.get("src").and_then(|v| v.as_str()).unwrap_or("").is_empty() {
        return Err(LogicError::invalid(format!("{}: missing src", where_)));
    }
    if let Some(easing) = clip
        .get("transform")
        .and_then(|t| t.get("easing"))
        .and_then(|e| e.as_obj())
    {
        for (prop, v) in easing {
            match v.as_str() {
                Some("linear" | "smooth" | "hold") => {}
                _ => {
                    return Err(LogicError::invalid(format!(
                        "{}: transform.easing.{} must be linear, smooth or hold",
                        where_, prop
                    )))
                }
            }
        }
    }
    Ok(())
}

/// Build a clip from CLI-ish options.
pub fn make_clip(src: Option<&str>, ty: Option<&str>, duration: f64, label: &str) -> Result<Json> {
    let ty = ty.unwrap_or(if src.is_some() { "video" } else { "color" });
    if !matches!(ty, "video" | "image" | "color") {
        return Err(LogicError::invalid(format!("unknown clip type \"{}\"", ty)));
    }
    if ty != "color" && src.unwrap_or("").is_empty() {
        return Err(LogicError::invalid(format!("clip type \"{}\" needs a src", ty)));
    }
    if !(duration > 0.0) || !duration.is_finite() {
        return Err(LogicError::invalid("duration must be > 0"));
    }
    let mut clip = Json::obj();
    clip.set("id", Json::str(short_id()));
    clip.set("type", Json::str(ty));
    clip.set("label", Json::str(label));
    if let Some(s) = src {
        clip.set("src", Json::str(s));
    }
    if ty == "color" {
        clip.set("color", Json::str(if label.is_empty() { "#000000" } else { label }));
    }
    clip.set("in", Json::Int(0));
    clip.set("speed", Json::Int(1));
    clip.set("volume", Json::Int(1));
    clip.set("duration", Json::num(round(duration)));
    Ok(clip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn tempdir() -> PathBuf {
        let n = N.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "le-rs-test-{}-{}-{}",
            std::process::id(),
            n,
            short_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn create_add_trim_split() {
        let dir = tempdir();
        let mut p = Project::create(&dir, Some("t"), None, None, None).unwrap();
        assert!(p.timeline().is_empty());
        let c = make_clip(Some("a.png"), Some("image"), 10.0, "").unwrap();
        let added = p.add_clip(c, None).unwrap();
        let id = clip_id(&added).to_string();
        assert_eq!(p.duration(), 10.0);
        p.trim_clip(&id, 2.0, Some(8.0)).unwrap();
        assert_eq!(p.timeline()[0].get("in").unwrap().as_f64(), Some(2.0));
        assert_eq!(p.duration(), 6.0);
        let (l, r) = p.split_clip(&id, 2.0).unwrap();
        assert_eq!(p.timeline().len(), 2);
        assert_eq!(p.duration(), 6.0);
        p.remove_clip(&l).unwrap();
        assert_eq!(p.timeline().len(), 1);
        assert_eq!(clip_id(&p.timeline()[0]), r);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn undo_redo_roundtrip() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        p.snapshot().unwrap();
        p.add_clip(make_clip(None, Some("color"), 3.0, "#ff0000").unwrap(), None)
            .unwrap();
        assert_eq!(p.timeline().len(), 1);
        p.undo().unwrap();
        assert_eq!(p.timeline().len(), 0);
        p.redo().unwrap();
        assert_eq!(p.timeline().len(), 1);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn checkpoint_and_marker() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        p.add_clip(make_clip(None, Some("color"), 3.0, "#00ff00").unwrap(), None)
            .unwrap();
        p.checkpoint("v1").unwrap();
        let first = clip_id(&p.timeline()[0]).to_string();
        p.remove_clip(&first).unwrap();
        p.restore_checkpoint("v1").unwrap();
        assert_eq!(p.timeline().len(), 1);
        p.add_marker(2.0, "beat").unwrap();
        assert_eq!(p.data.get("markers").unwrap().as_arr().unwrap().len(), 1);
        fs::remove_dir_all(&dir).ok();
    }

    fn clip_of(p: &mut Project, color: &str, dur: f64) -> String {
        let c = p
            .add_clip(make_clip(None, Some("color"), dur, color).unwrap(), None)
            .unwrap();
        clip_id(&c).to_string()
    }

    #[test]
    fn split_keeps_transition_and_duration_valid() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        let a = clip_of(&mut p, "#ff0000", 1.0);
        let b = clip_of(&mut p, "#00ff00", 1.0);
        let c = clip_of(&mut p, "#0000ff", 1.0);
        p.set_transition(&b, "fade", 0.5).unwrap();
        let (left, right) = p.split_clip(&b, 0.4).unwrap();
        assert_eq!(p.timeline().len(), 4);
        let afters: Vec<String> = p
            .transitions()
            .iter()
            .map(|t| t.get("after").and_then(|v| v.as_str()).unwrap().to_string())
            .collect();
        assert_eq!(afters, vec![right.clone()]);
        assert_ne!(left, right);
        assert!(p.transition_after(p.find_clip(&right).unwrap().1).is_some());
        assert_eq!(p.duration(), 2.5);
        p.save().unwrap();
        let reloaded = Project::load(&p.file).unwrap();
        assert_eq!(reloaded.timeline().len(), 4);
        let _ = c;
        let _ = a;
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn split_shifts_keyframes_between_halves() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        let id = clip_of(&mut p, "#ff0000", 2.0);
        {
            let clip = p.clip_mut(&id).unwrap();
            let mut kf = Json::obj();
            kf.set(
                "opacity",
                Json::Arr(vec![
                    keyframe_point(0.0, &Json::num(0.0)),
                    keyframe_point(1.0, &Json::num(0.5)),
                    keyframe_point(2.0, &Json::num(1.0)),
                ]),
            );
            let mut tr = Json::obj();
            tr.set("keyframes", kf);
            clip.set("transform", tr);
        }
        let (left, right) = p.split_clip(&id, 1.0).unwrap();
        let opacity = |pid: &str| {
            p.find_clip(pid)
                .unwrap()
                .1
                .get("transform")
                .unwrap()
                .get("keyframes")
                .unwrap()
                .get("opacity")
                .unwrap()
                .as_arr()
                .unwrap()
                .clone()
        };
        let l = opacity(&left);
        let r = opacity(&right);
        assert_eq!(l.len(), 2);
        assert_eq!(l[1].get("t").unwrap().as_f64(), Some(1.0));
        assert_eq!(l[1].get("v").unwrap().as_f64(), Some(0.5));
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].get("t").unwrap().as_f64(), Some(0.0));
        assert_eq!(r[0].get("v").unwrap().as_f64(), Some(0.5));
        assert_eq!(r[1].get("t").unwrap().as_f64(), Some(1.0));
        assert_eq!(r[1].get("v").unwrap().as_f64(), Some(1.0));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn move_and_remove_prune_dangling_transitions() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        let _a = clip_of(&mut p, "#ff0000", 1.0);
        let b = clip_of(&mut p, "#00ff00", 1.0);
        let _c = clip_of(&mut p, "#0000ff", 1.0);
        p.set_transition(&b, "fade", 0.5).unwrap();
        // Move b to the end: its transition no longer has a following clip.
        p.move_clip(&b, 2).unwrap();
        assert!(p.transitions().is_empty());
        p.save().unwrap();
        // Rebuild a transition on the clip before the last, then remove the
        // last clip; the transition must not survive without a follower.
        let d = clip_of(&mut p, "#111111", 1.0);
        p.set_transition(&b, "fade", 0.5).unwrap();
        assert_eq!(p.transitions().len(), 1);
        p.remove_clip(&d).unwrap();
        assert!(p.transitions().is_empty());
        p.save().unwrap();
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn history_timestamps_are_seconds_not_millis() {
        let dir = tempdir();
        let p = Project::create(&dir, None, None, None, None).unwrap();
        p.snapshot().unwrap();
        let at = p.history()[0]
            .get("at")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        assert!(at.starts_with("20"), "{at}");
        let year: i32 = at[..4].parse().unwrap();
        assert!((2020..2100).contains(&year), "{at}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_duplicate_ids_and_duplicate_transitions() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        let a = clip_of(&mut p, "#ff0000", 1.0);
        let b = clip_of(&mut p, "#00ff00", 1.0);
        let mut dup = p.timeline()[1].clone();
        dup.set("id", Json::str(a.clone()));
        p.data
            .get_mut("timeline")
            .and_then(|v| v.as_arr_mut())
            .unwrap()
            .push(dup);
        assert!(validate(&p.data).is_err());
        p.data
            .get_mut("timeline")
            .and_then(|v| v.as_arr_mut())
            .unwrap()
            .pop();
        // Two transitions after the same clip.
        let mut tr = Json::obj();
        tr.set("after", Json::str(b.clone()));
        tr.set("type", Json::str("fade"));
        tr.set("duration", Json::num(0.2));
        p.data
            .set("transitions", Json::Arr(vec![tr.clone(), tr]));
        assert!(validate(&p.data).is_err());
        let _ = a;
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn transitions_shorten_duration_and_starts() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        let a = clip_id(
            &p.add_clip(make_clip(None, Some("color"), 2.0, "#ff0000").unwrap(), None)
                .unwrap(),
        )
        .to_string();
        let b = clip_id(
            &p.add_clip(make_clip(None, Some("color"), 2.0, "#0000ff").unwrap(), None)
                .unwrap(),
        )
        .to_string();
        assert_eq!(p.duration(), 4.0);
        p.set_transition(&a, "fade", 0.5).unwrap();
        assert_eq!(p.duration(), 3.5);
        let rows = p.with_starts();
        assert_eq!(rows[1].get("start").unwrap().as_f64(), Some(1.5));
        assert!(p.set_transition(&a, "fade", 1.9).is_err());
        assert!(p.set_transition(&a, "pixelize", 0.5).is_err());
        assert!(p.set_transition(&b, "fade", 0.5).is_err());
        assert!(p.remove_transition(&a));
        assert_eq!(p.duration(), 4.0);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_unknown_easing() {
        let mut clip = Json::obj();
        clip.set("id", Json::str("x"));
        clip.set("type", Json::str("color"));
        clip.set("duration", Json::num(1.0));
        let mut easing = Json::obj();
        easing.set("opacity", Json::str("bezier"));
        let mut tr = Json::obj();
        tr.set("easing", easing);
        clip.set("transform", tr);
        assert!(validate_clip(&clip, 0).is_err());
        fs::remove_dir_all(tempdir()).ok();
    }

    #[test]
    fn rejects_invalid() {
        let mut data = default_project("x");
        data.set("width", Json::Int(0));
        assert!(validate(&data).is_err());
        let dir = tempdir();
        assert!(make_clip(Some(""), Some("image"), 1.0, "").is_err());
        assert!(make_clip(Some("a.png"), Some("image"), 0.0, "").is_err());
        assert!(make_clip(Some("a.png"), Some("image"), 0.0, "").is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn trim_renormalizes_transitions() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        let a = clip_of(&mut p, "#ff0000", 1.0);
        let _b = clip_of(&mut p, "#00ff00", 1.0);
        p.set_transition(&a, "fade", 0.5).unwrap();
        // Shrinking the clip to 0.4 s makes 0.5 s longer than the 90% cap.
        p.trim_clip(&a, 0.0, Some(0.4)).unwrap();
        let d = p.transitions()[0]
            .get("duration")
            .and_then(|v| v.as_f64())
            .unwrap();
        assert!((d - 0.36).abs() < 1e-6, "duration {d}");
        p.save().unwrap();
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn checkpoint_names_cannot_escape_the_state_dir() {
        let dir = tempdir();
        let mut p = Project::create(&dir, None, None, None, None).unwrap();
        assert!(p.checkpoint("..").is_err());
        assert!(p.checkpoint("../evil").is_err());
        assert!(p.restore_checkpoint("../evil").is_err());
        assert!(p.checkpoint("good-name_1").is_ok());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn relative_paths() {
        let dir = tempdir();
        let p = Project::create(&dir, None, None, None, None).unwrap();
        let rel = p.relativize(&format!("{}/media/a.mp4", dir.display()));
        assert_eq!(rel, "media/a.mp4");
        assert_eq!(p.resolve("media/a.mp4"), dir.join("media/a.mp4"));
        assert!(p.relativize("/elsewhere/b.mp4").starts_with('/'));
        fs::remove_dir_all(&dir).ok();
    }
}
