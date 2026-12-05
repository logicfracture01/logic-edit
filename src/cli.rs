//! Command line surface. JSON in, JSON out; human text where it helps.

use crate::journal::{self, Journal, Status};
use crate::json::Json;
use crate::limits::{self, LimitOptions};
use crate::project::{self, clip_duration, make_clip, Project};
use crate::util::{fmt_time, parse_time, round, LogicError, Result};
use std::env;
use std::path::{Path, PathBuf};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const HELP: &str = "\
logic-edit - self-reliant non-linear video editor (no ffmpeg)

USAGE
  logic-edit <command> [options]

PROJECT
  init [dir]              create project.json (--name --width --height --fps)
  info                    project summary and rendered duration
  list                    timeline clips with computed starts
  check                   validate project.json and source paths
  add                     append a clip (--src --type --duration --label --color --index)
  remove <id>             remove a clip and its transitions
  move <id> --to <n>      move a clip to a new index
  trim <id> --start <t> [--end <t>]
  split <id> --at <t>     split a clip by offset from its start
  marker add <t> [--name] | marker list
  transition [list] | <clip> [duration] [--type fade|wipeleft|slideleft|...]
  transition <clip> --off | transition --clear
  grade <clip> [--brightness -1..1] [--contrast N] [--saturation N]
                [--gamma N] [--hue DEG] [--temperature -100..100] [--tint -100..100]
                [--shadows N] [--highlights N] [--off]
  undo | redo | history
  audio add <file>|list|rm <n>|volume <n> --volume <v>|pan <n> --pan <p>
  audio fade <n> --in <s> --out <s> [--off]
  checkpoint <name> | checkpoints | restore <name>

RENDER
  render [--out <file>] [--dry-run] [--range <a:b>] [--fit contain|cover|stretch]
                      [--codec rgb|mjpeg]
                      formats: .png .jpg .bmp .ppm .apng .gif .avi .wav or a frames dir
  jobs list|show|resume|delete|prune|recover

SYSTEM
  doctor                  CPUs, RAM, load and the computed limit plan
  limits                  computed limits only
  version | help

GLOBAL FLAGS
  --project <dir>   project directory (default: search upwards)
  --json            machine-readable output (default for data commands)
  --cpu <percent>   CPU share for this run (default 85)
  --threads <n>     hard worker cap
  --mem <size>      memory cap, e.g. 512M
  --nice <n>        niceness -20..19 (default 10)
  --affinity <list> CPU list, e.g. 0-3
  --gpu auto|on|off hardware acceleration intent
";

#[derive(Default)]
struct Flags {
    bools: Vec<String>,
    values: Vec<(String, String)>,
    positionals: Vec<String>,
}

impl Flags {
    fn parse(args: &[String]) -> Result<Flags> {
        let mut f = Flags::default();
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            if a == "--" {
                f.positionals.extend(args[i + 1..].iter().cloned());
                break;
            }
            if let Some(rest) = a.strip_prefix("--") {
                if let Some((k, v)) = rest.split_once('=') {
                    f.values.push((k.to_string(), v.to_string()));
                } else if let Some(next) = args.get(i + 1) {
                    if !next.starts_with("--") && bool_flags().contains(&rest) {
                        f.bools.push(rest.to_string());
                    } else if !next.starts_with("--") {
                        f.values.push((rest.to_string(), next.clone()));
                        i += 1;
                    } else {
                        f.bools.push(rest.to_string());
                    }
                } else {
                    f.bools.push(rest.to_string());
                }
            } else if let Some(rest) = a.strip_prefix('-') {
                if rest.is_empty() {
                    f.positionals.push(a.clone());
                } else {
                    for c in rest.chars() {
                        f.bools.push(c.to_string());
                    }
                }
            } else {
                f.positionals.push(a.clone());
            }
            i += 1;
        }
        Ok(f)
    }

    fn value(&self, key: &str) -> Option<&str> {
        self.values
            .iter()
            .rev()
            .find(|(k, _)| k == key || (key.len() == 1 && k == key))
            .map(|(_, v)| v.as_str())
    }

    #[allow(dead_code)]
    fn required(&self, key: &str) -> Result<&str> {
        self.value(key)
            .ok_or_else(|| LogicError::usage(format!("missing --{}", key)))
    }

    fn has(&self, key: &str) -> bool {
        self.bools.iter().any(|b| b == key) || self.value(key).is_some()
    }

    fn num(&self, key: &str) -> Result<Option<f64>> {
        match self.value(key) {
            Some(v) => v
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .map(Some)
                .ok_or_else(|| LogicError::usage(format!("--{} needs a number", key))),
            None => Ok(None),
        }
    }

    fn usize_val(&self, key: &str) -> Result<Option<usize>> {
        match self.value(key) {
            Some(v) => v
                .parse::<usize>()
                .map(Some)
                .map_err(|_| LogicError::usage(format!("--{} needs a non-negative integer", key))),
            None => Ok(None),
        }
    }

    fn rejects_unknown(&self, allowed: &[&str]) -> Result<()> {
        for (k, _) in &self.values {
            if !allowed.contains(&k.as_str()) && !GLOBAL_FLAGS.contains(&k.as_str()) {
                return Err(LogicError::usage(format!("unknown option --{}", k)));
            }
        }
        for b in &self.bools {
            if !allowed.contains(&b.as_str()) && !GLOBAL_FLAGS.contains(&b.as_str()) {
                return Err(LogicError::usage(format!("unknown option --{}", b)));
            }
        }
        Ok(())
    }
}

