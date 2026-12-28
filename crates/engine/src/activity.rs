//! Background tasks in flight (issue #345): imports, exports, preview builds, downloads, the face scan… Each one
//! registers here while it runs, so every frontend can show them in one place (the desktop app's activity stack) and
//! cancel the ones that can be cancelled (`activity.list`, `activity.cancel`).
//!
//! A job holds a [`TaskGuard`] for as long as it runs; dropping it — when the job ends, fails or its thread unwinds
//! from a panic — removes the row, so a dead worker never leaves a stuck bar. Jobs keep the cancel flag they already
//! check between files or photos: the guard adopts it ([`Cancel::Flag`]), so the stack's ✕, `activity.cancel` and the
//! job's own Cancel all set the same atomic. Numbers are worded by the frontend from `done`, `total` and [`Unit`]; a
//! detail set here is a name (a file, a model), never a sentence, so the frontend can translate everything else.
//!
//! Jobs that must not run side by side share a [`Lane`]. One asked for while its lane is busy can wait in line
//! ([`Activity::enqueue`]): it keeps what it was asked ([`Request`], the command and its parameters) and runs it
//! when the jobs ahead of it are over ([`crate::Session::start_waiting`]), planning its work then, not when it was
//! asked. Nothing waits across another library: the files may have changed meanwhile.
//!
//! What was still running or waiting when the app closed goes on at the next launch ([`crate::unfinished`]): a job that
//! can be asked again carries its [`Request`] ([`TaskGuard::set_request`]), and the device's own work its whole count
//! ([`Activity::goals`]).
//!
//! Work the device does by itself (finding people, indexing photos, the server's photos) also carries a [`TaskInfo::work`]
//! key: the person can pause or stop it for good, not only this run (`activity.pause`, `activity.stop`,
//! `activity.resume`; [`crate::work`]).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The longest label or detail kept, in characters (a file name can be anything).
const MAX_TEXT: usize = 200;
/// The most tasks waiting in line, in all lanes.
pub const MAX_WAITING: usize = 100;

/// Jobs that must not run side by side: one waits for those ahead of it to end. Kinds without a lane run as they
/// always did (and are refused while one of their kind runs, where that is the rule).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Lane {
    /// Build Previews and Build / Discard Smart Previews: one preview build at a time (`Session::preview_build`).
    Previews,
}

impl Lane {
    /// `kind` as the tasks of a lane carry it, when it is one of theirs.
    pub(crate) fn kind_named(kind: &str) -> Option<&'static str> {
        ["previews", "smartPreviews"].into_iter().find(|k| *k == kind)
    }

    /// The lane of tasks of `kind` ([`TaskInfo::kind`]).
    pub fn of(kind: &str) -> Option<Lane> {
        match kind {
            "previews" | "smartPreviews" => Some(Lane::Previews),
            _ => None,
        }
    }
}

/// What a job was asked: the command and its parameters, with everything that depends on the moment (the
/// selection, the photos in view) written out, so that running it later does the same work.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub command: String,
    pub params: Value,
}

/// A task waiting in line ([`Activity::enqueue`]), as [`Activity::take_ready`] hands it over to be started.
#[derive(Debug)]
pub struct Waiting {
    pub id: u64,
    pub kind: &'static str,
    pub label: String,
    pub lane: Lane,
    pub request: Request,
    queued: web_time::Instant,
}

impl Waiting {
    fn info(&self, place: usize) -> TaskInfo {
        TaskInfo {
            id: self.id,
            kind: self.kind,
            label: self.label.clone(),
            done: 0,
            total: 0,
            unit: Unit::Count,
            detail: String::new(),
            cancellable: true,
            cancelling: false,
            queued: false,
            rate: 0,
            eta_ms: None,
            rate_per_min: 0,
            age_ms: millis(self.queued.elapsed()),
            photo: None,
            waiting: true,
            place,
            lane: Some(self.lane),
            failed: Vec::new(),
            work: None,
        }
    }
}

/// The background tasks in flight. Cheap to clone (one `Arc`), so worker threads can hold it.
#[derive(Clone, Default)]
pub struct Activity {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    wake: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Oldest first.
    tasks: Mutex<Vec<Arc<Entry>>>,
    /// The tasks waiting in line, in the order they were asked for.
    waiting: Mutex<Vec<Waiting>>,
    /// The id the waiting task being started keeps (its kind, its id): see [`Activity::take_ready`].
    reserved: Mutex<Option<(&'static str, u64)>>,
    next: AtomicU64,
    turns: Mutex<Turns>,
    /// [`Activity::goals`] of the work that isn't running now.
    goals: Mutex<BTreeMap<String, u64>>,
    /// Counts the libraries opened: a row started with the last one says nothing about this one's work.
    epoch: AtomicU64,
}

/// Who may run now in each pool of tasks limited to a few at once ([`Activity::try_turn`],
/// [`Activity::wait_turn`]): how many hold a turn, and the tickets waiting for one, in the order they asked.
#[derive(Default)]
struct Turns {
    running: HashMap<&'static str, usize>,
    waiting: HashMap<&'static str, VecDeque<u64>>,
    next: u64,
}

/// How a task can be cancelled.
pub enum Cancel {
    /// Not at all (no ✕): AI Denoise. (Finding people has no cancel flag either: it is paused and stopped as the
    /// device's own work, [`TaskGuard::set_work`].)
    No,
    /// With a flag of its own ([`TaskGuard::cancel_flag`]).
    Yes,
    /// With the job's existing flag.
    Flag(Arc<AtomicBool>),
}

/// How the frontend words `done` / `total`: "3 of 25", "12 of 340 MB", "40 %".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Unit {
    #[default]
    Count,
    Bytes,
    Percent,
}

impl Unit {
    fn from_u8(v: u8) -> Unit {
        match v {
            1 => Unit::Bytes,
            2 => Unit::Percent,
            _ => Unit::Count,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Unit::Count => 0,
            Unit::Bytes => 1,
            Unit::Percent => 2,
        }
    }
}

