//! Encrypted AI jobs relayed between a user's own signed-in devices: a native (non-Rust) frontend on a
//! phone hands a job to the paired desktop of the same account when the two are not on one network.
//!
//! The server never opens an envelope (the devices seal it with a key they share, which the server never
//! sees). It holds a job in memory until the desktop takes it, then the answer until the phone reads it,
//! with what the desktop says of its progress. Nothing is written to disk.
//!
//! - `POST /api/ai/jobs {host, envelope}`: a job for `host` (the desktop's id). Refused at once when that
//!   desktop has not asked for work lately (404: not connected), and past [`PER_USER`] jobs or
//!   [`MAX_BYTES`] in all.
//! - `GET /api/ai/hosts/<host>/jobs`: the desktop asks for its next job (and is seen as connected);
//!   204 when there is none.
//! - `POST /api/ai/jobs/<id>/progress {done, detail}`: the desktop's progress; 409 when the phone stopped
//!   the job, so the desktop stops too.
//! - `POST /api/ai/jobs/<id>/result {envelope}`: the desktop's answer.
//! - `GET /api/ai/jobs/<id>`: the phone's view: `{state, envelope?, progress?, error?}`. A job whose
//!   desktop went quiet ends as `failed`.
//! - `POST /api/ai/jobs/<id>/cancel`.
//! - `POST /api/ai/hosts/<host> {name, key}`: a desktop hosting for its account says its name and its
//!   Curve25519 public key (and is seen as connected); answers `{account}`.
//! - `GET /api/ai/hosts`: the account's connected desktops that published a key, `{account, hosts: [{id,
//!   name, key}]}`, so its phones reach them with no QR code: each device derives the pair's key from its own
//!   key and the other's public key, so the server still can't open a job. The server vouches for the
//!   public keys (one that lied could sit in the middle); pairing by QR code stays the stronger option.
//!
//! Every route is the signed-in user's own: a job, a desktop and an answer are only ever seen by the account
//! that made them.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;

use crate::State;
use crate::api::{self, Resp, error};
use crate::http::Request;

/// A finished job (answered, stopped, failed) is kept this long for the phone to read.
const KEEP_DONE: Duration = Duration::from_secs(5 * 60);
/// A job no desktop took or finished in this time is dropped.
const KEEP_OPEN: Duration = Duration::from_secs(30 * 60);
/// A desktop that has not asked for work for this long is not connected.
const PRESENT: Duration = Duration::from_secs(45);
/// A running job its desktop said nothing of for this long has failed (the desktop slept or quit).
const STALL: Duration = Duration::from_secs(90);
/// Largest envelope, either way: a desktop's frame cap (32 MB) in base64, and room for the JSON.
const MAX_ENVELOPE: usize = 44 << 20;
/// Jobs one account may have open at once.
const PER_USER: usize = 4;
/// All the envelopes and answers held at once, for every account.
const MAX_BYTES: usize = 256 << 20;
/// Desktops seen at once, for every account.
const MAX_HOSTS: usize = 4096;
/// Longest desktop name kept in the directory.
const MAX_NAME: usize = 80;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    Queued,
    Running,
    Completed,
    Cancelled,
    Failed,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Stage::Queued => "queued",
            Stage::Running => "running",
            Stage::Completed => "completed",
            Stage::Cancelled => "cancelled",
            Stage::Failed => "failed",
        }
    }

    fn open(self) -> bool {
        matches!(self, Stage::Queued | Stage::Running)
    }
}

#[derive(Debug)]
struct Job {
    user: String,
    host: String,
    /// The job's envelope until the desktop takes it, then its answer (emptied once handed on).
    envelope: String,
    result: Option<String>,
    stage: Stage,
    progress: Option<(u64, String)>,
    error: Option<&'static str>,
    updated: Instant,
}

impl Job {
    fn bytes(&self) -> usize {
        self.envelope.len().saturating_add(self.result.as_ref().map_or(0, String::len))
    }
}