const GLOBAL_FLAGS: &[&str] = &[
    "project", "json", "cpu", "threads", "mem", "nice", "affinity", "gpu", "cpu-time", "help",
];

fn bool_flags() -> &'static [&'static str] {
    &["json", "dry-run", "all", "force", "help", "version", "off", "clear"]
}

fn project_from_flags(f: &Flags) -> Result<Project> {
    match f.value("project") {
        Some(dir) => {
            let dir = PathBuf::from(dir);
            let file = if dir.is_dir() { dir.join(project::PROJECT_FILE) } else { dir };
            Project::load(&file)
        }
        None => Project::open(Path::new(".")),
    }
}

fn limit_options(f: &Flags) -> Result<LimitOptions> {
    let mut o = limits::options_from_env();
    if let Some(v) = f.num("cpu")? {
        o.cpu_percent = v;
    }
    if let Some(v) = f.usize_val("threads")? {
        o.threads = v;
    }
    if let Some(v) = f.value("mem") {
        o.mem = crate::util::parse_size(v)?;
    }
    if let Some(v) = f.usize_val("nice")? {
        o.nice = Some(v as i32);
    }
    if let Some(v) = f.value("affinity") {
        o.affinity = Some(limits::parse_cpu_list(v)?);
    }
    if let Some(v) = f.value("gpu") {
        o.gpu = v.to_string();
    }
    if let Some(v) = f.value("cpu-time") {
        o.cpu_time_secs = Some(
            v.parse()
                .map_err(|_| LogicError::usage("--cpu-time needs seconds"))?,
        );
    }
    Ok(o)
}