/// One task as the frontends see it (`activity.list`).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskInfo {
    pub id: u64,
    /// A stable id: `import`, `export`, `scan`, `previews`, `smartPreviews`, `lightroom`, `merge`, `download`,
    /// `faces`, `facesGpu`, `denoise`, `findMissing`, `applePhotos`, `cache`, `focus`, `geocode`, `move`, `sync`, `recheck`,
    /// `reload`, `revealFiles`, `convertNegatives`, `measureRoll`, `saveMetadata`, `readMetadata`, `segment`,
    /// `renderDng`, `erase` (AI Remove painting a fill), `index` (the photo-understanding models looking at the
    /// library's photos), `depth` (a depth or a surface estimated for Lens Blur, Relight, Depth Map or a Depth Range mask).
    pub kind: &'static str,
    /// English; the frontend translates it.
    pub label: String,
    pub done: u64,
    /// 0 while the amount of work isn't known yet (an indeterminate bar).
    pub total: u64,
    pub unit: Unit,
    /// The file, photo or model being worked on, if any.
    pub detail: String,
    pub cancellable: bool,
    /// Cancel was asked for; the job stops at its next check.
    pub cancelling: bool,
    /// Waiting for its turn (a model download while two others run): it starts by itself.
    pub queued: bool,
    /// How fast `done` grows, in units a second (0 while not known yet, or when it stalled).
    pub rate: u64,
    /// Time left at that rate, when it is known.
    pub eta_ms: Option<u64>,
    /// `rate` for a minute, for work that is slower than a unit a second (0 while not known yet).
    pub rate_per_min: u64,
    pub age_ms: u64,
    /// The photo the task works on (AI Remove, Denoise, Expand, depth…), so a frontend can show it and open it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub photo: Option<u64>,
    /// It waits in line for the tasks ahead of it in its lane (nothing done yet: `done` and `total` are 0).
    pub waiting: bool,
    /// Its place in its lane's line, from 1; 0 for a running task.
    pub place: usize,
    pub lane: Option<Lane>,
    /// The photos the task could not do, as it finds out (an export's that failed so far, which a frontend marks as
    /// failed rather than done; Stop is not a failure). At most [`MAX_FAILED`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<u64>,
    /// The device's own work behind the row, or Rebuild Previews ([`crate::work`]: `people`, `index`, `helper:faces`…), when it
    /// can be paused (`activity.pause`), stopped until it is started again (`activity.stop`) and resumed (`activity.resume`). A
    /// plain [`Activity::cancel`] only ends the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work: Option<&'static str>,
}

/// The most photos a row lists as failed ([`TaskInfo::failed`]): the row is sent to the frontend again and again.
pub const MAX_FAILED: usize = 1000;

/// How fast a task's `done` grows: an average over half-second steps. The first change after the task starts is
/// not counted, because a download that resumes, or skips the files it already has, jumps by what is on disk.
#[derive(Default)]
struct Meter {
    /// `done` when the meter started.
    first: Option<u64>,
    /// The last step's time and `done`.
    step: Option<(web_time::Instant, u64)>,
    rate: f64,
}

/// A rate not updated for this long is not trusted (the connection stalled).
const STALE_SECS: f64 = 3.0;

impl Meter {
    fn sample(&mut self, done: u64, now: web_time::Instant) {
        let Some(first) = self.first else {
            self.first = Some(done);
            return;
        };
        let Some((at, prev)) = self.step else {
            if done != first {
                self.step = Some((now, done));
            }
            return;
        };
        let dt = now.duration_since(at).as_secs_f64();
        if dt < 0.5 {
            return;
        }
        if let Some(grown) = done.checked_sub(prev) {
            let r = grown as f64 / dt;
            self.rate = if self.rate > 0.0 { self.rate * 0.7 + r * 0.3 } else { r };
        }
        self.step = Some((now, done));
    }

    /// The rate, or 0 while it isn't known or has gone stale.
    fn rate(&self, now: web_time::Instant) -> f64 {
        match self.step {
            Some((at, _)) if now.duration_since(at).as_secs_f64() < STALE_SECS && self.rate.is_finite() => self.rate,
            _ => 0.0,
        }
    }
}

struct Entry {
    lane: Option<Lane>,
    id: u64,
    kind: &'static str,
    label: Mutex<String>,
    started: web_time::Instant,
    done: AtomicU64,
    total: AtomicU64,
    unit: AtomicU8,
    detail: Mutex<String>,
    /// The photo's id, 0 when the task isn't on one ([`TaskGuard::set_photo`]).
    photo: AtomicU64,
    /// [`TaskInfo::failed`] ([`TaskHandle::set_failed`]).
    failed: Mutex<Vec<u64>>,
    /// [`TaskInfo::work`] ([`TaskGuard::set_work`]).
    work: OnceLock<&'static str>,
    /// The most photos the work was found to have since it last finished: what its bar counts to, though each run
    /// only knows of those still missing ([`Activity::goals`]).
    goal: AtomicU64,
    /// [`TaskGuard::set_request`].
    request: OnceLock<Request>,
    /// [`Inner::epoch`] when the row was made.
    epoch: u64,
    cancel: Option<Arc<AtomicBool>>,
    cancellable: AtomicBool,
    queued: AtomicBool,
    meter: Mutex<Meter>,
    /// A rate the task measures itself, in units a second, instead of the meter's ([`TaskGuard::set_rate`]).
    rate_set: Mutex<Option<f64>>,
    /// Held while a cancel is decided ([`Activity::cancel`], [`Activity::cancel_all`]) and while
    /// cancelling is switched ([`TaskGuard::set_cancellable`], [`TaskHandle::set_cancellable`]): a
    /// step that turns it off and then reads the cancel flag either sees a cancel that was
    /// accepted, or makes the cancel fail. Without it a cancel could pass the check, the step
    /// start, and the flag be set after the step's last look at it: accepted but ignored.
    /// The value records whether Activity accepted a cancel for this row.
    gate: Mutex<bool>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn capped(text: &str) -> String {
    text.chars().take(MAX_TEXT).collect()
}

impl Entry {
    fn set_cancellable(&self, yes: bool) {
        let _gate = lock(&self.gate);
        self.cancellable.store(yes, Ordering::Relaxed);
    }

    /// Set the cancel flag if the task can be cancelled now (see [`Entry::gate`]).
    fn try_cancel(&self) -> bool {
        let mut accepted = lock(&self.gate);
        match &self.cancel {
            Some(flag) if self.is_cancellable() => {
                *accepted = true;
                flag.store(true, Ordering::Relaxed);
                true
            }
            _ => false,
        }
    }

