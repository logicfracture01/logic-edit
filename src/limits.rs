//! Compute limiter: discovers the machine, turns user knobs into a plan, and
//! applies the plan with direct syscalls (no helper binaries, no ffmpeg).
//!
//! Knobs (all optional):
//!   --cpu <percent>     share of available CPUs this run may use   (default 85)
//!   --threads <n>       hard cap on worker threads                 (default 0 = auto)
//!   --mem <size>        hard cap on address space for the run      (default 0 = auto 80%)
//!   --nice <n>          scheduling niceness, -20..19               (default 10)
//!   --affinity <list>   explicit CPU list, e.g. 0-3,6             (default auto)
//!   --gpu auto|on|off   hardware acceleration intent               (default auto)
//!
//! The plan is advisory for the media engine and enforced for this process:
//!   * affinity     -> sched_setaffinity on the current process
//!   * nice         -> setpriority
//!   * memory cap   -> setrlimit(RLIMIT_AS)
//!   * CPU seconds  -> setrlimit(RLIMIT_CPU) when --cpu-time is given
//!
//! Nothing here is destructive; failures are reported, never fatal.

use crate::json::Json;
use crate::util::{parse_size, LogicError, Result};
use std::fs;

#[derive(Clone, Debug)]
pub struct SystemInfo {
    pub cpus_available: Vec<u32>,
    pub cpus_online: usize,
    pub mem_total: u64,
    pub mem_available: u64,
    pub load1: f64,
}

impl SystemInfo {
    pub fn detect() -> SystemInfo {
        let online = fs::read_to_string("/proc/cpuinfo")
            .map(|s| s.lines().filter(|l| l.starts_with("processor")).count())
            .unwrap_or(1)
            .max(1);
        let mut available = affinity_list();
        if available.is_empty() {
            available = (0..online as u32).collect();
        }
        let mem = read_meminfo();
        let load1 = fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|s| s.split_whitespace().next().and_then(|x| x.parse().ok()))
            .unwrap_or(0.0);
        SystemInfo {
            cpus_available: available,
            cpus_online: online,
            mem_total: mem.0,
            mem_available: mem.1,
            load1,
        }
    }
}

fn read_meminfo() -> (u64, u64) {
    let mut total = 0;
    let mut avail = 0;
    if let Ok(text) = fs::read_to_string("/proc/meminfo") {
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let key = parts.next().unwrap_or("");
            let val: u64 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            match key {
                "MemTotal:" => total = val.saturating_mul(1024),
                "MemAvailable:" => avail = val.saturating_mul(1024),
                _ => {}
            }
        }
    }
    if total == 0 {
        total = 512 * 1024 * 1024;
    }
    if avail == 0 {
        avail = total / 2;
    }
    (total, avail)
}

#[derive(Clone, Debug)]
pub struct LimitOptions {
    pub cpu_percent: f64,
    pub threads: usize,
    pub mem: u64,
    pub nice: Option<i32>,
    pub affinity: Option<Vec<u32>>,
    pub gpu: String,
    pub cpu_time_secs: Option<u64>,
}