pub fn run(args: &[String]) -> Result<Option<Json>> {
    let f = Flags::parse(args)?;
    if f.positionals.is_empty() && f.has("version") {
        println!("logic-edit {}", VERSION);
        return Ok(None);
    }
    let cmd = f.positionals.first().cloned().unwrap_or_else(|| "help".into());
    let rest: Vec<String> = f.positionals.iter().skip(1).cloned().collect();

    match cmd.as_str() {
        "help" | "-h" => {
            print!("{}", HELP);
            Ok(None)
        }
        "version" => {
            if f.has("json") {
                let mut j = Json::obj();
                j.set("name", Json::str("logic-edit"));
                j.set("version", Json::str(VERSION));
                j.set("engine", Json::str("rust-native"));
                j.set("ffmpeg", Json::Bool(false));
                return Ok(Some(j));
            }
            println!("logic-edit {}", VERSION);
            Ok(None)
        }
        "init" => {
            f.rejects_unknown(&["name", "width", "height", "fps"])?;
            let dir = rest
                .first()
                .cloned()
                .or_else(|| f.value("project").map(|s| s.to_string()))
                .unwrap_or_else(|| ".".to_string());
            let p = Project::create(
                Path::new(&dir),
                f.value("name"),
                f.num("width")?,
                f.num("height")?,
                f.num("fps")?,
            )?;
            Ok(Some(project_info(&p)))
        }
        "info" => {
            let p = project_from_flags(&f)?;
            Ok(Some(project_info(&p)))
        }
        "check" => {
            let p = project_from_flags(&f)?;
            let mut missing = Vec::new();
            for c in p.timeline() {
                if c.get("type").and_then(|v| v.as_str()) != Some("color") {
                    if let Some(src) = c.get("src").and_then(|v| v.as_str()) {
                        let path = p.resolve(src);
                        if !path.exists() {
                            missing.push(Json::str(src));
                        }
                    }
                }
            }
            let mut out = Json::obj();
            out.set("ok", Json::Bool(missing.is_empty()));
            out.set("clips", Json::Int(p.timeline().len() as i64));
            out.set("missing", Json::Arr(missing));
            if !out.get("ok").unwrap().as_bool().unwrap() {
                return Err(LogicError::not_found(format!(
                    "{} source file(s) missing; run `logic-edit list`",
                    out.get("missing").unwrap().as_arr().unwrap().len()
                )));
            }
            Ok(Some(out))
        }
        "list" => {
            let p = project_from_flags(&f)?;
            let rows = p.with_starts();
            let mut out = Json::obj();
            out.set("project", Json::str(p.file.to_string_lossy().to_string()));
            out.set("duration", Json::num(p.duration()));
            out.set(
                "clips",
                Json::Arr(
                    rows.into_iter()
                        .map(|r| {
                            let mut row = Json::obj();
                            row.set("index", r.get("index").cloned().unwrap_or(Json::Int(0)));
                            row.set("id", r.get("id").cloned().unwrap_or(Json::Null));
                            row.set("type", r.get("type").cloned().unwrap_or(Json::Null));
                            row.set("label", r.get("label").cloned().unwrap_or(Json::Null));
                            row.set("src", r.get("src").cloned().unwrap_or(Json::Null));
                            row.set("start", r.get("start").cloned().unwrap_or(Json::Null));
                            row.set("duration", Json::num(clip_duration(&r)));
                            row.set(
                                "end",
                                Json::num(
                                    r.get("start").and_then(|v| v.as_f64()).unwrap_or(0.0)
                                        + clip_duration(&r),
                                ),
                            );
                            row
                        })
                        .collect(),
                ),
            );
            Ok(Some(out))
        }
        "add" => {
            f.rejects_unknown(&[
                "src", "type", "duration", "label", "color", "index", "in", "speed", "volume",
            ])?;
            let mut p = project_from_flags(&f)?;
            let duration = f
                .value("duration")
                .map(parse_time)
                .transpose()?
                .ok_or_else(|| LogicError::usage("add needs --duration (seconds or mm:ss)"))?;
            let ty = f.value("type").or(if f.value("color").is_some() {
                Some("color")
            } else {
                None
            });
            let src = f.value("src").or_else(|| f.value("color"));
            let mut clip = make_clip(src, ty, duration, f.value("label").unwrap_or(""))?;
            if let Some(v) = f.value("color") {
                clip.set("color", Json::str(v));
            }
            if let Some(v) = f.value("in") {
                clip.set("in", Json::num(parse_time(v)?));
            }
            if let Some(v) = f.num("speed")? {
                if v <= 0.0 {
                    return Err(LogicError::invalid("--speed must be > 0"));
                }
                clip.set("speed", Json::num(v));
            }
            if let Some(v) = f.num("volume")? {
                clip.set("volume", Json::num(v));
            }
            let index = f.usize_val("index")?;
            p.snapshot()?;
            let added = p.add_clip(clip, index)?;
            p.save()?;
            Ok(Some(added))
        }
        "remove" => {
            let id = rest
                .first()
                .ok_or_else(|| LogicError::usage("remove needs a clip id"))?;
            let mut p = project_from_flags(&f)?;
            p.snapshot()?;
            let removed = p.remove_clip(id)?;
            p.save()?;
            Ok(Some(removed))
        }
        "move" => {
            f.rejects_unknown(&["to"])?;
            let id = rest
                .first()
                .ok_or_else(|| LogicError::usage("move needs a clip id"))?;
            let to = f
                .usize_val("to")?
                .or_else(|| rest.get(1).and_then(|s| s.parse().ok()))
                .ok_or_else(|| LogicError::usage("move needs --to <index>"))?;
            let mut p = project_from_flags(&f)?;
            p.snapshot()?;
            let at = p.move_clip(id, to)?;
            p.save()?;
            let mut out = Json::obj();
            out.set("id", Json::str(id.clone()));
            out.set("index", Json::Int(at as i64));
            Ok(Some(out))
        }
        "trim" => {
            f.rejects_unknown(&["start", "end"])?;
            let id = rest
                .first()
                .ok_or_else(|| LogicError::usage("trim needs a clip id"))?;
            let start = match f.value("start") {
                Some(v) => parse_time(v)?,
                None => 0.0,
            };
            let end = match f.value("end") {
                Some(v) => Some(parse_time(v)?),
                None => None,
            };
            let mut p = project_from_flags(&f)?;
            p.snapshot()?;
            p.trim_clip(id, start, end)?;
            p.save()?;
            let (_, clip) = p
                .find_clip(id)
                .ok_or_else(|| LogicError::not_found("clip vanished"))?;
            Ok(Some(clip.clone()))
        }
        "split" => {
            f.rejects_unknown(&["at"])?;
            let id = rest
                .first()
                .ok_or_else(|| LogicError::usage("split needs a clip id"))?;
            let at = match f.value("at") {
                Some(v) => parse_time(v)?,
                None => return Err(LogicError::usage("split needs --at <offset>")),
            };
            let mut p = project_from_flags(&f)?;
            p.snapshot()?;
            let (l, r) = p.split_clip(id, at)?;
            p.save()?;
            let mut out = Json::obj();
            out.set("left", Json::str(l));
            out.set("right", Json::str(r));
            Ok(Some(out))
        }
        "undo" | "redo" => {
            let mut p = project_from_flags(&f)?;
            let name = if cmd == "undo" { p.undo()? } else { p.redo()? };
            let mut out = Json::obj();
            out.set("restored", Json::str(name));
            out.set("clips", Json::Int(p.timeline().len() as i64));
            Ok(Some(out))
        }
        "history" => {
            let p = project_from_flags(&f)?;
            Ok(Some(Json::Arr(p.history())))
        }
        "checkpoint" => {
            let name = rest
                .first()
                .ok_or_else(|| LogicError::usage("checkpoint needs a name"))?;
            let p = project_from_flags(&f)?;
            let file = p.checkpoint(name)?;
            let mut out = Json::obj();
            out.set("checkpoint", Json::str(name.clone()));
            out.set("file", Json::str(file.to_string_lossy().to_string()));
            Ok(Some(out))
        }
        "checkpoints" => {
            let p = project_from_flags(&f)?;
            Ok(Some(Json::Arr(p.checkpoints())))
        }
        "restore" => {
            let name = rest
                .first()
                .ok_or_else(|| LogicError::usage("restore needs a checkpoint name"))?;
            let mut p = project_from_flags(&f)?;
            p.restore_checkpoint(name)?;
            let mut out = Json::obj();
            out.set("restored", Json::str(name.clone()));
            out.set("clips", Json::Int(p.timeline().len() as i64));
            Ok(Some(out))
        }
        "marker" => marker_cmd(&f, &rest),
        "transition" => transition_cmd(&f, &rest),
        "grade" => grade_cmd(&f, &rest),
        "audio" => audio_cmd(&f, &rest),
        "doctor" => {
            let opts = limit_options(&f)?;
            Ok(Some(limits::doctor(&opts)?))
        }
        "limits" => {
            let opts = limit_options(&f)?;
            let info = limits::SystemInfo::detect();
            let plan = limits::plan(&info, &opts)?;
            Ok(Some(plan.to_json()))
        }
        "metrics" => {
            let p = project_from_flags(&f)?;
            Ok(Some(project_metrics(&p)))
        }
        "render" => render_cmd(&f, &rest),
        "jobs" => jobs_cmd(&f, &rest),
        other => Err(LogicError::usage(format!(
            "unknown command \"{}\" (try `logic-edit help`)",
            other
        ))),
    }
}

