//! Crash-safe job journal.
//!
//! Every long operation (render, queue, batch export) is a job with named
//! steps. Each transition is fsync-ish: the whole job record is written to a
//! temp file and renamed over the previous record, so a power cut leaves
//! either the old record or the new one, never a torn JSON file.
//!
//! Resume rules:
//!   * `running` job whose PID is gone  -> `interrupted` on load.
//!   * `interrupted` / `running` job can be resumed; `done` steps are skipped.
//!   * a `running` step with a declared output that exists intact is adopted
//!     instead of re-run (idempotent step outputs).
//!
//! The journal never trusts wall-clock time alone: PID liveness plus the
//! process start time stored in /proc/<pid>/stat guards against PID reuse.

use crate::json::{self, Json};
use crate::util::{iso_now, short_id, LogicError, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const JOURNAL_VERSION: i64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pending,
    Running,
    Done,
    Failed,
    #[allow(dead_code)]
    Skipped,
    Interrupted,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Running => "running",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Skipped => "skipped",
            Status::Interrupted => "interrupted",
        }
    }
    #[allow(dead_code)]
    pub fn parse(s: &str) -> Option<Status> {
        Some(match s {
            "pending" => Status::Pending,
            "running" => Status::Running,
            "done" => Status::Done,
            "failed" => Status::Failed,
            "skipped" => Status::Skipped,
            "interrupted" => Status::Interrupted,
            _ => return None,
        })
    }
}

pub struct Journal {
    pub dir: PathBuf,
}

impl Journal {
    pub fn new(state_dir: &Path) -> Journal {
        Journal {
            dir: state_dir.join("jobs"),
        }
    }