    fn is_cancellable(&self) -> bool {
        self.cancel.is_some() && self.cancellable.load(Ordering::Relaxed)
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed))
    }

    fn progress(&self, done: u64, total: u64) {
        let done = if total > 0 { done.min(total) } else { done };
        self.total.store(total, Ordering::Relaxed);
        self.done.store(done, Ordering::Relaxed);
        self.goal.fetch_max(total, Ordering::Relaxed);
        lock(&self.meter).sample(done, web_time::Instant::now());
    }

    /// `(done, total)` as the row shows them: work of the device's own counts on from its earlier runs, whose photos this
    /// run doesn't count.
    fn shown(&self) -> (u64, u64) {
        let (done, total) = (self.done.load(Ordering::Relaxed), self.total.load(Ordering::Relaxed));
        if total == 0 || self.goal_key().is_none() {
            return (done, total);
        }
        let whole = self.goal.load(Ordering::Relaxed).max(total);
        (whole.saturating_sub(total.saturating_sub(done)), whole)
    }

    /// The key of the work whose goal is kept: each run of it takes only the photos still missing. (The background
    /// previews are planned whole each time, and what is done for a server is the server's to count.)
    fn goal_key(&self) -> Option<&'static str> {
        self.work.get().copied().filter(|w| [crate::work::PEOPLE, crate::work::INDEX, crate::work::FOCUS, crate::work::SMART_PREVIEWS].contains(w))
    }

    fn set_queued(&self, yes: bool) {
        self.queued.store(yes, Ordering::Relaxed);
        // (the time spent waiting is not part of the rate)
        *lock(&self.meter) = Meter::default();
    }

    fn detail(&self, text: &str) {
        *lock(&self.detail) = capped(text);
    }

    fn info(&self) -> TaskInfo {
        let (done, total) = self.shown();
        let queued = self.queued.load(Ordering::Relaxed);
        let rate = if queued {
            0.0
        } else {
            let own = *lock(&self.rate_set);
            own.filter(|r| r.is_finite() && *r > 0.0).unwrap_or_else(|| lock(&self.meter).rate(web_time::Instant::now()))
        };
        // (the float-to-int casts saturate; a NaN never gets here)
        let eta_ms = (rate > 0.0 && total > 0).then(|| (total.saturating_sub(done) as f64 / rate * 1000.0) as u64);
        TaskInfo {
            id: self.id,
            kind: self.kind,
            label: lock(&self.label).clone(),
            done,
            total,
            unit: Unit::from_u8(self.unit.load(Ordering::Relaxed)),
            detail: lock(&self.detail).clone(),
            cancellable: self.is_cancellable(),
            cancelling: self.is_cancelled(),
            queued,
            rate: rate.round() as u64,
            rate_per_min: (rate * 60.0).round() as u64,
            eta_ms,
            age_ms: millis(self.started.elapsed()),
            photo: Some(self.photo.load(Ordering::Relaxed)).filter(|&p| p != 0),
            waiting: false,
            place: 0,
            lane: self.lane,
            failed: lock(&self.failed).clone(),
            work: self.work.get().copied(),
        }
    }
}

impl Activity {
    /// Wake the frontend on task transitions, even from a worker thread. Counts and details
    /// can change for every file and are sampled by the frontend on its own schedule.
    pub fn set_wake(&self, wake: impl Fn() + Send + Sync + 'static) {
        *lock(&self.inner.wake) = Some(Arc::new(wake));
    }

    pub(crate) fn wake(&self) {
        // Never call into the frontend while holding any of the activity locks.
        let wake = lock(&self.inner.wake).clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    /// Register a task; it is listed until the returned guard is dropped. `label` is English (the frontend
    /// translates it).
    pub fn start(&self, kind: &'static str, label: &str, cancel: Cancel) -> TaskGuard {
        self.register(kind, label, cancel, Lane::of(kind))
    }

    /// The opening scan shares the file writer but does not occupy a user build slot. It is the device's own work, paused
    /// and stopped as such.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn smart_refresh(&self, cancel: Arc<AtomicBool>) -> TaskGuard {
        let task = self.register("smartPreviews", "Building smart previews", Cancel::Flag(cancel), None);
        task.set_work(crate::work::SMART_PREVIEWS);
        task
    }

    fn register(&self, kind: &'static str, label: &str, cancel: Cancel, lane: Option<Lane>) -> TaskGuard {
        // a task that waited in line keeps the id it had there
        let reserved = lock(&self.inner.reserved).take_if(|(k, _)| lane.is_some() && *k == kind).map(|(_, id)| id);
        let id = reserved.unwrap_or_else(|| self.inner.next.fetch_add(1, Ordering::Relaxed).saturating_add(1));
        let cancel = match cancel {
            Cancel::No => None,
            Cancel::Yes => Some(Arc::new(AtomicBool::new(false))),
            Cancel::Flag(flag) => Some(flag),
        };
        let entry = Arc::new(Entry {
            lane,
            id,
            kind,
            label: Mutex::new(capped(label)),
            started: web_time::Instant::now(),
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            unit: AtomicU8::new(Unit::Count.to_u8()),
            detail: Mutex::new(String::new()),
            photo: AtomicU64::new(0),
            failed: Mutex::new(Vec::new()),
            work: OnceLock::new(),
            goal: AtomicU64::new(0),
            request: OnceLock::new(),
            epoch: self.inner.epoch.load(Ordering::Relaxed),
            cancellable: AtomicBool::new(cancel.is_some()),
            cancel,
            queued: AtomicBool::new(false),
            meter: Mutex::new(Meter::default()),
            rate_set: Mutex::new(None),
            gate: Mutex::new(false),
        });
        lock(&self.inner.tasks).push(entry.clone());
        self.wake();
        TaskGuard { activity: self.clone(), entry }
    }

    /// Every task in flight, oldest first, then those waiting in line, in the order they were asked for.
    pub fn list(&self) -> Vec<TaskInfo> {
        let mut rows: Vec<TaskInfo> = lock(&self.inner.tasks).iter().map(|e| e.info()).collect();
        rows.extend(self.waiting());
        rows
    }