fn project_info(p: &Project) -> Json {
    let mut j = Json::obj();
    j.set("project", Json::str(p.file.to_string_lossy().to_string()));
    j.set("dir", Json::str(p.dir.to_string_lossy().to_string()));
    j.set("name", Json::str(p.name()));
    j.set("width", Json::num(p.width()));
    j.set("height", Json::num(p.height()));
    j.set("fps", Json::num(p.fps()));
    j.set("duration", Json::num(p.duration()));
    j.set("durationText", Json::str(fmt_time(p.duration())));
    j.set("clips", Json::Int(p.timeline().len() as i64));
    j.set("version", p.data.get("version").cloned().unwrap_or(Json::Int(1)));
    j
}

fn project_metrics(p: &Project) -> Json {
    let mut video = 0.0;
    let mut image = 0.0;
    let mut color = 0.0;
    for c in p.timeline() {
        match c.get("type").and_then(|v| v.as_str()).unwrap_or("video") {
            "image" => image += clip_duration(c),
            "color" => color += clip_duration(c),
            _ => video += clip_duration(c),
        }
    }
    let mut j = Json::obj();
    j.set("duration", Json::num(p.duration()));
    j.set("videoSeconds", Json::num(video));
    j.set("imageSeconds", Json::num(image));
    j.set("colorSeconds", Json::num(color));
    j.set("frames", Json::Int((p.duration() * p.fps()).round() as i64));
    j.set(
        "pixels",
        Json::Int((p.width() * p.height()) as i64),
    );
    j.set(
        "markers",
        Json::Int(
            p.data
                .get("markers")
                .and_then(|v| v.as_arr())
                .map(|a| a.len())
                .unwrap_or(0) as i64,
        ),
    );
    j
}