    pub fn ensure(&self) -> Result<()> {
        fs::create_dir_all(&self.dir).map_err(|e| LogicError::io(format!("jobs dir: {}", e)))
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        // Job ids come from the CLI for show/resume/delete. Reject separators
        // and dots so an id can never address a file outside the jobs dir.
        if id.is_empty()
            || id.len() > 128
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(LogicError::invalid(format!("invalid job id \"{}\"", id)));
        }
        Ok(self.dir.join(format!("{}.json", id)))
    }

    /// Create a job with an ordered list of step names.
    pub fn create(&self, kind: &str, plan: Json, steps: &[&str]) -> Result<Json> {
        self.ensure()?;
        let now = iso_now();
        let mut job = Json::obj();
        job.set("version", Json::Int(JOURNAL_VERSION));
        job.set("id", Json::str(short_id()));
        job.set("kind", Json::str(kind));
        job.set("status", Json::str(Status::Pending.as_str()));
        job.set("created", Json::str(now.clone()));
        job.set("updated", Json::str(now));
        job.set("pid", Json::Int(std::process::id() as i64));
        job.set("pid_start", Json::Int(proc_start_time(std::process::id()) as i64));
        job.set("plan", plan);
        job.set("attempts", Json::Int(0));
        job.set("steps", Json::Arr(Vec::new()));
        job.set("error", Json::Null);
        job.set("result", Json::Null);
        let mut arr = Vec::new();
        for name in steps {
            arr.push(new_step(name));
        }
        job.set("steps", Json::Arr(arr));
        self.write(&job)?;
        Ok(job)
    }

    pub fn load(&self, id: &str) -> Result<Json> {
        let path = self.path(id)?;
        let raw = fs::read_to_string(&path)
            .map_err(|e| LogicError::not_found(format!("no job \"{}\": {}", id, e)))?;
        let job = json::parse(&raw)
            .map_err(|e| LogicError::invalid(format!("job \"{}\" is corrupt: {}", id, e)))?;
        Ok(job)
    }

    pub fn write(&self, job: &Json) -> Result<()> {
        let id = job.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if id.is_empty() {
            return Err(LogicError::invalid("job has no id"));
        }
        self.ensure()?;
        let path = self.path(id)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, job.pretty()).map_err(|e| LogicError::io(format!("job write: {}", e)))?;
        fs::rename(&tmp, &path).map_err(|e| LogicError::io(format!("job commit: {}", e)))?;
        Ok(())
    }

    pub fn list(&self) -> Vec<Json> {
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(raw) = fs::read_to_string(&p) {
                    if let Ok(job) = json::parse(&raw) {
                        out.push(job);
                    }
                }
            }
        }
        out.sort_by(|a, b| {
            let ka = a.get("created").and_then(|v| v.as_str()).unwrap_or("");
            let kb = b.get("created").and_then(|v| v.as_str()).unwrap_or("");
            ka.cmp(kb)
        });
        out
    }

    /// Mark running jobs with dead PIDs as interrupted. Returns affected ids.
    pub fn recover(&self) -> Vec<String> {
        let mut affected = Vec::new();
        for mut job in self.list() {
            if job.get("status").and_then(|v| v.as_str()) != Some("running") {
                continue;
            }
            let pid = job.get("pid").and_then(|v| v.as_i64()).unwrap_or(0) as u32;
            let start = job.get("pid_start").and_then(|v| v.as_i64()).unwrap_or(0) as u64;
            if !process_alive(pid, start) {
                let id = job.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                job.set("status", Json::str(Status::Interrupted.as_str()));
                job.set("updated", Json::str(iso_now()));
                for step in job
                    .get_mut("steps")
                    .and_then(|v| v.as_arr_mut())
                    .into_iter()
                    .flatten()
                {
                    if step.get("status").and_then(|v| v.as_str()) == Some("running") {
                        step.set("status", Json::str(Status::Interrupted.as_str()));
                        step.set("finished", Json::str(iso_now()));
                    }
                }
                let _ = self.write(&job);
                affected.push(id);
            }
        }
        affected
    }

    /// Begin (or resume) a job: sets running, adopts intact step outputs.
    pub fn start(&self, id: &str) -> Result<Json> {
        let mut job = self.load(id)?;
        job.set("status", Json::str(Status::Running.as_str()));
        job.set("updated", Json::str(iso_now()));
        job.set("pid", Json::Int(std::process::id() as i64));
        job.set("pid_start", Json::Int(proc_start_time(std::process::id()) as i64));
        let attempts = job.get("attempts").and_then(|v| v.as_i64()).unwrap_or(0);
        job.set("attempts", Json::Int(attempts + 1));
        if let Some(steps) = job.get_mut("steps").and_then(|v| v.as_arr_mut()) {
            for step in steps.iter_mut() {
                let st = step.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if st == Status::Running.as_str() || st == Status::Interrupted.as_str() {
                    let intact = step_output_intact(step);
                    step.set(
                        "status",
                        Json::str(if intact { Status::Done.as_str() } else { Status::Pending.as_str() }),
                    );
                    if intact {
                        step.set("finished", Json::str(iso_now()));
                        step.set("adopted", Json::Bool(true));
                    }
                }
            }
        }
        self.write(&job)?;
        Ok(job)
    }

    /// Next step name to execute, if any.
    #[allow(dead_code)]
    pub fn next_step(job: &Json) -> Option<(usize, String, Json)> {
        let steps = job.get("steps")?.as_arr()?;
        for (i, step) in steps.iter().enumerate() {
            let st = step.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if st == Status::Pending.as_str() || st == Status::Interrupted.as_str() {
                return Some((
                    i,
                    step.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    step.clone(),
                ));
            }
        }
        None
    }

    pub fn mark_step(&self, id: &str, index: usize, status: Status, output: Option<&str>, error: Option<&str>) -> Result<Json> {
        let mut job = self.load(id)?;
        {
            let steps = job
                .get_mut("steps")
                .and_then(|v| v.as_arr_mut())
                .ok_or_else(|| LogicError::invalid("job has no steps"))?;
            let step = steps
                .get_mut(index)
                .ok_or_else(|| LogicError::invalid(format!("no step {}", index)))?;
            step.set("status", Json::str(status.as_str()));
            step.set("updated", Json::str(iso_now()));
            if status == Status::Running {
                step.set("started", Json::str(iso_now()));
            } else {
                step.set("finished", Json::str(iso_now()));
            }
            if let Some(o) = output {
                step.set("output", Json::str(o));
            }
            if let Some(e) = error {
                step.set("error", Json::str(e));
            }
            let attempts = step.get("attempts").and_then(|v| v.as_i64()).unwrap_or(0);
            if status == Status::Running {
                step.set("attempts", Json::Int(attempts + 1));
            }
        }
        job.set("updated", Json::str(iso_now()));
        self.write(&job)?;
        Ok(job)
    }

    pub fn finish(&self, id: &str, status: Status, result: Option<Json>, error: Option<&str>) -> Result<Json> {
        let mut job = self.load(id)?;
        job.set("status", Json::str(status.as_str()));
        job.set("updated", Json::str(iso_now()));
        job.set("finished", Json::str(iso_now()));
        if let Some(r) = result {
            job.set("result", r);
        }
        match error {
            Some(e) => job.set("error", Json::str(e)),
            None => job.set("error", Json::Null),
        };
        self.write(&job)?;
        Ok(job)
    }

    /// Fail a job and every step that had not finished. Used when a render
    /// exits with an error, so no step is left stuck in `running`.
    pub fn abort(&self, id: &str, error: &str) -> Result<Json> {
        let mut job = self.load(id)?;
        if let Some(steps) = job.get_mut("steps").and_then(|v| v.as_arr_mut()) {
            for step in steps.iter_mut() {
                let st = step.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if st == Status::Pending.as_str() || st == Status::Running.as_str() {
                    step.set("status", Json::str(Status::Failed.as_str()));
                    step.set("finished", Json::str(iso_now()));
                    step.set("error", Json::str(error));
                }
            }
        }
        let now = iso_now();
        job.set("status", Json::str(Status::Failed.as_str()));
        job.set("updated", Json::str(now.clone()));
        job.set("finished", Json::str(now));
        job.set("error", Json::str(error));
        self.write(&job)?;
        Ok(job)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let path = self.path(id)?;
        fs::remove_file(path)
            .map_err(|e| LogicError::not_found(format!("no job \"{}\": {}", id, e)))
    }

    /// Remove finished jobs older than `keep` seconds.
    pub fn prune(&self, keep_secs: i64) -> usize {
        let now = now_secs();
        let mut removed = 0;
        for job in self.list() {
            let status = job.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if !matches!(status, "done" | "failed" | "skipped") {
                continue;
            }
            let finished = job
                .get("finished")
                .and_then(|v| v.as_str())
                .and_then(crate::util::parse_iso_secs)
                .unwrap_or(now);
            if now - finished > keep_secs {
                if let Some(id) = job.get("id").and_then(|v| v.as_str()) {
                    if self.delete(id).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
        removed
    }
}

fn new_step(name: &str) -> Json {
    let mut step = Json::obj();
    step.set("name", Json::str(name));
    step.set("status", Json::str(Status::Pending.as_str()));
    step.set("attempts", Json::Int(0));
    step.set("output", Json::Null);
    step.set("error", Json::Null);
    step.set("adopted", Json::Bool(false));
    step
}

fn step_output_intact(step: &Json) -> bool {
    let Some(out) = step.get("output").and_then(|v| v.as_str()) else {
        return false;
    };
    if out.is_empty() {
        return false;
    }
    let path = Path::new(out);
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 {
        return false;
    }
    match step.get("min_bytes").and_then(|v| v.as_i64()) {
        Some(min) if (meta.len() as i64) < min => false,
        _ => true,
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Start time (clock ticks since boot) of a PID, or 0 when unavailable.
pub fn proc_start_time(pid: u32) -> u64 {
    let stat = match fs::read_to_string(format!("/proc/{}/stat", pid)) {
        Ok(s) => s,
        Err(_) => return 0,
    };
    // Field 22. The comm field may contain spaces, so split after the last ')'.
    let Some(pos) = stat.rfind(')') else { return 0 };
    let rest: Vec<&str> = stat[pos + 1..].split_whitespace().collect();
    // rest[0] is state (field 3); field 22 -> rest[19].
    rest.get(19).and_then(|s| s.parse().ok()).unwrap_or(0)
}

pub fn process_alive(pid: u32, start: u64) -> bool {
    if pid == 0 {
        return false;
    }
    let proc_dir = Path::new("/proc").join(pid.to_string());
    if !proc_dir.exists() {
        return false;
    }
    if start != 0 {
        let actual = proc_start_time(pid);
        if actual != 0 && actual != start {
            return false;
        }
    }
    true
}

pub fn job_summary(job: &Json) -> Json {
    let steps = job.get("steps").and_then(|v| v.as_arr());
    let mut done = 0;
    let mut failed = 0;
    let mut total = 0;
    for s in steps.into_iter().flatten() {
        total += 1;
        match s.get("status").and_then(|v| v.as_str()).unwrap_or("") {
            "done" | "skipped" => done += 1,
            "failed" => failed += 1,
            _ => {}
        }
    }
    let mut out = Json::obj();
    for key in ["id", "kind", "status", "created", "updated", "finished", "error"] {
        if let Some(v) = job.get(key) {
            out.set(key, v.clone());
        }
    }
    out.set("steps", Json::Int(total));
    out.set("done", Json::Int(done));
    out.set("failed", Json::Int(failed));
    out.set("percent", Json::num(if total == 0 { 0.0 } else { done as f64 * 100.0 / total as f64 }));
    out
}

/// A helper for callers that want to run a job's steps with a closure.
#[allow(dead_code)]
pub fn run_pending<F>(journal: &Journal, id: &str, mut run: F) -> Result<Json>
where
    F: FnMut(&str, &Json) -> Result<Option<String>>,
{
    let mut job = journal.start(id)?;
    while let Some((index, name, step)) = Journal::next_step(&job) {
        journal.mark_step(id, index, Status::Running, None, None)?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&name, &step)));
        match result {
            Ok(Ok(output)) => {
                job = journal.mark_step(id, index, Status::Done, output.as_deref(), None)?;
            }
            Ok(Err(e)) => {
                journal.mark_step(id, index, Status::Failed, None, Some(&e.message))?;
                return journal.finish(id, Status::Failed, None, Some(&e.message));
            }
            Err(_) => {
                journal.mark_step(id, index, Status::Failed, None, Some("panic in step"))?;
                return journal.finish(id, Status::Failed, None, Some("panic in step"));
            }
        }
    }
    journal.finish(id, Status::Done, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn tempdir() -> PathBuf {
        let n = N.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "le-journal-{}-{}-{}",
            std::process::id(),
            n,
            short_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn create_advance_finish() {
        let dir = tempdir();
        let j = Journal::new(&dir);
        let mut plan = Json::obj();
        plan.set("project", Json::str("/tmp/x"));
        let job = j.create("render", plan, &["a", "b"]).unwrap();
        let id = job.get("id").unwrap().as_str().unwrap().to_string();
        assert_eq!(j.list().len(), 1);

        let started = j.start(&id).unwrap();
        assert_eq!(started.get("attempts").unwrap().as_i64(), Some(1));
        let (i, name, _) = Journal::next_step(&started).unwrap();
        assert_eq!(name, "a");
        j.mark_step(&id, i, Status::Done, None, None).unwrap();
        let (i2, name2, _) = Journal::next_step(&j.load(&id).unwrap()).unwrap();
        assert_eq!(name2, "b");
        j.mark_step(&id, i2, Status::Done, None, None).unwrap();
        assert!(Journal::next_step(&j.load(&id).unwrap()).is_none());
        let done = j.finish(&id, Status::Done, None, None).unwrap();
        assert_eq!(done.get("status").unwrap().as_str(), Some("done"));
        assert_eq!(job_summary(&done).get("percent").unwrap().as_f64(), Some(100.0));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn recover_dead_pid() {
        let dir = tempdir();
        let j = Journal::new(&dir);
        let job = j.create("queue", Json::obj(), &["x"]).unwrap();
        let id = job.get("id").unwrap().as_str().unwrap().to_string();
        let mut running = j.start(&id).unwrap();
        running.set("pid", Json::Int(999_999));
        running.set("pid_start", Json::Int(1));
        j.write(&running).unwrap();

        let affected = j.recover();
        assert_eq!(affected, vec![id.clone()]);
        let loaded = j.load(&id).unwrap();
        assert_eq!(loaded.get("status").unwrap().as_str(), Some("interrupted"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn adopt_intact_output_on_resume() {
        let dir = tempdir();
        let j = Journal::new(&dir);
        let out = dir.join("done.bin");
        fs::write(&out, b"abcdef").unwrap();
        let job = j.create("render", Json::obj(), &["encode"]).unwrap();
        let id = job.get("id").unwrap().as_str().unwrap().to_string();
        j.start(&id).unwrap();
        j.mark_step(&id, 0, Status::Running, Some(out.to_str().unwrap()), None)
            .unwrap();
        let mut cur = j.load(&id).unwrap();
        cur.set("status", Json::str("interrupted"));
        j.write(&cur).unwrap();

        let resumed = j.start(&id).unwrap();
        let step = &resumed.get("steps").unwrap().as_arr().unwrap()[0];
        assert_eq!(step.get("status").unwrap().as_str(), Some("done"));
        assert_eq!(step.get("adopted").unwrap().as_bool(), Some(true));
        assert!(Journal::next_step(&resumed).is_none());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resume_reruns_missing_output() {
        let dir = tempdir();
        let j = Journal::new(&dir);
        let job = j.create("render", Json::obj(), &["encode"]).unwrap();
        let id = job.get("id").unwrap().as_str().unwrap().to_string();
        j.start(&id).unwrap();
        j.mark_step(&id, 0, Status::Running, Some("/nonexistent/out.mp4"), None)
            .unwrap();
        let mut cur = j.load(&id).unwrap();
        cur.set("status", Json::str("interrupted"));
        j.write(&cur).unwrap();
        let resumed = j.start(&id).unwrap();
        let step = &resumed.get("steps").unwrap().as_arr().unwrap()[0];
        assert_eq!(step.get("status").unwrap().as_str(), Some("pending"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn run_pending_captures_failure() {
        let dir = tempdir();
        let j = Journal::new(&dir);
        let job = j.create("render", Json::obj(), &["a", "b"]).unwrap();
        let id = job.get("id").unwrap().as_str().unwrap().to_string();
        let out = run_pending(&j, &id, |name, _| {
                if name == "b" {
                    Err(LogicError::new("E_RENDER", "boom"))
                } else {
                    Ok(None)
                }
            })
            .unwrap();
        assert_eq!(out.get("status").unwrap().as_str(), Some("failed"));
        assert_eq!(out.get("error").unwrap().as_str(), Some("boom"));
        let steps = out.get("steps").unwrap().as_arr().unwrap();
        assert_eq!(steps[0].get("status").unwrap().as_str(), Some("done"));
        assert_eq!(steps[1].get("status").unwrap().as_str(), Some("failed"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rejects_ids_that_escape_the_jobs_dir() {
        let dir = tempdir();
        let j = Journal::new(&dir);
        assert!(j.load("../evil").is_err());
        assert!(j.delete("../../etc/passwd").is_err());
        assert!(j.load("").is_err());
        let job = j.create("render", Json::obj(), &["a"]).unwrap();
        let id = job.get("id").unwrap().as_str().unwrap().to_string();
        assert!(j.load(&id).is_ok(), "valid id must still load");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn abort_fails_unfinished_steps_and_clears_running() {
        let dir = tempdir();
        let j = Journal::new(&dir);
        let job = j.create("render", Json::obj(), &["a", "b"]).unwrap();
        let id = job.get("id").unwrap().as_str().unwrap().to_string();
        j.start(&id).unwrap();
        j.mark_step(&id, 0, Status::Running, None, None).unwrap();
        let out = j.abort(&id, "boom").unwrap();
        assert_eq!(out.get("status").unwrap().as_str(), Some("failed"));
        let steps = out.get("steps").unwrap().as_arr().unwrap();
        assert_eq!(steps[0].get("status").unwrap().as_str(), Some("failed"));
        assert_eq!(steps[1].get("status").unwrap().as_str(), Some("failed"));
        assert_eq!(steps[0].get("error").unwrap().as_str(), Some("boom"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pid_helpers_self() {
        let me = std::process::id();
        let start = proc_start_time(me);
        assert!(process_alive(me, start));
        assert!(!process_alive(999_999, 1));
    }
}