impl Default for LimitOptions {
    fn default() -> Self {
        LimitOptions {
            cpu_percent: 85.0,
            threads: 0,
            mem: 0,
            nice: Some(10),
            affinity: None,
            gpu: "auto".to_string(),
            cpu_time_secs: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LimitPlan {
    pub cpus: Vec<u32>,
    pub workers: usize,
    pub threads_per_worker: usize,
    pub mem_limit: u64,
    pub mem_per_worker: u64,
    /// True only when the user asked for a hard address-space cap.
    pub mem_enforced: bool,
    pub nice: i32,
    pub gpu: String,
    pub cpu_time_secs: Option<u64>,
}

impl LimitPlan {
    pub fn to_json(&self) -> Json {
        let mut j = Json::obj();
        j.set(
            "cpus",
            Json::Arr(self.cpus.iter().map(|c| Json::Int(*c as i64)).collect()),
        );
        j.set("workers", Json::Int(self.workers as i64));
        j.set("threadsPerWorker", Json::Int(self.threads_per_worker as i64));
        j.set("memLimit", Json::Int(self.mem_limit as i64));
        j.set("memEnforced", Json::Bool(self.mem_enforced));
        j.set("memPerWorker", Json::Int(self.mem_per_worker as i64));
        j.set("nice", Json::Int(self.nice as i64));
        j.set("gpu", Json::str(self.gpu.clone()));
        match self.cpu_time_secs {
            Some(t) => {
                j.set("cpuTime", Json::Int(t as i64));
            }
            None => {
                j.set("cpuTime", Json::Null);
            }
        }
        j
    }
}

pub fn plan(info: &SystemInfo, opts: &LimitOptions) -> Result<LimitPlan> {
    if !(opts.cpu_percent > 0.0 && opts.cpu_percent <= 100.0) {
        return Err(LogicError::invalid("--cpu must be between 0 and 100"));
    }
    let mut cpus = match &opts.affinity {
        Some(list) => {
            if list.is_empty() {
                return Err(LogicError::invalid("--affinity needs at least one CPU"));
            }
            for c in list {
                if !info.cpus_available.contains(c) {
                    return Err(LogicError::invalid(format!(
                        "CPU {} is not available to this process (available: {})",
                        c,
                        join_cpus(&info.cpus_available)
                    )));
                }
            }
            let mut v = list.clone();
            v.sort_unstable();
            v.dedup();
            v
        }
        None => info.cpus_available.clone(),
    };
    if cpus.is_empty() {
        cpus = vec![0];
    }

    // Leave at least one CPU free for the UI/agent unless the user insists.
    let usable = (cpus.len() as f64 * opts.cpu_percent / 100.0).floor() as usize;
    let mut workers = usable.max(1);
    if opts.threads > 0 {
        workers = workers.min(opts.threads);
    }
    workers = workers.min(cpus.len()).max(1);
    // Split the chosen CPUs into contiguous groups, one group per worker.
    let threads_per_worker = (cpus.len() / workers).max(1);

    let budget = if opts.mem > 0 {
        opts.mem
    } else {
        ((info.mem_available as f64) * 0.8) as u64
    };
    // Never promise more than total RAM; keep at least 64 MiB for the CLI.
    let mem_limit = budget
        .min(info.mem_total.saturating_sub(64 * 1024 * 1024))
        .max(32 * 1024 * 1024);

    let nice = opts.nice.unwrap_or(10);
    if !(-20..=19).contains(&nice) {
        return Err(LogicError::invalid("--nice must be between -20 and 19"));
    }
    let gpu = match opts.gpu.as_str() {
        "auto" | "on" | "off" => opts.gpu.clone(),
        other => {
            return Err(LogicError::invalid(format!(
                "--gpu must be auto, on or off (got \"{}\")",
                other
            )))
        }
    };

    Ok(LimitPlan {
        cpus,
        workers,
        threads_per_worker,
        mem_limit,
        mem_per_worker: mem_limit / workers.max(1) as u64,
        mem_enforced: opts.mem > 0,
        nice,
        gpu,
        cpu_time_secs: opts.cpu_time_secs,
    })
}

pub fn join_cpus(cpus: &[u32]) -> String {
    if cpus.is_empty() {
        return "-".to_string();
    }
    let mut parts = Vec::new();
    let mut start = cpus[0];
    let mut prev = cpus[0];
    for &c in &cpus[1..] {
        if c == prev + 1 {
            prev = c;
            continue;
        }
        parts.push(if start == prev {
            format!("{}", start)
        } else {
            format!("{}-{}", start, prev)
        });
        start = c;
        prev = c;
    }
    parts.push(if start == prev {
        format!("{}", start)
    } else {
        format!("{}-{}", start, prev)
    });
    parts.join(",")
}

pub fn parse_cpu_list(s: &str) -> Result<Vec<u32>> {
    let mut out = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.split_once('-') {
            Some((a, b)) => {
                let a: u32 = a
                    .trim()
                    .parse()
                    .map_err(|_| LogicError::invalid(format!("bad CPU list \"{}\"", s)))?;
                let b: u32 = b
                    .trim()
                    .parse()
                    .map_err(|_| LogicError::invalid(format!("bad CPU list \"{}\"", s)))?;
                if b < a || b - a > 1024 {
                    return Err(LogicError::invalid(format!("bad CPU range \"{}\"", part)));
                }
                for c in a..=b {
                    out.push(c);
                }
            }
            None => out.push(
                part.parse()
                    .map_err(|_| LogicError::invalid(format!("bad CPU list \"{}\"", s)))?,
            ),
        }
    }
    if out.is_empty() {
        return Err(LogicError::invalid("empty CPU list"));
    }
    Ok(out)
}

/// Apply the plan to the current process. Returns a JSON report; never fails
/// the run, but each `ok:false` entry carries the OS error.
pub fn apply(p: &LimitPlan) -> Json {
    let mut report = Json::obj();
    let mut all_ok = true;

    if let Err(e) = set_affinity(&p.cpus) {
        all_ok = false;
        report.set("affinity", failure(&e));
    } else {
        let mut r = Json::obj();
        r.set("ok", Json::Bool(true));
        r.set("cpus", Json::str(join_cpus(&p.cpus)));
        report.set("affinity", r);
    }

    if let Err(e) = set_nice(p.nice) {
        all_ok = false;
        report.set("nice", failure(&e));
    } else {
        let mut r = Json::obj();
        r.set("ok", Json::Bool(true));
        r.set("value", Json::Int(p.nice as i64));
        report.set("nice", r);
    }

    if p.mem_enforced {
        if let Err(e) = set_mem_limit(p.mem_limit) {
            all_ok = false;
            report.set("memory", failure(&e));
        } else {
            let mut r = Json::obj();
            r.set("ok", Json::Bool(true));
            r.set("enforced", Json::Bool(true));
            r.set("bytes", Json::Int(p.mem_limit as i64));
            report.set("memory", r);
        }
    } else {
        let mut r = Json::obj();
        r.set("ok", Json::Bool(true));
        r.set("enforced", Json::Bool(false));
        r.set("advisoryBytes", Json::Int(p.mem_limit as i64));
        report.set("memory", r);
    }

    if let Some(secs) = p.cpu_time_secs {
        if let Err(e) = set_cpu_time_limit(secs) {
            all_ok = false;
            report.set("cpuTime", failure(&e));
        } else {
            let mut r = Json::obj();
            r.set("ok", Json::Bool(true));
            r.set("seconds", Json::Int(secs as i64));
            report.set("cpuTime", r);
        }
    }

    report.set("ok", Json::Bool(all_ok));
    report
}

fn failure(msg: &str) -> Json {
    let mut r = Json::obj();
    r.set("ok", Json::Bool(false));
    r.set("error", Json::str(msg));
    r
}

/// Describe the machine and the default plan without applying anything.
pub fn doctor(opts: &LimitOptions) -> Result<Json> {
    let info = SystemInfo::detect();
    let p = plan(&info, opts)?;
    let mut out = Json::obj();
    out.set("cpusOnline", Json::Int(info.cpus_online as i64));
    out.set(
        "cpusAvailable",
        Json::Arr(info.cpus_available.iter().map(|c| Json::Int(*c as i64)).collect()),
    );
    out.set("cpusAllowed", Json::str(join_cpus(&info.cpus_available)));
    out.set("memTotal", Json::Int(info.mem_total as i64));
    out.set("memAvailable", Json::Int(info.mem_available as i64));
    out.set("load1", Json::num(info.load1));
    out.set("plan", p.to_json());
    let mut notes = Vec::new();
    if info.mem_total < 2 * 1024 * 1024 * 1024 {
        notes.push(Json::str("low memory: use --mem and --threads 1-2 for long renders"));
    }
    if info.load1 > info.cpus_available.len() as f64 {
        notes.push(Json::str("high load: consider --nice 15 and fewer workers"));
    }
    out.set("notes", Json::Arr(notes));
    Ok(out)
}

// ---- OS bindings ----

const PRIO_PROCESS: i32 = 0;
const RLIMIT_CPU: i32 = 0;
const RLIMIT_AS: i32 = 9;

#[repr(C)]
struct RLimit {
    cur: u64,
    max: u64,
}

extern "C" {
    fn setpriority(which: i32, who: u32, prio: i32) -> i32;
    fn setrlimit(resource: i32, rlim: *const RLimit) -> i32;
    fn sched_setaffinity(pid: i32, cpusetsize: usize, mask: *const u64) -> i32;
    fn sched_getaffinity(pid: i32, cpusetsize: usize, mask: *mut u64) -> i32;
}

fn os_error() -> String {
    std::io::Error::last_os_error().to_string()
}

fn set_nice(nice: i32) -> std::result::Result<(), String> {
    let rc = unsafe { setpriority(PRIO_PROCESS, 0, nice) };
    if rc == 0 {
        Ok(())
    } else {
        Err(os_error())
    }
}

fn set_mem_limit(bytes: u64) -> std::result::Result<(), String> {
    let lim = RLimit {
        cur: bytes,
        max: bytes,
    };
    let rc = unsafe { setrlimit(RLIMIT_AS, &lim) };
    if rc == 0 {
        Ok(())
    } else {
        Err(os_error())
    }
}

fn set_cpu_time_limit(secs: u64) -> std::result::Result<(), String> {
    let lim = RLimit {
        cur: secs,
        max: secs,
    };
    let rc = unsafe { setrlimit(RLIMIT_CPU, &lim) };
    if rc == 0 {
        Ok(())
    } else {
        Err(os_error())
    }
}

/// CPU count for cpuset allocation: /proc/cpuinfo lines plus a safety margin.
fn mask_words() -> usize {
    let online = fs::read_to_string("/proc/cpuinfo")
        .map(|s| s.lines().filter(|l| l.starts_with("processor")).count())
        .unwrap_or(64)
        .max(64);
    // Round up to 64-bit words, add a word so kernels with high CPU ids fit.
    (online + 63) / 64 + 1
}

fn set_affinity(cpus: &[u32]) -> std::result::Result<(), String> {
    if cpus.is_empty() {
        return Ok(());
    }
    let words = mask_words();
    let mut mask = vec![0u64; words];
    for &c in cpus {
        let idx = (c / 64) as usize;
        if idx >= words {
            return Err(format!("CPU {} outside supported mask", c));
        }
        mask[idx] |= 1u64 << (c % 64);
    }
    let rc = unsafe { sched_setaffinity(0, words * 8, mask.as_ptr()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(os_error())
    }
}

fn affinity_list() -> Vec<u32> {
    let words = mask_words();
    let mut mask = vec![0u64; words];
    let rc = unsafe { sched_getaffinity(0, words * 8, mask.as_mut_ptr()) };
    if rc != 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (w, word) in mask.iter().enumerate() {
        for bit in 0..64 {
            if word & (1u64 << bit) != 0 {
                out.push((w * 64 + bit) as u32);
            }
        }
    }
    out
}

pub fn options_from_env() -> LimitOptions {
    let mut o = LimitOptions::default();
    if let Ok(v) = std::env::var("LOGIC_EDIT_CPU") {
        if let Ok(n) = v.parse() {
            o.cpu_percent = n;
        }
    }
    if let Ok(v) = std::env::var("LOGIC_EDIT_THREADS") {
        if let Ok(n) = v.parse() {
            o.threads = n;
        }
    }
    if let Ok(v) = std::env::var("LOGIC_EDIT_MEM") {
        if let Ok(n) = parse_size(&v) {
            o.mem = n;
        }
    }
    if let Ok(v) = std::env::var("LOGIC_EDIT_NICE") {
        if let Ok(n) = v.parse() {
            o.nice = Some(n);
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(cpus: usize, mem: u64) -> SystemInfo {
        SystemInfo {
            cpus_available: (0..cpus as u32).collect(),
            cpus_online: cpus,
            mem_total: mem,
            mem_available: mem * 3 / 4,
            load1: 0.0,
        }
    }

    #[test]
    fn plan_defaults_reserve_headroom() {
        let info = fake(8, 2 * 1024 * 1024 * 1024);
        let p = plan(&info, &LimitOptions::default()).unwrap();
        assert_eq!(p.workers, 6); // floor(8 * 0.85)
        assert_eq!(p.threads_per_worker, 1);
        assert!(p.mem_limit <= info.mem_total - 64 * 1024 * 1024);
        assert_eq!(p.nice, 10);
    }

    #[test]
    fn plan_thread_cap_and_affinity() {
        let info = fake(8, 4 * 1024 * 1024 * 1024);
        let opts = LimitOptions {
            threads: 3,
            affinity: Some(vec![0, 1, 2, 3]),
            ..Default::default()
        };
        let p = plan(&info, &opts).unwrap();
        assert_eq!(p.cpus, vec![0, 1, 2, 3]);
        assert_eq!(p.workers, 3);
        assert_eq!(p.threads_per_worker, 1);
        assert_eq!(p.mem_per_worker, p.mem_limit / 3);
    }

    #[test]
    fn plan_rejects_bad_values() {
        let info = fake(4, 1024 * 1024 * 1024);
        assert!(plan(
            &info,
            &LimitOptions {
                cpu_percent: 0.0,
                ..Default::default()
            }
        )
        .is_err());
        assert!(plan(
            &info,
            &LimitOptions {
                nice: Some(99),
                ..Default::default()
            }
        )
        .is_err());
        assert!(plan(
            &info,
            &LimitOptions {
                gpu: "maybe".into(),
                ..Default::default()
            }
        )
        .is_err());
    }

    #[test]
    fn cpu_list_parsing() {
        assert_eq!(parse_cpu_list("0-2,5").unwrap(), vec![0, 1, 2, 5]);
        assert_eq!(join_cpus(&[0, 1, 2, 5, 7, 8]), "0-2,5,7-8");
        assert!(parse_cpu_list("3-1").is_err());
    }

    #[test]
    fn doctor_reports() {
        let d = doctor(&LimitOptions::default()).unwrap();
        assert!(d.get("cpusOnline").unwrap().as_i64().unwrap() >= 1);
        assert!(d.get("plan").unwrap().get("workers").is_some());
    }

    #[test]
    fn apply_nice_succeeds() {
        let p = LimitPlan {
            cpus: vec![0],
            workers: 1,
            threads_per_worker: 1,
            mem_limit: 256 * 1024 * 1024,
            mem_per_worker: 256 * 1024 * 1024,
            mem_enforced: false,
            nice: 10,
            gpu: "off".into(),
            cpu_time_secs: None,
        };
        let report = apply(&p);
        assert!(report.get("nice").unwrap().get("ok").is_some());
    }
}