fn audio_cmd(f: &Flags, rest: &[String]) -> Result<Option<Json>> {
    let sub = rest.first().map(|s| s.as_str()).unwrap_or("list");
    let mut p = project_from_flags(f)?;
    match sub {
        "list" => {
            let list = p
                .data
                .get("audioOverlays")
                .cloned()
                .unwrap_or(Json::Arr(Vec::new()));
            let mut out = Json::obj();
            out.set("tracks", list.clone());
            out.set(
                "count",
                Json::Int(list.as_arr().map(|a| a.len()).unwrap_or(0) as i64),
            );
            Ok(Some(out))
        }
        "add" => {
            f.rejects_unknown(&["start", "in", "duration", "volume", "pan", "track", "mute", "label"])?;
            let src = rest
                .get(1)
                .ok_or_else(|| LogicError::usage("audio add needs a file"))?;
            let start = f.value("start").map(parse_time).transpose()?.unwrap_or(0.0);
            let in_point = f.value("in").map(parse_time).transpose()?.unwrap_or(0.0);
            let duration = f.value("duration").map(parse_time).transpose()?;
            let volume = f.num("volume")?.unwrap_or(1.0);
            let pan = f.num("pan")?.unwrap_or(0.0);
            let track = match f.value("track") {
                Some(v) => v
                    .parse::<i64>()
                    .map_err(|_| LogicError::usage("--track needs an integer"))?,
                None => 2,
            };
            p.snapshot()?;
            let ov = crate::audio::add_overlay_opts(
                &mut p,
                src,
                start,
                in_point,
                duration,
                volume,
                pan,
                track,
                f.has("mute"),
            )?;
            p.save()?;
            Ok(Some(ov))
        }
        "rm" => {
            let n = rest
                .get(1)
                .and_then(|v| v.parse::<usize>().ok())
                .ok_or_else(|| LogicError::usage("audio rm needs a track number (1-based)"))?;
            p.snapshot()?;
            let removed = remove_overlay(&mut p, n)?;
            p.save()?;
            Ok(Some(removed))
        }
        "fade" => {
            f.rejects_unknown(&["in", "out", "off"])?;
            let n = rest
                .get(1)
                .and_then(|v| v.parse::<usize>().ok())
                .ok_or_else(|| LogicError::usage("audio fade needs a track number (1-based)"))?;
            if !f.has("off") && f.value("in").is_none() && f.value("out").is_none() {
                return Err(LogicError::usage("audio fade needs --in <s> and/or --out <s>"));
            }
            let fade_in = f.value("in").map(parse_time).transpose()?;
            let fade_out = f.value("out").map(parse_time).transpose()?;
            for (flag, v) in [("in", fade_in), ("out", fade_out)] {
                if let Some(v) = v {
                    if v < 0.0 || !v.is_finite() {
                        return Err(LogicError::invalid(format!(
                            "audio fade --{} must be >= 0",
                            flag
                        )));
                    }
                }
            }
            p.snapshot()?;
            let list = p
                .data
                .get_mut("audioOverlays")
                .and_then(|v| v.as_arr_mut())
                .ok_or_else(|| LogicError::not_found("no audio tracks"))?;
            if n == 0 || n > list.len() {
                return Err(LogicError::not_found(format!("no audio track #{}", n)));
            }
            let ov = &mut list[n - 1];
            if f.has("off") {
                ov.remove("fadeIn");
                ov.remove("fadeOut");
            } else {
                if let Some(v) = fade_in {
                    ov.set("fadeIn", Json::num(round(v)));
                }
                if let Some(v) = fade_out {
                    ov.set("fadeOut", Json::num(round(v)));
                }
            }
            let out = ov.clone();
            p.save()?;
            Ok(Some(out))
        }
        "volume" | "pan" => {
            let n = rest
                .get(1)
                .and_then(|v| v.parse::<usize>().ok())
                .ok_or_else(|| LogicError::usage(format!("audio {} needs a track number", sub)))?;
            let key = sub;
            let value = f
                .num(key)?
                .ok_or_else(|| LogicError::usage(format!("audio {} needs --{}", sub, key)))?;
            if key == "pan" && !(-1.0..=1.0).contains(&value) {
                return Err(LogicError::invalid("pan must be -1..1"));
            }
            if key == "volume" && value < 0.0 {
                return Err(LogicError::invalid("volume must be >= 0"));
            }
            p.snapshot()?;
            let list = p
                .data
                .get_mut("audioOverlays")
                .and_then(|v| v.as_arr_mut())
                .ok_or_else(|| LogicError::not_found("no audio tracks"))?;
            if n == 0 || n > list.len() {
                return Err(LogicError::not_found(format!("no audio track #{}", n)));
            }
            let ov = list
                .get_mut(n - 1)
                .ok_or_else(|| LogicError::not_found(format!("no audio track #{}", n)))?;
            ov.set(key, Json::num(value));
            let out = ov.clone();
            p.save()?;
            Ok(Some(out))
        }
        other => Err(LogicError::usage(format!(
            "unknown audio subcommand \"{}\" (add|list|rm|volume|pan)",
            other
        ))),
    }
}

fn remove_overlay(p: &mut Project, n: usize) -> Result<Json> {
    let list = p
        .data
        .get_mut("audioOverlays")
        .and_then(|v| v.as_arr_mut())
        .ok_or_else(|| LogicError::not_found("no audio tracks"))?;
    if n == 0 || n > list.len() {
        return Err(LogicError::not_found(format!("no audio track #{}", n)));
    }
    Ok(list.remove(n - 1))
}