    /// The tasks waiting in line, in the order they were asked for, each with its place in its lane.
    pub fn waiting(&self) -> Vec<TaskInfo> {
        let waiting = lock(&self.inner.waiting);
        let mut ahead: Vec<(Lane, usize)> = Vec::new();
        waiting
            .iter()
            .map(|w| {
                let place = match ahead.iter_mut().find(|(lane, _)| *lane == w.lane) {
                    Some((_, n)) => {
                        *n += 1;
                        *n
                    }
                    None => {
                        ahead.push((w.lane, 1));
                        1
                    }
                };
                w.info(place)
            })
            .collect()
    }

    /// Ask task `id` to stop (it stops at its next check), or take it out of the line if it waits. An unknown id
    /// (the task may have just ended) or a task that can't be cancelled is an error.
    pub fn cancel(&self, id: u64) -> Result<(), String> {
        {
            let mut waiting = lock(&self.inner.waiting);
            if let Some(at) = waiting.iter().position(|w| w.id == id) {
                waiting.remove(at);
                drop(waiting);
                self.wake();
                return Ok(());
            }
        }
        let tasks = lock(&self.inner.tasks);
        let entry = tasks.iter().find(|e| e.id == id).ok_or_else(|| format!("no task {id}"))?;
        if !entry.try_cancel() {
            return Err(format!("{} can't be cancelled", lock(&entry.label)));
        }
        drop(tasks);
        self.wake();
        Ok(())
    }

    /// The row `id`, when it is in flight.
    pub fn task(&self, id: u64) -> Option<TaskInfo> {
        lock(&self.inner.tasks).iter().find(|e| e.id == id).map(|e| e.info())
    }

    /// Ask every cancellable task to stop, and empty the line (what waits would start as soon as they stopped);
    /// returns how many were asked or taken out.
    pub fn cancel_all(&self) -> usize {
        let dropped = std::mem::take(&mut *lock(&self.inner.waiting)).len();
        let count = dropped + lock(&self.inner.tasks).iter().filter(|e| e.try_cancel()).count();
        if count > 0 {
            self.wake();
        }
        count
    }

    /// Whether a task of one of `kinds` is in flight. Its guard's lifetime is the answer: a task that
    /// ends, fails or panics stops counting.
    pub fn any_of(&self, kinds: &[&str]) -> bool {
        lock(&self.inner.tasks).iter().any(|e| kinds.contains(&e.kind))
    }

    /// Tasks that quitting would cut short: cancellable ones not already stopping.
    pub fn running_cancellable(&self) -> Vec<TaskInfo> {
        lock(&self.inner.tasks).iter().filter(|e| e.is_cancellable() && !e.is_cancelled()).map(|e| e.info()).collect()
    }

    /// A turn in `pool`, where at most `limit` tasks run at once, if one is free now and nobody waits for one.
    pub fn try_turn(&self, pool: &'static str, limit: usize) -> Option<Turn> {
        let mut t = lock(&self.inner.turns);
        let running = t.running.get(pool).copied().unwrap_or(0);
        if running >= limit || t.waiting.get(pool).is_some_and(|w| !w.is_empty()) {
            return None;
        }
        t.running.insert(pool, running.saturating_add(1));
        Some(Turn { activity: self.clone(), pool })
    }