/// The jobs in flight and the desktops asking for work, in memory.
#[derive(Default)]
pub struct Jobs {
    jobs: Mutex<HashMap<String, Job>>,
    /// When each `(user, host)` last asked for work, with what it published.
    hosts: Mutex<HashMap<(String, String), Seen>>,
}

/// A desktop asking for work: when it last did, and the name and public key it published (empty until it does).
struct Seen {
    at: Instant,
    name: String,
    key: String,
}

impl Jobs {
    fn present(&self, user: &str, host: &str) -> bool {
        lock(&self.hosts).get(&(user.to_string(), host.to_string())).is_some_and(|seen| seen.at.elapsed() < PRESENT)
    }

    /// `host` asked for work now (with its name and key when it published them); an error past [`MAX_HOSTS`].
    fn seen(&self, user: &str, host: &str, card: Option<(String, String)>) -> Result<(), Resp> {
        let mut hosts = lock(&self.hosts);
        hosts.retain(|_, seen| seen.at.elapsed() < PRESENT);
        let key = (user.to_string(), host.to_string());
        if hosts.len() >= MAX_HOSTS && !hosts.contains_key(&key) {
            return Err(error(503, "the server is answering too many Macs"));
        }
        let seen = hosts.entry(key).or_insert_with(|| Seen { at: Instant::now(), name: String::new(), key: String::new() });
        seen.at = Instant::now();
        if let Some((name, public)) = card {
            seen.name = name;
            seen.key = public;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Card {
    name: String,
    key: String,
}

#[derive(Deserialize)]
struct Submission {
    host: String,
    envelope: String,
}

#[derive(Deserialize)]
struct ResultBody {
    envelope: String,
}

#[derive(Deserialize)]
struct ProgressBody {
    done: u64,
    #[serde(default)]
    detail: String,
}

/// `POST /api/ai/jobs`.
pub fn submit(st: &State, req: &mut Request, user: &str) -> Resp {
    let Submission { host, envelope } = match api::read_json(req) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if !valid_id(&host) || envelope.is_empty() {
        return error(400, "the AI job is invalid");
    }
    if envelope.len() > MAX_ENVELOPE {
        return error(413, "the AI job is too large");
    }
    if !st.ai.present(user, &host) {
        return error(404, "that Mac isn't connected to the server");
    }
    let mut jobs = lock(&st.ai.jobs);
    cleanup(&mut jobs, |u, h| st.ai.present(u, h));
    if jobs.values().filter(|job| job.user == user && job.stage.open()).count() >= PER_USER {
        return error(429, "too many AI jobs at once: wait for one to finish");
    }
    let held: usize = jobs.values().map(Job::bytes).sum();
    if held.saturating_add(envelope.len()) > MAX_BYTES {
        return error(503, "the server is holding too many AI jobs: try again in a minute");
    }
    let Some(id) = unique_id(&jobs) else {
        return error(503, "the server could not allocate an AI job id");
    };
    let job =
        Job { user: user.to_string(), host, envelope, result: None, stage: Stage::Queued, progress: None, error: None, updated: Instant::now() };
    jobs.insert(id.clone(), job);
    api::json(202, &json!({"id": id}))
}

/// `GET /api/ai/hosts/<host>/jobs`: the oldest queued job for that desktop, now running.
pub fn claim(st: &State, user: &str, host: &str) -> Resp {
    if !valid_id(host) {
        return error(400, "a host id is required");
    }
    if let Err(response) = st.ai.seen(user, host, None) {
        return response;
    }
    let mut jobs = lock(&st.ai.jobs);
    cleanup(&mut jobs, |u, h| st.ai.present(u, h));
    let next =
        jobs.iter_mut().filter(|(_, job)| job.user == user && job.host == host && job.stage == Stage::Queued).min_by_key(|(_, job)| job.updated);
    let Some((id, job)) = next else {
        return api::bytes(204, "application/octet-stream", Vec::new());
    };
    job.stage = Stage::Running;
    job.updated = Instant::now();
    let envelope = std::mem::take(&mut job.envelope);
    api::json(200, &json!({"id": id, "envelope": envelope}))
}

/// `GET /api/ai/jobs/<id>`.
pub fn status(st: &State, user: &str, id: &str) -> Resp {
    let mut jobs = lock(&st.ai.jobs);
    cleanup(&mut jobs, |u, h| st.ai.present(u, h));
    let Some(job) = jobs.get(id).filter(|job| job.user == user) else {
        return error(404, "that AI job is gone");
    };
    let progress = job.progress.as_ref().map(|(done, detail)| json!({"done": done, "total": 100, "detail": detail}));
    let error = job.error.map(|message| json!({"code": "relay", "message": message}));
    api::json(200, &json!({"state": job.stage.name(), "envelope": job.result, "progress": progress, "error": error}))
}

/// `POST /api/ai/jobs/<id>/progress`.
pub fn progress(st: &State, req: &mut Request, user: &str, id: &str) -> Resp {
    let ProgressBody { done, detail } = match api::read_small_json(req) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let mut jobs = lock(&st.ai.jobs);
    let Some(job) = jobs.get_mut(id).filter(|job| job.user == user) else {
        return error(404, "that AI job is gone");
    };
    if job.stage != Stage::Running {
        return error(409, "that AI job was stopped");
    }
    job.progress = Some((done.min(100), detail.chars().take(200).collect()));
    job.updated = Instant::now();
    // (a desktop busy with a job asks for no other: its reports keep it connected)
    let host = job.host.clone();
    drop(jobs);
    if let Err(response) = st.ai.seen(user, &host, None) {
        return response;
    }
    api::json(200, &json!({}))
}

/// `POST /api/ai/jobs/<id>/result`.
pub fn result(st: &State, req: &mut Request, user: &str, id: &str) -> Resp {
    let ResultBody { envelope } = match api::read_json(req) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if envelope.is_empty() {
        return error(400, "the AI answer is empty");
    }
    if envelope.len() > MAX_ENVELOPE {
        return error(413, "the AI answer is too large");
    }
    let mut jobs = lock(&st.ai.jobs);
    let held: usize = jobs.values().map(Job::bytes).sum();
    let Some(job) = jobs.get_mut(id).filter(|job| job.user == user) else {
        return error(404, "that AI job is gone");
    };
    if job.stage != Stage::Running {
        return error(409, "that AI job was stopped");
    }
    if held.saturating_add(envelope.len()) > MAX_BYTES {
        job.stage = Stage::Failed;
        job.error = Some("The server had no room for the Mac's answer. Try again in a minute.");
        return error(503, "the server is holding too many AI jobs");
    }
    job.result = Some(envelope);
    job.stage = Stage::Completed;
    job.updated = Instant::now();
    api::json(200, &json!({}))
}

/// `POST /api/ai/jobs/<id>/cancel`.
pub fn cancel(st: &State, user: &str, id: &str) -> Resp {
    let mut jobs = lock(&st.ai.jobs);
    let Some(job) = jobs.get_mut(id).filter(|job| job.user == user) else {
        return error(404, "that AI job is gone");
    };
    if job.stage.open() {
        job.stage = Stage::Cancelled;
        job.envelope = String::new();
        job.updated = Instant::now();
    }
    api::json(200, &json!({}))
}

/// `POST /api/ai/hosts/<host>`: a desktop's name and public key, for its account's other devices.
pub fn publish(st: &State, req: &mut Request, user: &str, host: &str) -> Resp {
    let Card { name, key } = match api::read_small_json(req) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if !valid_id(host) || !valid_key(&key) {
        return error(400, "a Mac id, name and key are required");
    }
    let clean: String = name.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(MAX_NAME).collect();
    let name = if clean.is_empty() { "Mac".to_string() } else { clean };
    if let Err(response) = st.ai.seen(user, host, Some((name, key))) {
        return response;
    }
    api::json(200, &json!({"account": user}))
}

/// `GET /api/ai/hosts`: the account's connected desktops that published a key.
pub fn directory(st: &State, user: &str) -> Resp {
    let hosts: Vec<_> = lock(&st.ai.hosts)
        .iter()
        .filter(|((owner, _), seen)| owner == user && !seen.key.is_empty() && seen.at.elapsed() < PRESENT)
        .map(|((_, id), seen)| json!({"id": id, "name": seen.name, "key": seen.key}))
        .collect();
    api::json(200, &json!({"account": user, "hosts": hosts}))
}

/// End what can't go on (a queued job whose desktop is gone, a running one it went quiet on) and drop what is old.
fn cleanup(jobs: &mut HashMap<String, Job>, present: impl Fn(&str, &str) -> bool) {
    for job in jobs.values_mut() {
        let ended = match job.stage {
            Stage::Queued if !present(&job.user, &job.host) => Some("The Mac stopped asking the server for work. Open LightBites on it."),
            Stage::Running if job.updated.elapsed() >= STALL => Some("The Mac stopped answering. Check that it is awake and LightBites is open."),
            _ => None,
        };
        if let Some(why) = ended {
            job.stage = Stage::Failed;
            job.error = Some(why);
            job.envelope = String::new();
            job.updated = Instant::now();
        }
    }
    jobs.retain(|_, job| job.updated.elapsed() < if job.stage.open() { KEEP_OPEN } else { KEEP_DONE });
}

fn unique_id(jobs: &HashMap<String, Job>) -> Option<String> {
    for _ in 0..3 {
        let id = crate::accounts::random_hex(16).ok()?;
        if !jobs.contains_key(&id) {
            return Some(id);
        }
    }
    None
}

/// A Curve25519 public key: 32 bytes in standard base64.
fn valid_key(key: &str) -> bool {
    key.len() == 44 && key.ends_with('=') && key.bytes().take(43).all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(stage: Stage, ago: Duration) -> Job {
        let now = Instant::now();
        Job {
            user: "u".into(),
            host: "h".into(),
            envelope: "e".into(),
            result: None,
            stage,
            progress: None,
            error: None,
            updated: now.checked_sub(ago).unwrap_or(now),
        }
    }

    #[test]
    fn ids_are_bounded_and_url_safe() {
        assert!(valid_id("mac-123"));
        assert!(valid_id("6F9619FF-8B86-D011-B42D-00C04FC964FF"));
        assert!(!valid_id(""));
        assert!(!valid_id("mac/123"));
        assert!(!valid_id(&"x".repeat(129)));
        assert!(valid_key(&format!("{}=", "A".repeat(43))));
        assert!(!valid_key(&format!("{}=", "é".repeat(21))));
        assert!(!valid_key("short="));
        assert!(!valid_key(&"A".repeat(44)));
    }

    // A queued job whose desktop is gone and a running one it went quiet on end as failed; old ones go
    #[test]
    fn jobs_that_cannot_go_on_fail_and_old_ones_are_dropped() {
        let mut jobs = HashMap::from([
            ("queued".to_string(), job(Stage::Queued, Duration::ZERO)),
            ("stalled".to_string(), job(Stage::Running, STALL)),
            ("busy".to_string(), job(Stage::Running, Duration::from_secs(5))),
            ("old".to_string(), job(Stage::Completed, KEEP_DONE)),
        ]);
        cleanup(&mut jobs, |_, _| false);
        assert_eq!(jobs.get("queued").map(|j| j.stage), Some(Stage::Failed));
        assert_eq!(jobs.get("stalled").map(|j| j.stage), Some(Stage::Failed));
        assert!(jobs.get("stalled").is_some_and(|j| j.envelope.is_empty() && j.error.is_some()));
        assert_eq!(jobs.get("busy").map(|j| j.stage), Some(Stage::Running));
        assert!(!jobs.contains_key("old"));
        let mut present = HashMap::from([("queued".to_string(), job(Stage::Queued, Duration::ZERO))]);
        cleanup(&mut present, |_, _| true);
        assert_eq!(present.get("queued").map(|j| j.stage), Some(Stage::Queued));
    }
}