fn marker_cmd(f: &Flags, rest: &[String]) -> Result<Option<Json>> {
    let sub = rest.first().map(|s| s.as_str()).unwrap_or("list");
    let mut p = project_from_flags(f)?;
    match sub {
        "add" => {
            let t = rest
                .get(1)
                .ok_or_else(|| LogicError::usage("marker add needs a time"))?;
            let time = if t.contains(':') || t.parse::<f64>().is_ok() {
                parse_time(t)?
            } else {
                return Err(LogicError::usage("marker add needs a time, e.g. 1:30"));
            };
            p.snapshot()?;
            let m = p.add_marker(time, f.value("name").unwrap_or(""))?;
            p.save()?;
            Ok(Some(m))
        }
        "list" => Ok(Some(
            p.data.get("markers").cloned().unwrap_or(Json::Arr(Vec::new())),
        )),
        other => Err(LogicError::usage(format!(
            "unknown marker subcommand \"{}\" (add|list)",
            other
        ))),
    }
}

/// Accept a clip id or a 1-based index, like the JS editor.
fn resolve_clip_id(p: &Project, key: &str) -> Option<String> {
    if p.find_clip(key).is_some() {
        return Some(key.to_string());
    }
    let n: usize = key.parse().ok()?;
    let clip = p.timeline().get(n.checked_sub(1)?)?;
    clip.get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn transition_cmd(f: &Flags, rest: &[String]) -> Result<Option<Json>> {
    f.rejects_unknown(&["type", "off", "clear"])?;
    let mut p = project_from_flags(f)?;
    let list = |p: &Project| {
        let mut out = Json::obj();
        out.set("transitions", Json::Arr(p.transitions()));
        out.set(
            "types",
            Json::Arr(
                crate::transition::TYPES
                    .iter()
                    .map(|t| Json::str(*t))
                    .collect(),
            ),
        );
        out
    };
    if f.has("clear") {
        p.snapshot()?;
        p.clear_transitions();
        p.save()?;
        return Ok(Some(list(&p)));
    }
    let Some(first) = rest.first() else {
        return Ok(Some(list(&p)));
    };
    if first == "list" {
        return Ok(Some(list(&p)));
    }
    let first = resolve_clip_id(&p, first)
        .ok_or_else(|| LogicError::not_found(format!("no clip with id \"{}\"", first)))?;
    if f.has("off") {
        p.snapshot()?;
        let removed = p.remove_transition(&first);
        p.save()?;
        let mut out = list(&p);
        out.set("removed", Json::Bool(removed));
        return Ok(Some(out));
    }
    let index = p
        .find_clip(&first)
        .map(|(i, _)| i)
        .ok_or_else(|| LogicError::not_found(format!("no clip with id \"{}\"", first)))?;
    let duration = match rest.get(1) {
        Some(v) => parse_time(v)?,
        None => 0.5,
    };
    let kind = f.value("type").unwrap_or("fade");
    p.snapshot()?;
    let entry = p.set_transition(&first, kind, duration)?;
    p.save()?;
    let mut out = Json::obj();
    out.set("after", Json::Int(index as i64 + 1));
    out.set("type", entry.get("type").cloned().unwrap_or(Json::Null));
    out.set(
        "duration",
        entry.get("duration").cloned().unwrap_or(Json::Null),
    );
    out.set("total", Json::Int(p.transitions().len() as i64));
    Ok(Some(out))
}

fn grade_cmd(f: &Flags, rest: &[String]) -> Result<Option<Json>> {
    let mut allowed = vec!["off"];
    allowed.extend_from_slice(crate::grade::KEYS);
    f.rejects_unknown(&allowed)?;
    let Some(key) = rest.first() else {
        return Err(LogicError::usage(
            "grade needs a clip id or 1-based index",
        ));
    };
    let mut p = project_from_flags(f)?;
    let id = resolve_clip_id(&p, key)
        .ok_or_else(|| LogicError::not_found(format!("no clip with id \"{}\"", key)))?;
    if f.has("off") {
        p.snapshot()?;
        let clip = p.clip_mut(&id)?;
        clip.remove("grade");
        p.save()?;
        let mut out = Json::obj();
        out.set("id", Json::str(id));
        out.set("grade", Json::Null);
        return Ok(Some(out));
    }
    let mut patch: Vec<String> = Vec::new();
    for k in crate::grade::KEYS {
        if f.value(k).is_some() {
            patch.push(k.to_string());
        }
    }
    if patch.is_empty() {
        let (index, clip) = p.find_clip(&id).expect("resolved clip");
        let mut out = Json::obj();
        out.set("clip", Json::Int(index as i64 + 1));
        out.set("id", Json::str(id));
        out.set(
            "grade",
            clip.get("grade").cloned().unwrap_or(Json::Null),
        );
        return Ok(Some(out));
    }
    p.snapshot()?;
    let clip = p.clip_mut(&id)?;
    let mut grade = match clip.get("grade") {
        Some(g) if g.as_obj().is_some() => g.clone(),
        _ => Json::obj(),
    };
    for k in &patch {
        let mut v = f
            .value(k)
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|n| n.is_finite())
            .ok_or_else(|| LogicError::usage(format!("--{} needs a number", k)))?;
        v = match k.as_str() {
            "brightness" | "shadows" | "highlights" => v.clamp(-1.0, 1.0),
            "contrast" | "saturation" => {
                if v < 0.0 {
                    return Err(LogicError::invalid(format!("--{} must be >= 0", k)));
                }
                v
            }
            "gamma" => {
                if v <= 0.0 {
                    return Err(LogicError::invalid("--gamma must be > 0"));
                }
                v
            }
            "temperature" | "tint" => v.clamp(-100.0, 100.0),
            _ => v,
        };
        grade.set(k, Json::num(v));
    }
    clip.set("grade", grade);
    p.save()?;
    let (index, clip) = p.find_clip(&id).expect("saved clip");
    let mut out = Json::obj();
    out.set("clip", Json::Int(index as i64 + 1));
    out.set("id", Json::str(id));
    out.set("grade", clip.get("grade").cloned().unwrap_or(Json::Null));
    Ok(Some(out))
}