    /// Wait for a turn in `pool` (at most `limit` tasks run at once; turns go in the order they were asked for).
    /// `None` when `cancel` is set while waiting. Blocks: call it on the task's own thread.
    pub fn wait_turn(&self, pool: &'static str, limit: usize, cancel: &AtomicBool) -> Option<Turn> {
        let ticket = {
            let mut t = lock(&self.inner.turns);
            t.next = t.next.wrapping_add(1);
            let ticket = t.next;
            t.waiting.entry(pool).or_default().push_back(ticket);
            ticket
        };
        loop {
            {
                let mut t = lock(&self.inner.turns);
                let running = t.running.get(pool).copied().unwrap_or(0);
                let first = t.waiting.get(pool).and_then(|w| w.front().copied());
                if cancel.load(Ordering::Relaxed) {
                    if let Some(w) = t.waiting.get_mut(pool) {
                        w.retain(|&x| x != ticket);
                    }
                    return None;
                }
                if running < limit && first == Some(ticket) {
                    if let Some(w) = t.waiting.get_mut(pool) {
                        w.pop_front();
                    }
                    t.running.insert(pool, running.saturating_add(1));
                    return Some(Turn { activity: self.clone(), pool });
                }
            }
            // ponytail: polls; a Condvar if many tasks ever wait at once
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// Put a task of `kind` in line behind the others of its lane; it runs `request` when its turn comes. Returns
    /// its id and its place in the line. A kind without a lane, or a line already [`MAX_WAITING`] long, is an error.
    pub fn enqueue(&self, kind: &'static str, label: &str, request: Request) -> Result<(u64, usize), String> {
        let lane = Lane::of(kind).ok_or_else(|| format!("{kind} tasks don't wait in line"))?;
        let mut waiting = lock(&self.inner.waiting);
        if waiting.len() >= MAX_WAITING {
            return Err(format!("{MAX_WAITING} tasks are waiting already"));
        }
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        waiting.push(Waiting { id, kind, label: capped(label), lane, request, queued: web_time::Instant::now() });
        let place = waiting.iter().filter(|w| w.lane == lane).count();
        drop(waiting);
        self.wake();
        Ok((id, place))
    }

    /// Whether a task of `lane` runs now.
    pub fn lane_busy(&self, lane: Lane) -> bool {
        lock(&self.inner.tasks).iter().any(|e| e.lane == Some(lane))
    }

    /// Whether a task waits in `lane`'s line.
    pub fn lane_waiting(&self, lane: Lane) -> bool {
        lock(&self.inner.waiting).iter().any(|w| w.lane == lane)
    }

    /// Take the first waiting task whose lane is free out of the line, to be started now. The next task of its
    /// kind started ([`Activity::start`]) keeps its id, until [`Activity::started`] says the attempt is over.
    pub fn take_ready(&self) -> Option<Waiting> {
        self.take_ready_if(|_| true)
    }

    /// [`Activity::take_ready`] among the tasks whose request `runs` can run: each frontend starts what it knows how to
    /// (the engine its commands, the app its own). Only the first in each lane's line is looked at: one the caller
    /// can't run holds its lane, as it would if it had started.
    pub fn take_ready_if(&self, runs: impl Fn(&Request) -> bool) -> Option<Waiting> {
        let mut waiting = lock(&self.inner.waiting);
        let mut held: Vec<Lane> = lock(&self.inner.tasks).iter().filter_map(|e| e.lane).collect();
        let mut at = None;
        for (i, w) in waiting.iter().enumerate() {
            if held.contains(&w.lane) {
                continue;
            }
            if runs(&w.request) {
                at = Some(i);
                break;
            }
            held.push(w.lane);
        }
        let w = waiting.remove(at?);
        *lock(&self.inner.reserved) = Some((w.kind, w.id));
        Some(w)
    }

    /// The attempt to start the task [`Activity::take_ready`] handed over is over (it started, or it could not).
    pub fn started(&self) {
        *lock(&self.inner.reserved) = None;
    }

    /// How many photos each kind of the device's own work has in all, by its key: kept from its start until it has
    /// finished, over the runs in between (paused, or the app closed), so that its bar goes on from where it was.
    pub(crate) fn goals(&self) -> BTreeMap<String, u64> {
        let mut goals = lock(&self.inner.goals).clone();
        let epoch = self.inner.epoch.load(Ordering::Relaxed);
        for e in lock(&self.inner.tasks).iter().filter(|e| e.epoch == epoch) {
            let goal = e.goal.load(Ordering::Relaxed);
            if let Some(work) = e.goal_key()
                && goal > 0
            {
                goals.insert(work.into(), goal);
            }
        }
        goals
    }

    /// The goals of the work the last launch left unfinished.
    pub(crate) fn set_goals(&self, goals: BTreeMap<String, u64>) {
        *lock(&self.inner.goals) = goals;
    }

    /// The device's own work `key` has `total` photos in all, of which its next run takes those still missing. (Said when it
    /// is resumed: the row it was held in may still be ending, and tells its goal only then.)
    pub(crate) fn work_goal(&self, key: &str, total: u64) {
        if total > 0 {
            lock(&self.inner.goals).insert(key.into(), total);
        }
    }

    /// The device's own work `key` has nothing left to do: its next run counts from nothing. (Its row is gone.)
    pub(crate) fn work_done(&self, key: &str) {
        lock(&self.inner.goals).remove(key);
    }

    /// The tasks that would have to be asked again if the app closed now, by id: those running that say how, and those
    /// waiting in line. One being cancelled isn't one of them.
    pub(crate) fn repeatable(&self) -> Vec<u64> {
        let epoch = self.inner.epoch.load(Ordering::Relaxed);
        let running = |e: &Arc<Entry>| (e.epoch == epoch && !e.is_cancelled() && e.request.get().is_some()).then_some(e.id);
        let mut ids: Vec<u64> = lock(&self.inner.tasks).iter().filter_map(running).collect();
        ids.extend(lock(&self.inner.waiting).iter().map(|w| w.id));
        ids
    }

    /// The kind, label and request of each of the tasks `ids` ([`Activity::repeatable`]) still here, in their order.
    pub(crate) fn requests(&self, ids: &[u64]) -> Vec<(&'static str, String, Request)> {
        // (never both locks at once: the line is locked before the tasks elsewhere)
        let tasks = lock(&self.inner.tasks).clone();
        let waiting = lock(&self.inner.waiting);
        ids.iter()
            .filter_map(|id| {
                let running = tasks.iter().find(|e| e.id == *id).and_then(|e| Some((e.kind, lock(&e.label).clone(), e.request.get()?.clone())));
                running.or_else(|| waiting.iter().find(|w| w.id == *id).map(|w| (w.kind, w.label.clone(), w.request.clone())))
            })
            .collect()
    }

    /// Another library was opened: what waited in line was about the old one's photos and folders, so the line
    /// empties, and so do the goals. Returns how many tasks waited.
    pub fn library_changed(&self) -> usize {
        self.inner.epoch.fetch_add(1, Ordering::Relaxed);
        lock(&self.inner.goals).clear();
        std::mem::take(&mut *lock(&self.inner.waiting)).len()
    }
}

/// A turn to run in a limited pool ([`Activity::try_turn`]); dropping it frees the place for the next.
pub struct Turn {
    activity: Activity,
    pool: &'static str,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut t = lock(&self.activity.inner.turns);
        if let Some(n) = t.running.get_mut(self.pool) {
            *n = n.saturating_sub(1);
        }
    }
}

/// Milliseconds, saturating.
fn millis(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// A task's place in the list, held by whoever owns the job; dropping it removes the row.
pub struct TaskGuard {
    activity: Activity,
    entry: Arc<Entry>,
}

impl TaskGuard {
    pub fn id(&self) -> u64 {
        self.entry.id
    }

    /// Change the English label without replacing the row or its cancellation flag.
    pub fn label(&self, text: &str) {
        *lock(&self.entry.label) = capped(text);
    }

    /// `done` of `total` (`total` 0 = not known yet). `done` is kept at most `total`.
    pub fn progress(&self, done: u64, total: u64) {
        self.entry.progress(done, total);
    }

    /// The file, photo or model being worked on (a name, not a sentence).
    pub fn detail(&self, text: &str) {
        self.entry.detail(text);
    }

    /// The photo the task works on, for a frontend that shows its thumbnail and opens it.
    pub fn set_photo(&self, id: u64) {
        self.entry.photo.store(id, Ordering::Relaxed);
    }

    /// The row is the device's own work `key` ([`crate::work`]): it can be paused, stopped and resumed. Set once, when the
    /// row is made.
    pub fn set_work(&self, key: &'static str) {
        let _ = self.entry.work.set(key);
        if let Some(goal) = lock(&self.activity.inner.goals).get(key) {
            self.entry.goal.fetch_max(*goal, Ordering::Relaxed);
        }
    }

    /// What to ask to do this job again: it is, at the next launch, when the app closes before the job is over
    /// ([`crate::unfinished`]). For a job that skips what it has done already. Set once.
    pub fn set_request(&self, request: Request) {
        let _ = self.entry.request.set(request);
    }

    /// How fast `done` grows, in units a second, as the task measures it (work that comes in slow batches: the
    /// meter, which wants a step every few seconds, reads it as stalled). `None`: the meter's.
    pub fn set_rate(&self, per_second: Option<f64>) {
        *lock(&self.entry.rate_set) = per_second;
    }

    pub fn set_unit(&self, unit: Unit) {
        self.entry.unit.store(unit.to_u8(), Ordering::Relaxed);
    }

    /// Waiting for its turn ([`Activity::wait_turn`]), or not any more.
    pub fn set_queued(&self, yes: bool) {
        self.entry.set_queued(yes);
    }

    /// A step that must not be cut short (the Lightroom import's commit) turns cancelling off for its duration.
    pub fn set_cancellable(&self, yes: bool) {
        self.entry.set_cancellable(yes);
    }

    pub fn cancel_flag(&self) -> Option<Arc<AtomicBool>> {
        self.entry.cancel.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.entry.is_cancelled()
    }

    /// For progress from another thread; it does not keep the row.
    pub fn handle(&self) -> TaskHandle {
        TaskHandle { entry: self.entry.clone() }
    }
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        let id = self.entry.id;
        lock(&self.activity.inner.tasks).retain(|e| e.id != id);
        let e = &self.entry;
        if let Some(work) = e.goal_key()
            && e.epoch == self.activity.inner.epoch.load(Ordering::Relaxed)
        {
            let (done, total) = e.shown();
            let mut goals = lock(&self.activity.inner.goals);
            if done < total {
                goals.insert(work.into(), total);
            } else {
                goals.remove(work);
            }
        }
        self.activity.wake();
    }
}

impl std::fmt::Debug for TaskGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskGuard").field("id", &self.entry.id).field("kind", &self.entry.kind).finish()
    }
}