fn render_cmd(f: &Flags, rest: &[String]) -> Result<Option<Json>> {
    f.rejects_unknown(&["out", "time", "range", "fit", "progress", "force", "plan", "codec"])?;
    let p = project_from_flags(f)?;
    let out = f
        .value("out")
        .map(|s| s.to_string())
        .or_else(|| rest.first().cloned())
        .unwrap_or_else(|| "out.apng".to_string());
    let opts = limit_options(f)?;
    let info = limits::SystemInfo::detect();
    let plan = limits::plan(&info, &opts)?;

    // --time selects one still frame; --range selects a span for animations and
    // audio. Reject the nonsensical combination instead of silently ignoring it.
    let still = crate::render::target_is_still(&out)?;
    if f.value("time").is_some() && !still {
        return Err(LogicError::usage(
            "--time is only for a single image output (png/jpg/bmp/ppm)",
        ));
    }
    if f.value("range").is_some() && still {
        return Err(LogicError::usage(
            "--range is for animations and wav; use --time for a still image",
        ));
    }
    let mut render_opts = crate::render::RenderOptions::from_flags(&out);
    if let Some(v) = f.value("time") {
        render_opts.time = parse_time(v)?;
    }
    if let Some(v) = f.value("range") {
        let (from, to) = crate::render::parse_range(v)?;
        render_opts.from = from;
        render_opts.to = to;
    }
    if let Some(v) = f.value("fit") {
        render_opts.fit = crate::media::Fit::parse(v)?;
    }
    if let Some(v) = f.value("codec") {
        render_opts.mjpeg = match v.to_ascii_lowercase().as_str() {
            "rgb" | "raw" => false,
            "mjpeg" | "mjpg" => true,
            other => {
                return Err(LogicError::usage(format!(
                    "unknown codec \"{}\" (rgb|mjpeg)",
                    other
                )))
            }
        };
    }
    render_opts.overwrite = f.has("force");

    if f.has("dry-run") || f.has("plan") {
        let mut plan_json = Json::obj();
        plan_json.set("project", Json::str(p.file.to_string_lossy().to_string()));
        plan_json.set("output", Json::str(out.clone()));
        plan_json.set("width", Json::num(p.width()));
        plan_json.set("height", Json::num(p.height()));
        plan_json.set("fps", Json::num(p.fps()));
        plan_json.set("duration", Json::num(p.duration()));
        plan_json.set(
            "frames",
            Json::Int((p.duration() * p.fps()).round() as i64),
        );
        plan_json.set("fit", Json::str(format!("{:?}", render_opts.fit).to_ascii_lowercase()));
        plan_json.set("codec", Json::str(if render_opts.mjpeg { "mjpeg" } else { "rgb" }));
        plan_json.set("limits", plan.to_json());
        plan_json.set("clips", Json::Arr(p.with_starts()));
        return Ok(Some(plan_json));
    }

    // The limiter applies to this process; every value is reported.
    let applied = limits::apply(&plan);
    let report = crate::render::render(&p, &render_opts, &plan, f.has("progress"))?;
    let mut out_json = report.to_json();
    out_json.set("limits", plan.to_json());
    out_json.set("applied", applied);
    Ok(Some(out_json))
}

fn jobs_cmd(f: &Flags, rest: &[String]) -> Result<Option<Json>> {
    let p = project_from_flags(f).ok();
    let state = p
        .as_ref()
        .map(|p| p.dir.join(project::STATE_DIR))
        .unwrap_or_else(|| PathBuf::from(project::STATE_DIR));
    let j = Journal::new(&state);
    let sub = rest.first().map(|s| s.as_str()).unwrap_or("list");
    match sub {
        "list" => {
            let recovered = j.recover();
            let mut out = Json::obj();
            out.set(
                "jobs",
                Json::Arr(j.list().iter().map(journal::job_summary).collect()),
            );
            out.set(
                "recovered",
                Json::Arr(recovered.into_iter().map(Json::str).collect()),
            );
            Ok(Some(out))
        }
        "show" => {
            let id = rest
                .get(1)
                .ok_or_else(|| LogicError::usage("jobs show needs an id"))?;
            Ok(Some(j.load(id)?))
        }
        "recover" => Ok(Some(Json::Arr(
            j.recover().into_iter().map(Json::str).collect(),
        ))),
        "resume" => {
            let id = rest
                .get(1)
                .ok_or_else(|| LogicError::usage("jobs resume needs an id"))?;
            j.recover();
            let job = j.load(id)?;
            if matches!(job.get("status").and_then(|v| v.as_str()), Some("done")) {
                return Err(LogicError::conflict("job is already done"));
            }
            if job.get("kind").and_then(|v| v.as_str()) != Some("render") {
                return Err(LogicError::invalid("only render jobs can be resumed"));
            }
            let p = project_from_flags(f)?;
            let plan = job
                .get("plan")
                .ok_or_else(|| LogicError::invalid("job has no plan"))?;
            let out = plan
                .get("output")
                .and_then(|v| v.as_str())
                .ok_or_else(|| LogicError::invalid("job plan has no output"))?;
            let mut ro = crate::render::RenderOptions::from_flags(out);
            ro.from = plan.get("from").and_then(|v| v.as_f64()).unwrap_or(0.0);
            ro.to = plan.get("to").and_then(|v| v.as_f64()).unwrap_or(f64::NAN);
            ro.fit = plan
                .get("fit")
                .and_then(|v| v.as_str())
                .and_then(|s| crate::media::Fit::parse(s).ok())
                .unwrap_or(crate::media::Fit::Contain);
            ro.mjpeg = plan.get("codec").and_then(|v| v.as_str()) == Some("mjpeg");
            // Resume always rebuilds the target from the surviving frame cache.
            ro.overwrite = true;
            let opts = limit_options(f)?;
            let info = limits::SystemInfo::detect();
            let lp = limits::plan(&info, &opts)?;
            let report = crate::render::render(&p, &ro, &lp, f.has("progress"))?;
            let mut out_json = report.to_json();
            out_json.set("resumedFrom", Json::str(id.clone()));
            out_json.set("limits", lp.to_json());
            Ok(Some(out_json))
        }
        "delete" => {
            let id = rest
                .get(1)
                .ok_or_else(|| LogicError::usage("jobs delete needs an id"))?;
            j.delete(id)?;
            Ok(Some(Json::str("deleted")))
        }
        "prune" => {
            let keep = f
                .value("keep")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(7 * 24 * 3600);
            let n = j.prune(keep);
            let mut out = Json::obj();
            out.set("removed", Json::Int(n as i64));
            Ok(Some(out))
        }
        other => Err(LogicError::usage(format!(
            "unknown jobs subcommand \"{}\" (list|show|resume|delete|prune|recover)",
            other
        ))),
    }
}

/// One-line status used by main for non-JSON callers.
#[allow(dead_code)]
pub fn describe(job: &Json) -> String {
    let s = journal::job_summary(job);
    let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let kind = s.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let status = s.get("status").and_then(|v| v.as_str()).unwrap_or("");
    let pct = s.get("percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
    format!("{} {} {} {:.0}%", id, kind, status, pct)
}

#[allow(dead_code)]
fn state_of(j: &mut Json, st: Status) {
    j.set("status", Json::str(st.as_str()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_parsing() {
        let args: Vec<String> = ["add", "--duration", "2.5", "--src=a.png", "--json"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let f = Flags::parse(&args).unwrap();
        assert_eq!(f.positionals, vec!["add"]);
        assert_eq!(f.value("duration"), Some("2.5"));
        assert_eq!(f.value("src"), Some("a.png"));
        assert!(f.has("json"));
    }

    #[test]
    fn unknown_flag_rejected() {
        let args: Vec<String> = ["init", "--bogus", "1"].iter().map(|s| s.to_string()).collect();
        let f = Flags::parse(&args).unwrap();
        assert!(f.rejects_unknown(&["name"]).is_err());
    }

    #[test]
    fn missing_values_rejected() {
        let args: Vec<String> = ["add"].iter().map(|s| s.to_string()).collect();
        let f = Flags::parse(&args).unwrap();
        assert!(f.required("duration").is_err());
    }
}