/// Progress for a task from another thread (see [`TaskGuard::handle`]).
#[derive(Clone)]
pub struct TaskHandle {
    entry: Arc<Entry>,
}

impl TaskHandle {
    pub(crate) fn id(&self) -> u64 {
        self.entry.id
    }

    pub fn progress(&self, done: u64, total: u64) {
        self.entry.progress(done, total);
    }

    pub fn detail(&self, text: &str) {
        self.entry.detail(text);
    }

    pub fn is_cancelled(&self) -> bool {
        self.entry.is_cancelled()
    }

    /// The task as `activity.list` shows it (its row may be gone: the task ended).
    pub fn info(&self) -> TaskInfo {
        self.entry.info()
    }

    /// The photos the task could not do so far ([`TaskInfo::failed`]; past [`MAX_FAILED`] the rest are left out).
    pub fn set_failed(&self, mut photos: Vec<u64>) {
        photos.truncate(MAX_FAILED);
        *lock(&self.entry.failed) = photos;
    }

    /// Activity accepted a cancel for this row, even if its worker was already stopping.
    pub(crate) fn cancel_accepted(&self) -> bool {
        *lock(&self.entry.gate)
    }

    /// [`TaskGuard::set_cancellable`] from the worker, at the moment its step starts (an export
    /// handing its files to Apple Photos, which can't be stopped once asked). Read the cancel flag
    /// after turning it off: a cancel accepted before is seen then, any later one is refused.
    pub fn set_cancellable(&self, yes: bool) {
        self.entry.set_cancellable(yes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn guard_drop_removes_the_row() {
        let a = Activity::default();
        let g = a.start("export", "Exporting", Cancel::Yes);
        assert_eq!(a.list().len(), 1);
        drop(g);
        assert!(a.list().is_empty());
    }

    #[test]
    fn a_task_names_its_photo() {
        let a = Activity::default();
        let g = a.start("erase", "Removing with AI", Cancel::No);
        assert_eq!(a.list()[0].photo, None);
        g.set_photo(7);
        assert_eq!(a.list()[0].photo, Some(7));
    }

    #[test]
    fn a_label_change_keeps_the_row_and_accepted_cancellation() {
        let a = Activity::default();
        let g = a.start("segment", "Queued AI mask paste", Cancel::Yes);
        let id = g.id();
        a.cancel(id).unwrap();
        g.label("Recomputing AI masks");
        assert_eq!(a.list()[0].id, id);
        assert_eq!(a.list()[0].label, "Recomputing AI masks");
        assert!(g.is_cancelled());
        g.label(&"ą".repeat(MAX_TEXT + 10));
        assert_eq!(a.list()[0].label.chars().count(), MAX_TEXT);
    }

    #[test]
    fn guard_drop_on_panic_unwind_removes_the_row() {
        let a = Activity::default();
        let a2 = a.clone();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _g = a2.start("import", "Importing", Cancel::Yes);
            panic!("synthetic worker panic");
        }));
        assert!(r.is_err());
        assert!(a.list().is_empty());
    }

    #[test]
    fn cancel_sets_the_adopted_flag() {
        let a = Activity::default();
        let flag = Arc::new(AtomicBool::new(false));
        let g = a.start("export", "Exporting", Cancel::Flag(flag.clone()));
        a.cancel(g.id()).unwrap();
        assert!(flag.load(Ordering::Relaxed) && g.is_cancelled());
        assert!(a.list()[0].cancelling);
    }

    #[test]
    fn cancel_errors_instead_of_panicking() {
        let a = Activity::default();
        assert!(a.cancel(42).is_err());
        let g = a.start("faces", "Finding people", Cancel::No);
        assert!(a.cancel(g.id()).is_err());
        let h = a.start("lightroom", "Importing Lightroom catalog", Cancel::Yes);
        h.set_cancellable(false);
        assert!(a.cancel(h.id()).is_err());
        assert!(!h.is_cancelled());
    }

    #[test]
    fn cancel_all_counts_only_cancellable() {
        let a = Activity::default();
        let (_x, _y, _z) = (a.start("export", "E", Cancel::Yes), a.start("import", "I", Cancel::Yes), a.start("faces", "F", Cancel::No));
        assert_eq!(a.cancel_all(), 2);
        assert!(a.running_cancellable().is_empty());
    }

    #[test]
    fn progress_is_clamped_and_detail_capped() {
        let a = Activity::default();
        let g = a.start("export", "E", Cancel::Yes);
        g.progress(12, 10);
        g.detail(&"é".repeat(300));
        let t = &a.list()[0];
        assert_eq!((t.done, t.total), (10, 10));
        assert_eq!(t.detail.chars().count(), 200);
        g.progress(5, 0); // indeterminate keeps done as given
        assert_eq!(a.list()[0].total, 0);
        assert_eq!(a.list()[0].unit, Unit::Count);
        g.set_unit(Unit::Bytes);
        assert_eq!(a.list()[0].unit, Unit::Bytes);
    }

    #[test]
    fn ids_are_unique_and_list_is_oldest_first() {
        let a = Activity::default();
        let (g1, g2) = (a.start("export", "A", Cancel::Yes), a.start("import", "B", Cancel::Yes));
        assert!(g2.id() > g1.id());
        assert_eq!(a.list().iter().map(|t| t.id).collect::<Vec<_>>(), vec![g1.id(), g2.id()]);
    }

    #[test]
    fn poisoned_lock_still_works() {
        let a = Activity::default();
        let a2 = a.clone();
        let _ = std::thread::spawn(move || {
            let _held = a2.inner.tasks.lock().unwrap();
            panic!("synthetic panic while holding the task list");
        })
        .join();
        assert!(a.inner.tasks.is_poisoned());
        let _g = a.start("export", "E", Cancel::Yes);
        assert_eq!(a.list().len(), 1);
    }

    #[test]
    fn any_of_asks_for_the_kinds_in_flight_and_a_dropped_guard_stops_counting() {
        let a = Activity::default();
        assert!(!a.any_of(&["scan", "import"]));
        let scan = a.start("scan", "Reading photos", Cancel::No);
        let other = a.start("export", "Exporting", Cancel::No);
        assert!(a.any_of(&["scan", "import"]) && a.any_of(&["export"]) && !a.any_of(&["import", "sync"]));
        drop(scan);
        assert!(!a.any_of(&["scan", "import"]), "the guard's lifetime is the answer");
        // a task whose thread panics lets go as well
        let a2 = a.clone();
        let _ = std::thread::spawn(move || {
            let _held = a2.start("import", "Importing", Cancel::No);
            panic!("synthetic panic in an import");
        })
        .join();
        assert!(!a.any_of(&["import"]));
        drop(other);
    }

    /// Codex review of #643: a worker that turns cancelling off and then reads the cancel flag
    /// (an export handing its files to Apple Photos) must either see a cancel that was accepted or
    /// make it fail, never let one be accepted and then ignored. Here the test holds the task's gate
    /// as a cancel does while it decides: the worker's switch waits for it, and then sees the cancel.
    #[test]
    fn a_step_that_turns_cancelling_off_sees_or_refuses_every_cancel() {
        let a = Activity::default();
        let flag = Arc::new(AtomicBool::new(false));
        let g = a.start("export", "Exporting", Cancel::Flag(flag.clone()));
        let handle = g.handle();
        let gate = lock(&g.entry.gate); // a cancel deciding
        let (tx, rx) = std::sync::mpsc::channel();
        let (h, f) = (handle.clone(), flag.clone());
        let worker = std::thread::spawn(move || {
            h.set_cancellable(false);
            tx.send(f.load(Ordering::Relaxed)).unwrap();
        });
        assert!(rx.recv_timeout(std::time::Duration::from_millis(100)).is_err(), "the switch waits for the cancel");
        flag.store(true, Ordering::Relaxed); // the cancel goes through...
        drop(gate);
        assert!(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(), "...and the step sees it");
        worker.join().unwrap();
        // once it is off, cancels are refused
        let g2 = a.start("export", "Exporting", Cancel::Yes);
        g2.handle().set_cancellable(false);
        assert!(a.cancel(g2.id()).is_err());
        assert_eq!(a.cancel_all(), 0, "{:?}", a.list());
    }

    #[test]
    fn turns_go_in_order_and_a_cancel_leaves_the_line() {
        let a = Activity::default();
        let (t1, t2) = (a.try_turn("download", 2).unwrap(), a.try_turn("download", 2).unwrap());
        assert!(a.try_turn("download", 2).is_none());
        assert!(a.try_turn("other", 1).is_some(), "pools are separate");
        let (stop_b, stop_c) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (tx, rx) = std::sync::mpsc::channel();
        let wait = |name: &'static str, stop: Arc<AtomicBool>| {
            let (a, tx) = (a.clone(), tx.clone());
            std::thread::spawn(move || {
                let turn = a.wait_turn("download", 2, &stop);
                tx.send((name, turn.is_some())).unwrap();
                // (holds the turn a moment, then frees it)
                std::thread::sleep(std::time::Duration::from_millis(50));
            })
        };
        let b = wait("b", stop_b.clone());
        std::thread::sleep(std::time::Duration::from_millis(150));
        let c = wait("c", stop_c.clone());
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(rx.try_recv().is_err(), "both wait while two run");
        assert!(a.try_turn("download", 2).is_none(), "nobody jumps the line");
        // b gives up; when a place frees, c gets it
        stop_b.store(true, Ordering::Relaxed);
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(), ("b", false));
        drop(t1);
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(), ("c", true));
        b.join().unwrap();
        c.join().unwrap();
        drop(t2);
        assert!(a.try_turn("download", 2).is_some() && a.try_turn("download", 2).is_some());
    }

    #[test]
    fn the_rate_skips_the_first_jump_and_goes_stale() {
        let t0 = web_time::Instant::now();
        let at = |ms: u64| t0 + std::time::Duration::from_millis(ms);
        let mut m = Meter::default();
        m.sample(0, at(0));
        // a resumed download reports what is already on disk first
        m.sample(900_000, at(100));
        assert_eq!(m.rate(at(100)), 0.0);
        m.sample(1_000_000, at(1100));
        assert!((m.rate(at(1100)) - 100_000.0).abs() < 1.0, "{}", m.rate(at(1100)));
        // steps shorter than half a second aren't measured
        m.sample(1_000_100, at(1200));
        assert!((m.rate(at(1200)) - 100_000.0).abs() < 1.0);
        // nothing for a while: not trusted any more
        assert_eq!(m.rate(at(5000)), 0.0);
        // a row while it waits has no rate; once it runs, the ETA follows from the rate
        let a = Activity::default();
        let g = a.start("download", "Downloading model", Cancel::Yes);
        g.set_queued(true);
        g.progress(0, 1000);
        let r = &a.list()[0];
        assert!(r.queued && r.rate == 0 && r.eta_ms.is_none());
        g.set_queued(false);
        assert!(!a.list()[0].queued);
        g.entry.meter.lock().unwrap().rate = 100.0;
        g.entry.meter.lock().unwrap().step = Some((web_time::Instant::now(), 500));
        g.progress(500, 1000);
        let r = &a.list()[0];
        assert_eq!((r.rate, r.eta_ms.map(|ms| ms / 100)), (100, Some(50)));
    }

    #[test]
    fn handle_updates_from_another_thread() {
        let a = Activity::default();
        let g = a.start("previews", "Building previews", Cancel::Yes);
        let h = g.handle();
        std::thread::spawn(move || h.progress(3, 7)).join().unwrap();
        assert_eq!((a.list()[0].done, a.list()[0].total), (3, 7));
    }

    fn request(command: &str) -> Request {
        Request { command: command.into(), params: serde_json::json!({}) }
    }

    #[test]
    fn a_task_of_a_kind_without_a_lane_does_not_wait() {
        let a = Activity::default();
        let e = a.enqueue("export", "Exporting", request("x")).unwrap_err();
        assert!(e.contains("export"), "{e}");
        assert!(a.list().is_empty());
    }

    #[test]
    fn the_line_is_bounded_and_lists_places_per_lane() {
        let a = Activity::default();
        for place in 1..=MAX_WAITING {
            assert_eq!(a.enqueue("previews", "P", request("x")).unwrap().1, place);
        }
        assert!(a.enqueue("smartPreviews", "S", request("x")).unwrap_err().contains("100"));
        let rows = a.list();
        assert_eq!(rows.len(), MAX_WAITING);
        assert!(rows.iter().all(|r| r.waiting && r.lane == Some(Lane::Previews)));
        assert_eq!(rows.iter().map(|r| r.place).collect::<Vec<_>>(), (1..=MAX_WAITING).collect::<Vec<_>>());
    }

    #[test]
    fn a_waiting_task_starts_when_its_lane_is_free_and_keeps_its_id() {
        let a = Activity::default();
        let ahead = a.start("previews", "P", Cancel::Yes);
        let (id, _) = a.enqueue("smartPreviews", "S", request("smart")).unwrap();
        assert!(a.lane_busy(Lane::Previews) && a.lane_waiting(Lane::Previews));
        assert!(a.take_ready().is_none(), "the lane is busy: one preview build at a time");
        drop(ahead);
        assert!(!a.lane_busy(Lane::Previews));
        let w = a.take_ready().expect("the lane is free");
        assert_eq!((w.id, w.request.command.as_str()), (id, "smart"));
        assert!(!a.lane_waiting(Lane::Previews));
        let g = a.start("smartPreviews", "S", Cancel::Yes);
        a.started();
        assert_eq!(g.id(), id, "it keeps the id it had in line");
        assert!(!a.list()[0].waiting);
        assert_ne!(a.start("export", "E", Cancel::Yes).id(), id);
    }

    #[test]
    fn an_attempt_that_did_not_start_a_task_gives_its_id_up() {
        let a = Activity::default();
        let (id, _) = a.enqueue("previews", "P", request("x")).unwrap();
        let w = a.take_ready().unwrap();
        assert_eq!(w.id, id);
        a.started(); // the command failed before starting anything
        assert_ne!(a.start("previews", "P", Cancel::Yes).id(), id, "a later task of the kind doesn't take it");
    }

    #[test]
    fn take_ready_if_skips_what_the_caller_cannot_run_but_keeps_its_lane_held() {
        let a = Activity::default();
        a.enqueue("previews", "mine", request("engine")).unwrap();
        a.enqueue("previews", "next", request("engine")).unwrap();
        assert!(a.take_ready_if(|r| r.command == "other").is_none(), "the first in the lane isn't ours: it holds the lane");
        assert_eq!(a.take_ready_if(|_| true).map(|w| w.label), Some("mine".to_string()));
    }

    #[test]
    fn cancelling_a_waiting_task_removes_it_and_cancel_all_empties_the_line() {
        let a = Activity::default();
        let _running = a.start("previews", "P", Cancel::Yes);
        let (first, _) = a.enqueue("previews", "A", request("x")).unwrap();
        a.enqueue("previews", "B", request("x")).unwrap();
        a.enqueue("smartPreviews", "C", request("x")).unwrap();
        a.cancel(first).unwrap();
        assert!(a.cancel(first).is_err());
        assert_eq!(a.waiting().iter().map(|t| (t.label.as_str(), t.place)).collect::<Vec<_>>(), vec![("B", 1), ("C", 2)]);
        assert_eq!(a.cancel_all(), 3, "the running one and the two that waited");
        assert!(a.waiting().is_empty() && !a.lane_waiting(Lane::Previews));
    }

    #[test]
    fn a_library_change_empties_the_line() {
        let a = Activity::default();
        let running = a.start("previews", "P", Cancel::Yes);
        a.enqueue("previews", "A", request("x")).unwrap();
        a.enqueue("smartPreviews", "B", request("x")).unwrap();
        assert_eq!(a.library_changed(), 2);
        assert_eq!(a.list().len(), 1, "what runs goes on");
        drop(running);
        assert!(a.take_ready().is_none());
    }

    #[test]
    fn a_row_lists_the_photos_that_failed_and_says_nothing_when_none_did() {
        let a = Activity::default();
        let g = a.start("export", "Exporting", Cancel::Yes);
        let none = serde_json::to_value(&a.list()[0]).unwrap();
        assert!(none.get("failed").is_none(), "{none}");
        g.handle().set_failed(vec![4, 9]);
        let row = serde_json::to_value(&a.list()[0]).unwrap();
        assert_eq!(row["failed"], serde_json::json!([4, 9]));
        g.handle().set_failed((0..5000).collect());
        assert_eq!(a.list()[0].failed.len(), MAX_FAILED);
    }
}
