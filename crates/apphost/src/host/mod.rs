//! The engine on a thread of its own, driven by messages: what a frontend that isn't written in
//! Rust (a native iOS or Mac app) talks to.
//!
//! One thread (`lc-engine`) owns the [`Session`] (it is `Send`, not `Sync`), as the egui app's UI
//! thread does: it answers [`Request`]s in order, runs the render [`Scheduler`], saves, and turns
//! what changed into [`Event`]s. A frontend [`Host::submit`]s requests from any thread and reads
//! events with [`Host::poll`] (blocking up to a timeout) on a thread of its own; pictures and JSON
//! answers that cross a C ABI are [`Leases`]. The thread sleeps while nothing happens: requests,
//! finished renders (the job pool's notify) and [`Host::wake`] wake it.
//!
//! Methods (`docs/engine-host.md` → *Protocol*):
//! - `engine.execute {command, params}` — any engine command (`Session::execute`), and `app.export`
//!   ([`crate::export`]); `engine.commands` — every command, with whether it is enabled.
//! - `host.state` — the [`HostState`] (also sent as a `state` event when it changes);
//!   `host.lifecycle {event}` — `resignActive`, `background`, `foreground`, `memoryWarning`,
//!   `terminate`.
//! - `render.thumb {photo, edge, priority?}`, `render.view {photo?, width, height, draft?, before?,
//!   applyCrop?, filmFrame?}` (a `draft` comes smaller, as fast as this host renders: a slider drag; `filmFrame: false` leaves
//!   out the film effects' frame, for a screen that maps taps onto the photo),
//!   `render.prefetch {photos, width, height}`, `render.cancel {slots}`, `render.retain {thumbs, max?}`
//!   — pictures arrive as `image` events. A thumbnail asked for once stays asked for, every tick, while
//!   `render.retain` lists its photo and it has no picture (`thumbs_wanted`). `render.redrawThumb {photos}`: the frontend
//!   draws those thumbnails differently now (a steadied clip once its motion is measured), each is drawn again unasked.
//! - `import.scan {paths}` — the files and folders for the import review (answered when the scan
//!   ends: `{candidates}`, each with `inTrash`); `render.candidate {index, edge?}` — a candidate's
//!   thumbnail (slot `import:<index>`); `import.start {paths | indexes, …library.import params,
//!   albumName?}` — import in the background (answered when it ends: what it added).
//! - `host.admin.signIn | call | search | signOut | session` — the sync server's admin API, on worker threads
//!   ([`admin`]: a native frontend's Server Administration screens).
//! - `host.sync.checkLogin` — whether the server takes a sign-in, before a library exists (a worker, as admin's).
//! - `host.ai.relay` — a route of the server's AI relay with this device's own sign-in (a worker, as admin's).
//! - `host.libraries {recent?}` — the libraries to offer; `host.library.open {path} | new {name} | delete {path}` —
//!   another library without a restart, a new one, one deleted ([`libraries`]).
//! - `ui.reply {id, result | error}` — the frontend's answer to a `uiRequest` (automation).
//! - `host.slow` — the steps of this thread that took [`SLOW_STEP`] or more since the last ask (a request, or a part of
//!   the work between requests), oldest first, at most [`SLOW_KEPT`]: `[{what, ms, agoMs}]`. Where a frontend's requests
//!   waited, on a device too slow to trace (`LIGHTCRAFT_HOST_TRACE` prints every step, on a terminal).
//! - `host.prepareExports {on}` — the frontend prepares exports itself (draws their pictures, writes a format the engine
//!   cannot): a script's or the control channel's `app.export` then goes to it as a `uiRequest` `ui.export` (its params), which
//!   it runs as its own export.
//!
//! Between requests the thread drives what the egui app's frame loop drives: renders, saving, the
//! activity stack and the self-hosted sync ([`crate::sync`]; a share link comes as a `copy` event,
//! the choice after signing in to a server that has a library as `ask {dialog: "syncChoice"}`).

mod admin;
mod browsing;
mod contact_sheet;
mod control;
pub mod leases;
mod libraries;
pub mod protocol;
mod script;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use lightcraft_catalog::PhotoId;
use lightcraft_engine::Session;
use lightcraft_engine::cloud_sync::{Done, Task};
use lightcraft_raster::Rgba8;
use serde_json::{Value, json};

pub use leases::{BytesRef, ImageRef, Leases};
pub use protocol::{ErrorBody, Event, HostState, OpenConfig, Request};

use crate::render::{HdrPicture, Present, Scheduler, Slot};
use crate::startup::Profile;

/// Most events one [`Host::poll`] returns (the rest wait for the next).
pub const MAX_EVENTS: usize = 512;
/// How often the thread looks around while renders are in flight.
const BUSY_TICK: Duration = Duration::from_millis(16);
/// …and while nothing is (saving, background tasks, sync).
const IDLE_TICK: Duration = Duration::from_millis(250);
/// …and once nothing at all has happened for [`SLEEPY_AFTER`] of those in a row (no request, no event, no task running):
/// every look around wakes the processor, and an app left open spends most of its life here. A request or a wake still
/// gets through at once, and puts the thread back on [`IDLE_TICK`].
const SLEEPY_TICK: Duration = Duration::from_secs(1);
const SLEEPY_AFTER: u32 = 8;
/// …and once that has lasted [`DEEP_AFTER`] ticks in all (about 20 s): an app left open on its grid woke the processor
/// once a second here for as long as it stayed open (card #938). Work that ends on its own thread without waking this
/// one (no request, no task row) is seen up to this late.
const DEEP_TICK: Duration = Duration::from_secs(4);
const DEEP_AFTER: u32 = SLEEPY_AFTER + 20;
/// The least time between two `activity` events that only move progress (a row that starts or ends goes at once).
const ACTIVITY_EVERY: Duration = Duration::from_millis(100);

/// The same rows, but for how long each has run (`age_ms`, which moves on every tick).
fn same_but_age(a: &[lightcraft_engine::activity::TaskInfo], b: &[lightcraft_engine::activity::TaskInfo]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| lightcraft_engine::activity::TaskInfo { age_ms: x.age_ms, ..y.clone() } == *x)
}
/// A step of the engine thread this long or longer is kept for `host.slow`: a frontend's request waits for it.
const SLOW_STEP: Duration = Duration::from_millis(50);
/// How many slow steps are kept between two asks (the oldest go).
const SLOW_KEPT: usize = 24;

/// The steps of the engine thread that took [`SLOW_STEP`] or more, until `host.slow` asks: what, how long, when it ended.
#[derive(Default)]
struct SlowSteps(std::collections::VecDeque<(String, Duration, Instant)>);

impl SlowSteps {
    /// Keep `what`, which took `took` and ended at `at`, if it was slow; past [`SLOW_KEPT`] the oldest goes.
    fn note(&mut self, what: &str, took: Duration, at: Instant) {
        if took < SLOW_STEP {
            return;
        }
        if self.0.len() >= SLOW_KEPT {
            self.0.pop_front();
        }
        self.0.push_back((what.to_string(), took, at));
    }

    /// The steps kept, oldest first, as `[{what, ms, agoMs}]` (`agoMs` before `now`); they are forgotten once told.
    fn take(&mut self, now: Instant) -> Value {
        Value::Array(
            self.0
                .drain(..)
                .map(|(what, took, at)| {
                    json!({"what": what, "ms": u64::try_from(took.as_millis()).unwrap_or(u64::MAX), "agoMs": u64::try_from(now.saturating_duration_since(at).as_millis()).unwrap_or(u64::MAX)})
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod slow_steps_tests {
    use super::*;

    #[test]
    fn only_slow_steps_are_kept_the_newest_ones_and_each_is_told_once() {
        let t = Instant::now();
        let mut s = SlowSteps::default();
        s.note("render.view", Duration::from_millis(10), t);
        assert_eq!(s.take(t), json!([]), "a quick step is not kept");
        s.note("engine.execute photo.inspect", Duration::from_millis(900), t);
        s.note("tick: saving", SLOW_STEP, t + Duration::from_millis(5));
        assert_eq!(
            s.take(t + Duration::from_millis(20)),
            json!([{"what": "engine.execute photo.inspect", "ms": 900, "agoMs": 20}, {"what": "tick: saving", "ms": 50, "agoMs": 15}])
        );
        assert_eq!(s.take(t), json!([]), "told once");
        for i in 0..SLOW_KEPT + 3 {
            s.note(&format!("step {i}"), SLOW_STEP, t);
        }
        let kept = s.take(t);
        assert_eq!(kept.as_array().map(Vec::len), Some(SLOW_KEPT));
        assert_eq!(kept[0]["what"], "step 3", "the oldest go first");
    }
}
/// The least time between two of the loupe's histograms sent with drafts (a slider drag).
const DRAFT_HISTOGRAM_EVERY: Duration = Duration::from_millis(33);
/// How long an automation script waits for an answer.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);
/// Priority of preparing the neighbouring photos (as the egui loupe does).
const PREFETCH_PRIORITY: u32 = 4;
/// How long a preview (`render.variant`) is asked for again while it hasn't rendered.
const VARIANT_WANTED: Duration = Duration::from_secs(10);
/// Thumbnails kept known to the scheduler beyond what `render.retain` lists.
const MAX_THUMBS: usize = 600;
/// The most thumbnails asked for again every tick (`thumbs_wanted`): `render.retain` trims them to what is on
/// screen, this only bounds a frontend that never sends one (a frontend asks once: one dropped stays blank).
const MAX_WANTED: usize = 20_000;

/// Bytes a pixel of an original takes while it is decoded for a zoomed window: at the decode's peak, a raw's floats
/// and their temporaries (the picture turned upright, or the highlight rebuild's pyramid with the samples), then the
/// floats and the half floats they are narrowed to; a picture file's samples and half floats. The original is then held
/// in half floats (6; a window widens and uploads only the part it reads). Measured with `drag_bench zoom` on a 48 MP
/// ProRAW (`BENCH_MEMORY_MB=3362`, 1206 × 2400): 1.47 GB above the fit view at the peak, the window's render included
/// (1.69 GB with the original in floats); settled, 0.72 GB at 1:1 and 0.66 GB at 8x (1.02 and 0.95).
const ORIGINAL_BYTES_PER_PX: f64 = 20.0;

/// What is kept free beside a decoded original: the zoomed window's render (its GPU stages and
/// buffers: up to ~0.9 GB above the source for a phone's 1:1 window) and the app's pictures.
const ORIGINAL_RESERVE: f64 = 600.0 * 1048576.0;

/// Whether decoding an original of `px` pixels leaves room under the app's memory limit, given what the
/// system says is `left` before it ends the app (`None`: no such limit, a desktop) and whether the
/// original is `decoded` already (a 48 MP ProRAW needs 1.7 GB: an iPhone 17 Pro, which the system ends at
/// about 3.3 GB, has 2.1 to 2.4 GB left with one open).
fn original_fits(left: Option<usize>, decoded: bool, px: f64) -> bool {
    let Some(left) = left else { return true };
    decoded || px.is_finite() && px * ORIGINAL_BYTES_PER_PX + ORIGINAL_RESERVE <= left as f64
}

enum Msg {
    /// A frontend's request: answered with a `reply` event.
    Request(Request),
    /// A request answered on `reply` instead of the event queue (`Host::call`, scripts).
    Call(Request, Sender<Event>),
    /// Look around now (a render finished, `Host::wake`).
    Wake,
    /// Save, stop the renders and end the thread.
    Close,
}

/// How long the engine's thread waits for a message before it looks around: `busy` while renders are in flight, and
/// `quiet` idle ticks in a row have had nothing in them.
fn tick_wait(busy: bool, quiet: u32) -> Duration {
    if busy {
        BUSY_TICK
    } else if quiet >= DEEP_AFTER && deep_sleep() {
        DEEP_TICK
    } else if quiet >= SLEEPY_AFTER {
        SLEEPY_TICK
    } else {
        IDLE_TICK
    }
}

/// [`DEEP_TICK`] is on unless `LIGHTCRAFT_DEEP_IDLE=0` (read once): the switch an energy comparison of the two runs on.
fn deep_sleep() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LIGHTCRAFT_DEEP_IDLE").is_none_or(|v| v != "0"))
}

/// The event queue: the engine thread pushes, [`Host::poll`] drains.
#[derive(Default)]
struct Events {
    queue: Mutex<(VecDeque<Value>, bool)>,
    cv: Condvar,
    /// Events pushed so far (what tells a tick that said nothing from one that did).
    pushed: std::sync::atomic::AtomicU64,
}

impl Events {
    fn push(&self, e: Value) {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner).0.push_back(e);
        self.pushed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.cv.notify_all();
    }

    fn pushed(&self) -> u64 {
        self.pushed.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn wake(&self) {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner).1 = true;
        self.cv.notify_all();
    }

    fn poll(&self, timeout: Duration) -> Vec<Value> {
        let deadline = Instant::now() + timeout;
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        while q.0.is_empty() && !q.1 {
            let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else { break };
            q = self.cv.wait_timeout(q, left).unwrap_or_else(PoisonError::into_inner).0;
        }
        q.1 = false;
        let n = q.0.len().min(MAX_EVENTS);
        q.0.drain(..n).collect()
    }
}

/// The engine, running on its own thread.
pub struct Host {
    tx: Sender<Msg>,
    events: Arc<Events>,
    leases: Arc<Leases>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Host {
    /// Start the engine: open the library `config` names (or the demo), start its thread, and run
    /// the automation script if there is one. Returns the host and what was opened
    /// (`{library, photos, demo, warnings}`).
    pub fn open(config: OpenConfig) -> Result<(Host, Value), String> {
        Self::open_with(config, Arc::new(Leases::default()))
    }

    /// [`Self::open`], handing pictures out through `leases` (one registry for every engine of a
    /// process, so a token alone names its buffer: a frontend releases it by token).
    pub fn open_with(config: OpenConfig, leases: Arc<Leases>) -> Result<(Host, Value), String> {
        let (tx, rx) = channel();
        let (opened_tx, opened_rx) = channel();
        let events = Arc::new(Events::default());
        let (ev, ls, wake) = (events.clone(), leases.clone(), tx.clone());
        let script_tx = tx.clone();
        let control_tx = tx.clone();
        // the opener waits for it here and every caller waits on it after: at their class, not std's default
        let qos = lightcraft_sysmem::Qos::current();
        lightcraft_engine::name_pool_threads();
        let thread = std::thread::Builder::new()
            .name("lc-engine".into())
            .spawn(move || {
                qos.apply();
                let started = lightcraft_engine::guard::catch("starting the engine", || Engine::start(&config, ev, ls, wake)).and_then(|r| r);
                let mut engine = match started {
                    Ok(engine) => engine,
                    Err(e) => {
                        let _ = opened_tx.send(Err(e));
                        return;
                    }
                };
                let _ = opened_tx.send(Ok(engine.opened.clone()));
                if let Some(script) = config.script.as_deref().filter(|s| !s.is_empty()) {
                    let path = engine.tmp.join(script);
                    script::run(path, script_tx);
                }
                if let Some(port) = control::port_from_env()
                    && let Err(e) = control::start(port, control_tx)
                {
                    log::error!("{e}");
                }
                engine.run(rx);
            })
            .map_err(|e| format!("the engine thread could not start: {e}"))?;
        let opened = opened_rx.recv().map_err(|_| "the engine stopped while starting".to_string())??;
        Ok((Host { tx, events, leases, thread: Mutex::new(Some(thread)) }, opened))
    }

    /// Queue a request (JSON `{id, method, params}`); its answer comes as a `reply` event.
    pub fn submit(&self, request: &[u8]) -> Result<(), ErrorBody> {
        let req: Request = serde_json::from_slice(request).map_err(|e| ErrorBody::new("badRequest", format!("not a request: {e}")))?;
        self.tx.send(Msg::Request(req)).map_err(|_| ErrorBody::new("closed", "the engine has stopped"))
    }

    /// Run a request and wait up to `timeout` for its answer (a `reply` event, as JSON).
    pub fn call(&self, request: &[u8], timeout: Duration) -> Value {
        let req: Request = match serde_json::from_slice(request) {
            Ok(r) => r,
            Err(e) => return Event::err(0, ErrorBody::new("badRequest", format!("not a request: {e}"))).to_value(),
        };
        let id = req.id;
        let (reply_tx, reply_rx) = channel();
        if self.tx.send(Msg::Call(req, reply_tx)).is_err() {
            return Event::err(id, ErrorBody::new("closed", "the engine has stopped")).to_value();
        }
        match reply_rx.recv_timeout(timeout) {
            Ok(e) => e.to_value(),
            Err(_) => Event::err(id, ErrorBody::new("timeout", "no answer in time")).to_value(),
        }
    }

    /// The events since the last poll, waiting up to `timeout` for one (or for [`Self::wake`]).
    pub fn poll(&self, timeout: Duration) -> Vec<Value> {
        self.events.poll(timeout)
    }

    /// A waiting [`Self::poll`] returns now.
    pub fn wake(&self) {
        self.events.wake();
    }

    /// The buffers handed out across the ABI.
    pub fn leases(&self) -> &Leases {
        &self.leases
    }

    /// Save, stop the renders and end the engine thread, waiting up to `timeout` for it.
    /// Requests after this are refused (`closed`). Idempotent.
    pub fn close(&self, timeout: Duration) {
        let Some(thread) = self.thread.lock().unwrap_or_else(PoisonError::into_inner).take() else { return };
        let _ = self.tx.send(Msg::Close);
        let t0 = Instant::now();
        while !thread.is_finished() && t0.elapsed() < timeout {
            std::thread::sleep(Duration::from_millis(5));
        }
        if thread.is_finished() {
            if thread.join().is_err() {
                log::error!("the engine thread ended with a panic");
            }
        } else {
            log::warn!("the engine thread is still busy after {timeout:?}; not waiting for it");
        }
        self.events.wake();
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.close(Duration::from_secs(5));
    }
}

/// Collects finished renders' pixels (the scheduler keeps only their facts: a frontend that isn't
/// Rust keeps its own copy, so holding them here too would count every picture twice).
#[derive(Default)]
struct Collect(Vec<(Slot, Rgba8, Option<Arc<HdrPicture>>)>);

impl Present<()> for Collect {
    fn make(&mut self, slot: Slot, image: Rgba8) {
        self.0.push((slot, image, None));
    }
    fn update(&mut self, slot: Slot, image: Rgba8, _: &mut ()) {
        self.0.push((slot, image, None));
    }
    /// (called right after the `make` or `update` of the same render: its picture's HDR rendition, or none)
    fn set_hdr(&mut self, slot: Slot, hdr: Option<Arc<HdrPicture>>, _: &mut ()) {
        if let Some(last) = self.0.iter_mut().rev().find(|(s, ..)| *s == slot) {
            last.2 = hdr;
        }
    }
}

/// What lives on the engine thread.
struct Engine {
    session: Session,
    sched: Scheduler<()>,
    events: Arc<Events>,
    leases: Arc<Leases>,
    tmp: PathBuf,
    /// The app's home folder (`OpenConfig::home`): where its libraries are kept, and what `~/` in a path means.
    home: Option<PathBuf>,
    /// Whose rules started the engine (where libraries are kept, whether one may be deleted here).
    profile: Profile,
    demo: bool,
    opened: Value,
    state: Option<HostState>,
    activity: Option<(Vec<lightcraft_engine::activity::TaskInfo>, Instant)>,
    /// The held work sent with it.
    held: Vec<lightcraft_engine::work::HeldWork>,
    /// `uiRequest`s sent to the frontend, by id, waiting for `ui.reply`.
    ui_pending: HashMap<u64, (u64, Sender<Event>)>,
    next_ui: u64,
    busy: bool,
    /// Idle ticks in a row in which nothing happened ([`SLEEPY_TICK`]).
    quiet: u32,
    /// Self-hosted sync: requests in flight on worker threads ([`crate::sync`]).
    sync: crate::sync::Driver,
    sync_exec: Box<dyn Fn(Task, Sender<Done>)>,
    /// The app is in front (`host.lifecycle`): coming back pulls from the server at once.
    in_front: bool,
    /// The frontend prepares exports itself before the engine runs them (`host.prepareExports`: a native frontend that draws their
    /// pictures or writes formats the engine has no encoder for): a script's or the control channel's `app.export` goes to it.
    prepares_exports: bool,
    /// A phone's or tablet's host (`Profile::Mobile`): the app is suspended out of sight, so the models' runs stop
    /// when it leaves the screen and start again when it is back.
    mobile: bool,
    /// When the frontend last asked for something (the user is at work: background scans hold back).
    last_request: Instant,
    /// When the loupe's histogram last went out with a picture (see `DRAFT_HISTOGRAM_EVERY`).
    histogram_sent: Option<Instant>,
    /// When face recognition's scan is pumped next ([`crate::faces`]).
    faces_next: Instant,
    /// When the camera's focus points are read next (`focus.pump`).
    focus_next: Instant,
    /// How far that scan is (`HostState::faces`).
    faces_scan: Option<Value>,
    /// The steps of this thread that took [`SLOW_STEP`] or more, until `host.slow` asks: what, how long, when.
    slow: SlowSteps,
    /// `app.export` running on its worker: answered when it ends.
    export: Option<PendingExport>,
    /// `enhance.superRes` running on its worker: answered when it ends.
    super_res: Option<PendingSuperRes>,
    /// Find Similar Photos under way, answered when it ends.
    similar: Option<PendingSimilar>,
    /// Photo Merge: its previews and full merges (`host.merge.*`), the preview request waiting for
    /// its picture, and a counter for the pictures' keys.
    merge: crate::merge::Runner,
    merge_preview: Option<(u64, Option<Sender<Event>>)>,
    merge_shown: u64,
    /// The contact sheet preview being drawn: its cancel flag, set when a newer one starts.
    sheet_preview: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Export with Previous runs so far (each writes into a staging folder of its own).
    export_runs: u64,
    /// Lightroom catalog inspection or import on its workers, and the request answered when it ends.
    lightroom: crate::lightroom::Runner,
    lightroom_reply: Option<(u64, Option<Sender<Event>>)>,
    /// The server administration session and its requests in flight (`host.admin.*`).
    admin: admin::Admin,
    /// The zoom window last asked for (`render.view {zoom}`): its image event says where it goes.
    region: Option<RegionShown>,
    /// The edit (`edit_of`) of the loupe's latest renders, by their key: a drag's drafts come back after newer ones were asked for.
    drawn_edits: VecDeque<(u64, u64)>,
    /// The system ends the app past a memory limit (a phone): a zoomed view keeps one window's stages.
    memory_limited: bool,
    /// `import.scan` running on its worker, and the candidates of the last one (`render.candidate`).
    scan: Option<PendingScan>,
    candidates: Vec<lightcraft_engine::import::ImportCandidate>,
    /// `import.start` running: answered when it ends.
    import: Option<PendingImport>,
    /// `library.browse` reading its folder on a worker (`crate::browse`): answered when it ends.
    browse: Option<browsing::PendingBrowse>,
    /// Wakes the thread (a worker has something for it).
    wake: Sender<Msg>,
    /// Previews asked for (`render.variant`) and not rendered yet: asked again every tick (the
    /// scheduler drops variants nobody has asked for lately), for a while.
    variants: HashMap<u64, (lightcraft_engine::media::RenderJob, Instant)>,
    /// Grid thumbnails asked for (`render.thumb`: size and priority) that have no picture yet, while the
    /// frontend lists them as on screen (`render.retain`): asked again every tick, because the engine
    /// downloads a synced photo's mini preview only while its cell keeps asking, and renders again once
    /// it has landed. (A frontend asks once, when the cell appears.)
    thumbs_wanted: HashMap<PhotoId, (usize, u32)>,
    /// The files handed to an external editor (`host.editIn`), watched for what it saves.
    edits: crate::external_edit::Watch,
}

/// A scan for the import review the frontend asked for.
struct PendingScan {
    id: u64,
    reply: Option<Sender<Event>>,
    scan: crate::import::Scan,
}

/// An import the frontend asked for: its batches are added to the catalog on this thread as its
/// worker readies them.
struct PendingImport {
    id: u64,
    reply: Option<Sender<Event>>,
    run: crate::import::Run,
    tally: crate::import::Tally,
    /// Its row in the activity stack (✕ stops it: no further files are started).
    guard: lightcraft_engine::activity::TaskGuard,
    undo0: usize,
    cancelled: bool,
}

/// Wakes the engine thread when an import's worker has readied a batch.
struct WakeOnReady(Sender<Msg>);

impl crate::import::Watch for WakeOnReady {
    fn ready(&self) {
        let _ = self.0.send(Msg::Wake);
    }
}

/// An export the frontend asked for, running in the background ([`crate::export::Batch`]): the
/// request it answers when it ends.
struct PendingExport {
    id: u64,
    reply: Option<Sender<Event>>,
    batch: crate::export::Batch,
}

/// A zoom window asked for: its render's key, the zoomed frame it is cut from and where.
#[derive(Clone, Copy)]
struct RegionShown {
    key: u64,
    edit: u64,
    full: (usize, usize),
    window: lightcraft_engine::pipeline::PixelWindow,
}

/// What `job`'s picture shows of the photo, whatever size and quality it is rendered at: its settings, its layers' and what is
/// drawn over it. The loupe's picture and the zoom window over it are of one edit when these are equal.
fn edit_of(job: &lightcraft_engine::RenderJob) -> u64 {
    let r = &job.request;
    let mut h = lightcraft_preview::Hasher128::new();
    h.u64(job.photo.0).u64(job.settings.hash64()).u64(r.overlay.key()).u64(r.proof.map_or(0, |p| p.key())).u64(u64::from(r.apply_crop));
    for l in &job.layers {
        h.u64(l.job.settings.hash64());
    }
    h.finish().0 as u64
}

/// The largest picture a native frontend draws in one piece (a window is at most this wide).
const TEXTURE_SIDE: usize = 8192;

/// Super Resolution under way, answered when it ends.
struct PendingSuperRes {
    id: u64,
    reply: Option<Sender<Event>>,
    running: crate::superres::Running,
}

/// Find Similar Photos under way, answered when it ends.
struct PendingSimilar {
    id: u64,
    reply: Option<Sender<Event>>,
    running: crate::similar::Running,
}

impl Engine {
    fn start(config: &OpenConfig, events: Arc<Events>, leases: Arc<Leases>, wake: Sender<Msg>) -> Result<Engine, String> {
        let desktop = config.profile == Profile::Desktop;
        let available = config.available_memory.and_then(|m| usize::try_from(m).ok()).or_else(lightcraft_sysmem::available_memory);
        crate::startup::set_memory_budget_for(config.profile, available);
        let tmp = config.tmp.as_deref().map_or_else(std::env::temp_dir, PathBuf::from);
        crate::startup::clean_staging(&tmp);
        let mut warnings = Vec::new();
        let (mut session, demo) = if config.demo {
            (Session::with_demo().with_fs().with_system_clock(), true)
        } else {
            // (`~/…`: a library kept inside the app's home folder, whose path an iOS container changes with each update)
            let library = config.library.as_deref().map(|l| crate::libraries::expand(l, config.home.as_deref().map(Path::new)).into_os_string());
            let dir = crate::startup::library_dir_for(config.profile, library, config.home.clone().map(Into::into));
            // a library the user chose is never made anew where it was (a disk or network share that isn't connected)
            if config.chosen
                && let Some(why) = dir.as_deref().and_then(|d| crate::libraries::missing(d, true))
            {
                log::error!("{why}");
                return Err(why);
            }
            if desktop || config.chosen {
                // never a demo in the library's place: the user closes the other LightCraft or chooses another library
                (crate::startup::open_session_or_err(dir.as_deref(), !config.empty)?, false)
            } else {
                let (session, fallback) = crate::startup::open_session_seeded(dir.as_deref(), !config.empty);
                let demo = fallback.is_some();
                warnings.extend(fallback);
                (session, demo)
            }
        };
        // (the library is open and holds memory of its own: the caches get a third of what is left, not of what the app could use before)
        let launch = lightcraft_engine::memory::budget();
        let now = crate::startup::budget_after_open(config.profile, launch, lightcraft_sysmem::available_memory());
        if now < launch {
            session.set_memory_budget(now);
            log::info!("memory: library open, budget {} MB (was {} MB)", now >> 20, launch >> 20);
        }
        if desktop {
            crate::startup::configure_desktop(&mut session);
        } else {
            let home = config.home.as_deref().map(std::ffi::OsStr::new);
            crate::startup::configure_enhancer(&mut session.enhancer, home, available);
            // (on a phone, what the app may use decides which Generative Expand models it is offered, and whether the
            // search model runs there; the simulator reports no limit: `LIGHTCRAFT_APP_MEMORY_MB` says one there, to try them)
            let said = || std::env::var("LIGHTCRAFT_APP_MEMORY_MB").ok()?.trim().parse::<usize>().ok()?.checked_mul(1 << 20);
            session.set_app_memory(available.or_else(said));
            session.face_models_dir = crate::startup::face_models_dir(home);
            // (a build with the models' code can search, read text, find faces and check photos on the phone)
            session.vision.dir = crate::startup::vision_models_dir(home);
        }
        // (the models the frontend runs itself, and where it downloads them from)
        session.enhancer.host_models = config.host_models.clone();
        // the photo-library originals the app fetches are staged with its picks (moved into the library when opened)
        session.set_photo_library_staging(Some(crate::startup::staging(&tmp).0));
        // searches by description and indexing run off the engine thread (as in egui); the tick applies them
        session.vision.background = true;
        // (indexing runs on lowered threads of its own, half the processors: a phone's below the default, a desktop's at
        // the lowest priority, on Apple silicon its efficiency cores)
        let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
        session.vision.index_threads = crate::startup::index_threads(config.profile, cores);
        session.vision.index_lowest = crate::startup::index_lowest(config.profile);
        // (the text in photos read by the frontend's reader, the system's own models, when it supplies one)
        session.vision.use_host_reader = true;
        let sched = match config.render_threads {
            Some(n) => Scheduler::with_worker_threads(n),
            None => Scheduler::default(),
        };
        let sync_wake = wake.clone();
        let host_wake = wake.clone();
        sched.set_notify(Some(Arc::new(move || {
            let _ = wake.send(Msg::Wake);
        })));
        let sync_exec = Box::new(crate::sync::native_exec(move || {
            let _ = sync_wake.send(Msg::Wake);
        }));
        let library = session.library.as_ref().filter(|l| l.on_disk).map(|l| l.dir.display().to_string());
        // (a lock the library's disk can't hold, as on some network shares; a thumbnail folder that isn't there)
        warnings.extend(session.take_library_warnings());
        let edits = crate::external_edit::Watch::load(&session);
        let opened = json!({"library": library, "photos": session.catalog.len(), "demo": demo, "warnings": warnings});
        Ok(Engine {
            session,
            sched,
            events,
            leases,
            tmp,
            home: config.home.as_deref().filter(|h| !h.is_empty()).map(PathBuf::from),
            profile: config.profile,
            demo,
            opened,
            state: None,
            activity: None,
            held: Vec::new(),
            ui_pending: HashMap::new(),
            next_ui: 0,
            busy: false,
            quiet: 0,
            sync: crate::sync::Driver::default(),
            sync_exec,
            in_front: true,
            prepares_exports: false,
            mobile: !desktop,
            last_request: Instant::now(),
            histogram_sent: None,
            faces_next: Instant::now(),
            focus_next: Instant::now(),
            faces_scan: None,
            slow: SlowSteps::default(),
            export: None,
            lightroom: Default::default(),
            lightroom_reply: None,
            admin: Default::default(),
            super_res: None,
            similar: None,
            merge: crate::merge::Runner::default(),
            merge_preview: None,
            merge_shown: 0,
            sheet_preview: None,
            export_runs: 0,
            region: None,
            drawn_edits: VecDeque::new(),
            memory_limited: available.is_some(),
            scan: None,
            candidates: Vec::new(),
            import: None,
            browse: None,
            wake: host_wake,
            variants: HashMap::new(),
            thumbs_wanted: HashMap::new(),
            edits,
        })
    }

    fn run(&mut self, rx: Receiver<Msg>) {
        loop {
            let wait = tick_wait(self.busy, self.quiet);
            let first = match rx.recv_timeout(wait) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let (asked, said) = (first.is_some(), self.events.pushed());
            let mut close = false;
            for msg in first.into_iter().chain(std::iter::from_fn(|| rx.try_recv().ok())) {
                if self.handle(msg) {
                    close = true;
                    break;
                }
            }
            if close {
                self.shutdown();
                return;
            }
            let t0 = Instant::now();
            if let Err(e) = lightcraft_engine::guard::catch("the engine's tick", || self.tick()) {
                self.events.push(Event::Message { text: e, level: "error".into() }.to_value());
            }
            if trace::on() && t0.elapsed() >= Duration::from_millis(1) {
                trace::line(&format!("tick {:.2} ms", t0.elapsed().as_secs_f64() * 1e3));
            }
            self.note_slow("tick", t0);
            // (quiet: nobody asked, nothing was said, no render, task or face scan is running)
            let running = self.busy || self.faces_scan.is_some() || self.activity.as_ref().is_some_and(|(tasks, _)| !tasks.is_empty());
            self.quiet = if asked || running || self.events.pushed() != said { 0 } else { self.quiet.saturating_add(1) };
        }
        self.shutdown();
    }

    /// Handle one message; true when the engine should stop.
    fn handle(&mut self, msg: Msg) -> bool {
        let named = match &msg {
            Msg::Request(req) | Msg::Call(req, _) => Some((trace::name(req), Instant::now())),
            _ => None,
        };
        let stop = self.handle_msg(msg);
        if let Some((name, t0)) = named {
            if trace::on() {
                trace::line(&format!("{name} {:.2} ms", t0.elapsed().as_secs_f64() * 1e3));
            }
            self.note_slow(&name, t0);
        }
        stop
    }

    /// Keep `what`, begun at `t0`, when it took [`SLOW_STEP`] or more (`host.slow`).
    fn note_slow(&mut self, what: &str, t0: Instant) {
        let now = Instant::now();
        self.slow.note(what, now.saturating_duration_since(t0), now);
    }

    fn handle_msg(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Wake => false,
            Msg::Close => true,
            Msg::Request(req) => {
                let id = req.id;
                let reply = self.answer(req, None);
                if let Some(e) = reply {
                    self.events.push(e.to_value());
                } else {
                    log::debug!("request {id} answered later");
                }
                false
            }
            Msg::Call(req, reply_tx) => {
                if let Some(e) = self.answer(req, Some(&reply_tx)) {
                    let _ = reply_tx.send(e);
                }
                false
            }
        }
    }

    /// The answer to `req`, or `None` when it comes later (a `uiRequest` forwarded to the frontend).
    fn answer(&mut self, req: Request, call: Option<&Sender<Event>>) -> Option<Event> {
        let id = req.id;
        if req.method != "host.state" {
            self.last_request = Instant::now();
        }
        if req.method.starts_with("ui.") && req.method != "ui.reply" && req.method != "ui.render" && req.method != "ui.menu.invoke" {
            let Some(reply) = call else {
                return Some(Event::err(id, ErrorBody::new("unknownMethod", format!("`{}` is answered by the UI itself", req.method))));
            };
            self.next_ui += 1;
            self.ui_pending.insert(self.next_ui, (id, reply.clone()));
            self.events.push(Event::UiRequest { id: self.next_ui, method: req.method, params: req.params }.to_value());
            return None;
        }
        // scanning and importing run on workers: answered when they end
        if req.method == "import.scan" || req.method == "import.start" {
            let scan = req.method == "import.scan";
            return lightcraft_engine::guard::catch(&format!("`{}`", req.method), || {
                if scan { self.start_scan(id, call, &req.params) } else { self.start_import(id, call, &req.params) }
            })
            .unwrap_or_else(|e| Some(Event::err(id, ErrorBody::new("panic", e))));
        }
        // Export Now runs on a worker (its row in the activity stack, ✕ stops it): answered when it ends
        if matches!(req.method.as_str(), "engine.execute" | "ui.menu.invoke" | "command")
            && req.params.get("command").or(req.params.get("id")).and_then(Value::as_str) == Some("app.export")
        {
            let params = req.params.get("params").cloned().filter(|v| !v.is_null()).unwrap_or_else(|| json!({}));
            // a script's or the control channel's, for a frontend that prepares its exports: it runs it as its own (`ui.export`, which
            // comes back here as the frontend's request), so a script exports what the frontend's Share does
            if let Some(reply) = call.filter(|_| self.prepares_exports) {
                self.next_ui += 1;
                self.ui_pending.insert(self.next_ui, (id, reply.clone()));
                self.events.push(Event::UiRequest { id: self.next_ui, method: "ui.export".into(), params }.to_value());
                return None;
            }
            return lightcraft_engine::guard::catch("`app.export`", || self.start_export(id, call, &params))
                .unwrap_or_else(|e| Some(Event::err(id, ErrorBody::new("panic", e))));
        }
        // a contact sheet is made on a worker (its row in the activity stack; a preview gives way to a newer one)
        if matches!(req.method.as_str(), "engine.execute" | "ui.menu.invoke" | "command")
            && req.params.get("command").or(req.params.get("id")).and_then(Value::as_str) == Some("export.contactSheet")
        {
            let params = req.params.get("params").cloned().filter(|v| !v.is_null()).unwrap_or_else(|| json!({}));
            return lightcraft_engine::guard::catch("`export.contactSheet`", || self.start_contact_sheet(id, call, &params))
                .unwrap_or_else(|e| Some(Event::err(id, ErrorBody::new("panic", e))));
        }
        // a Lightroom catalog is read and imported on workers (its row in the activity stack): answered
        // when it ends; `{status: true, cancel?}` answers at once
        if matches!(req.method.as_str(), "engine.execute" | "ui.menu.invoke" | "command")
            && let Some(command @ ("library.inspectLightroom" | "library.importLightroom")) =
                req.params.get("command").or(req.params.get("id")).and_then(Value::as_str)
        {
            let command = command.to_string();
            let params = req.params.get("params").cloned().filter(|v| !v.is_null()).unwrap_or_else(|| json!({}));
            return lightcraft_engine::guard::catch(&format!("`{command}`"), || self.start_lightroom(id, call, &command, &params))
                .unwrap_or_else(|e| Some(Event::err(id, ErrorBody::new("panic", e))));
        }
        // Super Resolution likewise (Enlarging, with its ✕): answered with the new photo when it ends
        if matches!(req.method.as_str(), "engine.execute" | "ui.menu.invoke" | "command")
            && req.params.get("command").or(req.params.get("id")).and_then(Value::as_str) == Some("enhance.superRes")
        {
            let params = req.params.get("params").cloned().filter(|v| !v.is_null()).unwrap_or_else(|| json!({}));
            return lightcraft_engine::guard::catch("`enhance.superRes`", || self.start_super_res(id, call, &params))
                .unwrap_or_else(|e| Some(Event::err(id, ErrorBody::new("panic", e))));
        }
        // Find Similar Photos likewise: it asks the library's server, or reads every photo the first time
        if matches!(req.method.as_str(), "engine.execute" | "ui.menu.invoke" | "command")
            && req.params.get("command").or(req.params.get("id")).and_then(Value::as_str) == Some("library.findSimilar")
        {
            let params = req.params.get("params").cloned().filter(|v| !v.is_null()).unwrap_or_else(|| json!({}));
            return lightcraft_engine::guard::catch("`library.findSimilar`", || self.start_similar(id, call, &params))
                .unwrap_or_else(|e| Some(Event::err(id, ErrorBody::new("panic", e))));
        }
        // Export with Previous: the last export's options, for the photos chosen now; on a worker like Export Now
        if req.method == "host.exportPrevious" {
            let Some(prev) = self.session.last_export.clone() else {
                return Some(Event::err(id, ErrorBody::new("other", "nothing exported yet: use Export…")));
            };
            let mut params = lightcraft_engine::export::ExportOptions::known_keys_only(&prev);
            if let Some(o) = params.as_object_mut() {
                o.remove("ids");
                o.remove("id");
                // no folder of the user's (a phone shares what it writes): a staging one of its own
                if !o.contains_key("dir") {
                    self.export_runs += 1;
                    let dir = crate::startup::staging(&self.tmp).1.join(format!("previous-{}", self.export_runs));
                    if let Err(e) = std::fs::create_dir_all(&dir) {
                        return Some(Event::err(id, ErrorBody::new("other", format!("{}: {e}", dir.display()))));
                    }
                    o.insert("dir".into(), json!(dir.to_string_lossy()));
                    o.insert("conflict".into(), json!("unique"));
                }
            }
            return lightcraft_engine::guard::catch("`host.exportPrevious`", || self.start_export(id, call, &params))
                .unwrap_or_else(|e| Some(Event::err(id, ErrorBody::new("panic", e))));
        }
        // showing a Local folder reads it on a worker (`crate::browse`): answered when it ends
        if matches!(req.method.as_str(), "engine.execute" | "ui.menu.invoke" | "command")
            && req.params.get("command").or(req.params.get("id")).and_then(Value::as_str) == Some("library.browse")
        {
            let params = req.params.get("params").cloned().filter(|v| !v.is_null()).unwrap_or_else(|| json!({}));
            return lightcraft_engine::guard::catch("`library.browse`", || self.start_browse(id, call, &params))
                .unwrap_or_else(|e| Some(Event::err(id, ErrorBody::new("panic", e))));
        }
        // a Local folder's subfolders, listed on a worker (a network share can take long)
        if req.method == "host.local.subfolders" {
            return self.list_subfolders(id, call, &req.params);
        }
        // the server's admin API (`host.admin.*`): on a worker, answered when the server has
        if req.method.starts_with("host.admin.") || req.method == "host.sync.checkLogin" || req.method == "host.ai.relay" {
            return lightcraft_engine::guard::catch(&format!("`{}`", req.method), || self.start_admin(id, call, &req.method, &req.params))
                .unwrap_or_else(|e| Some(Event::err(id, ErrorBody::new("panic", e))));
        }
        // a merge preview: answered when its picture is drawn (a newer one answers the older "cancelled")
        if req.method == "host.merge.preview" {
            return lightcraft_engine::guard::catch("`host.merge.preview`", || self.start_merge_preview(id, call, &req.params))
                .unwrap_or_else(|e| Some(Event::err(id, ErrorBody::new("panic", e))));
        }
        let method = req.method.clone();
        let result = lightcraft_engine::guard::catch(&format!("`{method}`"), || self.dispatch(&req.method, &req.params))
            .unwrap_or_else(|e| Err(ErrorBody::new("panic", e)));
        Some(match result {
            Ok(v) => Event::ok(id, v),
            Err(e) => Event::err(id, e),
        })
    }

    fn dispatch(&mut self, method: &str, p: &Value) -> Result<Value, ErrorBody> {
        let bad = |msg: &str| ErrorBody::new("badParams", format!("`{method}`: {msg}"));
        let photo = |p: &Value, s: &Session| p.get("photo").and_then(Value::as_u64).map(PhotoId).or(s.active());
        let size = |v: Option<&Value>| v.and_then(Value::as_u64).map(|n| n.clamp(8, 16384) as usize);
        match method {
            "engine.execute" | "ui.menu.invoke" | "command" => {
                let cmd = p.get("command").or(p.get("id")).and_then(Value::as_str).ok_or_else(|| bad("missing `command`"))?;
                let params = p.get("params").cloned().filter(|v| !v.is_null()).unwrap_or_else(|| json!({}));
                self.session.execute(cmd, &params).map_err(|e| ErrorBody::engine(&e))
            }
            "engine.commands" => {
                let mut v: Vec<Value> = self.session.commands().into_iter().map(|c| serde_json::to_value(c).unwrap_or_default()).collect();
                v.push(crate::export::command_info(&self.session));
                Ok(Value::Array(v))
            }
            "host.state" => Ok(serde_json::to_value(self.snapshot()).unwrap_or_default()),
            "host.slow" => Ok(self.slow.take(Instant::now())),
            // what memory the engine holds: its caches (`library.memory`) and the views' stage caches; and what
            // the system still lets the app use before it ends it (iOS)
            "host.memory" => {
                Ok(json!({"engine": self.session.memory_report(), "views": self.sched.memory(), "left": lightcraft_sysmem::available_memory()}))
            }
            "host.uiCommands" => Ok(Value::Array(
                crate::ui_commands::UI_COMMANDS
                    .iter()
                    .map(|(id, label, shortcut, menu)| json!({"id": id, "label": label, "shortcut": shortcut, "menu": menu}))
                    .collect(),
            )),
            // the keys no command declares itself (secondary keys, the rating and label digits) and the
            // commands that share a key by context (`crate::keys`)
            "host.keyBindings" => Ok(json!({
                "fixed": crate::keys::FIXED_KEYS
                    .iter()
                    .map(|(shortcut, command, params)| json!({"shortcut": shortcut, "command": command, "params": serde_json::from_str::<Value>(params).unwrap_or_else(|_| json!({}))}))
                    .collect::<Vec<_>>(),
                "contextual": crate::keys::CONTEXTUAL.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
            })),
            // the sidebar's arrangement, which the app keeps: `{layout?, command?, params?}` → the
            // arrangement after one of the `view.sidebar*` commands, and the sections shown
            // Local's places (`crate::local`) from the roots and hidden places the app keeps: `{roots, hidden,
            // browseRoot?, command?: addRoot | hide | restoreHidden, path?}` → `{roots, hidden, places, owner, browseRoot, current}`
            "host.local" => self.local_places(p).map_err(|e| bad(&e)),
            // the libraries the app offers, switching to another without a restart, a new one, deleting one
            // (`libraries`): the recent list is the app's, passed in and given back
            "host.libraries" => self.libraries(p),
            "host.library.open" => self.open_library(p),
            "host.library.new" => self.new_library(p),
            "host.library.delete" => self.delete_library(p),
            "host.sidebar" => {
                let mut layout = p.get("layout").cloned().map(crate::sidebar::SidebarLayout::from).unwrap_or_default();
                if let Some(command) = p.get("command").and_then(Value::as_str) {
                    crate::sidebar::command(&mut layout, command, p.get("params").unwrap_or(&Value::Null)).map_err(|e| bad(&e))?;
                }
                let shown: Vec<&str> = layout.shown().map(|s| s.id()).collect();
                Ok(json!({"layout": layout, "shown": shown}))
            }
            // Photo ▸ Edit In (`crate::external_edit`): the copy to hand to the editor, what it saved coming
            // back, the originals themselves, and what a phone's share sheet sends back by name
            "host.editIn" => self.edits.start(&mut self.session, p).map_err(|e| ErrorBody::engine(&e)),
            "host.editIn.check" => self.check_external_edits().map_err(|e| ErrorBody::engine(&e)),
            "host.editIn.originals" => crate::external_edit::originals(&self.session, p).map_err(|e| ErrorBody::new("other", e)),
            "host.editIn.claim" => {
                let paths: Vec<String> =
                    p.get("paths").and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
                let (r, text) = self.edits.claim(&mut self.session, &paths).map_err(|e| ErrorBody::engine(&e))?;
                self.note_external_edits(text);
                Ok(r)
            }
            // the options of the last merge of `command` (the defaults the first time): what the dialog opens with
            "host.merge.lastOptions" => {
                let command = p.get("command").and_then(Value::as_str).ok_or_else(|| bad("missing `command`"))?;
                serde_json::to_value(crate::merge::last_options(&self.session, command)).map_err(|e| ErrorBody::new("other", e.to_string()))
            }
            "host.merge.start" | "host.merge.last" => {
                let ids = merge_ids(&self.session, p);
                let options = if method == "host.merge.last" {
                    let command = p.get("command").and_then(Value::as_str).ok_or_else(|| bad("missing `command`"))?;
                    crate::merge::last_options(&self.session, command)
                } else {
                    merge_options(p)
                };
                // the photos as the frontend's own raw decoder developed them (none: the engine decodes them)
                let developed: Vec<crate::merge::Developed> = match p.get("developed") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(v) => serde_json::from_value(v.clone()).map_err(|e| bad(&format!("`developed`: {e}")))?,
                };
                self.merge.start_developed(&mut self.session, &options, &ids, &developed).map_err(|e| ErrorBody::new("other", e))?;
                self.busy = true;
                Ok(json!({"started": true, "photos": ids.len()}))
            }
            "host.merge.cancel" => {
                self.merge.cancel_preview();
                if let Some((id, reply)) = self.merge_preview.take() {
                    Self::reply(&self.events, reply, Event::err(id, ErrorBody::new("cancelled", "the merge preview was closed")));
                }
                Ok(json!({}))
            }
            // the display can (or no longer can) show the range above SDR white: an HDR edit's `main`
            // and `region` pictures then come with an `hdr` rendition, as soon as they render again
            "render.hdrDisplay" => {
                let on = p.get("on").and_then(Value::as_bool).ok_or_else(|| bad("missing `on`"))?;
                self.sched.set_hdr_display(on);
                self.busy = true;
                Ok(json!({}))
            }
            // the screen is Display P3 (an Apple device's): previews render into its primaries from now on, so colours
            // outside sRGB show; the histogram and the clipping view count the picture as shown, the cached previews stay
            // sRGB (`display::Display::screen_histogram`). `srgb`: as before
            "render.displaySpace" => {
                let display = match p.get("space").and_then(Value::as_str) {
                    Some("displayP3") => Some(Arc::new(lightcraft_engine::display::Display::display_p3().map_err(|e| ErrorBody::new("other", e))?)),
                    Some("srgb") => None,
                    _ => return Err(bad("`space` is `displayP3` or `srgb`")),
                };
                self.sched.set_display(display);
                self.busy = true;
                Ok(json!({}))
            }
            // `{on}`: the frontend prepares exports itself (see `prepares_exports`)
            "host.prepareExports" => {
                self.prepares_exports = p.get("on").and_then(Value::as_bool).ok_or_else(|| bad("missing `on`"))?;
                Ok(json!({"on": self.prepares_exports}))
            }
            "host.lifecycle" => {
                let event = p.get("event").and_then(Value::as_str).ok_or_else(|| bad("missing `event`"))?;
                self.lifecycle(event).map_err(|e| bad(&e))?;
                Ok(json!({}))
            }
            // The app checked who the person is itself (Face ID, Touch ID, the device passcode): only this host can
            // say so, never the engine's commands (the egui apps unlock with the password, `hidden.unlock`).
            "host.hidden.unlock" => {
                self.session.hidden_unlock_by_device();
                Ok(self.session.hidden_status())
            }
            // A forgotten password, after Face ID: the next unlock on a device without Face ID sets a new one.
            "host.hidden.resetPassword" => {
                self.session.hidden_reset_password().map_err(|e| ErrorBody::engine(&e))?;
                Ok(self.session.hidden_status())
            }
            "ui.render" => {
                let id = photo(p, &self.session).ok_or_else(|| bad("no photo"))?;
                let edge = size(p.get("size").or(p.get("longEdge"))).unwrap_or(1600);
                let img = self.session.render_now(id, edge, edge).map_err(|e| ErrorBody::new("other", e))?.image;
                Ok(json!({"width": img.width, "height": img.height}))
            }
            "render.thumb" => {
                let id = p.get("photo").and_then(Value::as_u64).map(PhotoId).ok_or_else(|| bad("missing `photo`"))?;
                let edge = size(p.get("edge")).unwrap_or(256);
                let priority = p.get("priority").and_then(Value::as_u64).map_or(10, |n| n.min(99) as u32);
                self.sched.request_thumb(&mut self.session, id, edge, priority);
                if self.thumbs_wanted.len() >= MAX_WANTED {
                    self.thumbs_wanted.clear();
                }
                self.thumbs_wanted.insert(id, (edge, priority));
                self.busy = true;
                Ok(json!({"slot": Slot::Thumb(id).name()}))
            }
            // the frontend draws these photos' thumbnails differently now, their settings unchanged (a steadied clip once
            // its camera's motion is measured): each one drawn before is drawn again, unasked, its old picture shown until
            // then (`Session::redraw_thumbnails`: its cached thumbnails go and its renders get a new key; `Sched::preview_arrived`
            // asks again)
            "render.redrawThumb" => {
                let photos = p.get("photos").and_then(Value::as_array).ok_or_else(|| bad("missing `photos`"))?;
                for id in photos.iter().filter_map(Value::as_u64).take(1000) {
                    self.session.redraw_thumbnails(PhotoId(id));
                }
                self.busy = true;
                Ok(json!({}))
            }
            "render.view" => {
                let id = photo(p, &self.session).ok_or_else(|| bad("no photo"))?;
                let (w, h) =
                    (size(p.get("width")).ok_or_else(|| bad("missing `width`"))?, size(p.get("height")).ok_or_else(|| bad("missing `height`"))?);
                let apply_crop = p.get("applyCrop").and_then(Value::as_bool).unwrap_or(true);
                // (a screen that maps taps onto the photo asks for it without its film frame)
                let film_frame = p.get("filmFrame").and_then(Value::as_bool).unwrap_or(true);
                let draft = p.get("draft").and_then(Value::as_bool).unwrap_or(false);
                if let Some(pid) = p.get("preset").and_then(Value::as_str) {
                    // resting on a preset: the photo with it, nothing committed (`hover`, its `key` to tell it by).
                    // `replacing`: in place of the last step (another preset applied, which a click would undo first)
                    let preset = self.session.presets.iter().find(|x| x.id == pid).ok_or_else(|| bad(&format!("no preset `{pid}`")))?;
                    let d = self.session.develop_of(id).ok_or_else(|| bad("no such photo"))?;
                    let base = match p.get("replacing").and_then(Value::as_bool) {
                        Some(true) => self.session.undo.last().and_then(|u| undone_develop(&u.op, id, 0)).unwrap_or(d),
                        _ => d,
                    };
                    let amount = p.get("amount").and_then(Value::as_f64).unwrap_or(100.0).clamp(0.0, 200.0) / 100.0;
                    let job = self.session.preview_job(id, w, h, apply_crop, &preset.apply(&base, amount)).ok_or_else(|| bad("no such photo"))?;
                    // (as a string: a u64 doesn't survive every JSON reader)
                    let key = self.sched.job_for(Slot::Hover, job.clone()).key.to_string();
                    self.sched.request(Slot::Hover, job, 105);
                    self.busy = true;
                    return Ok(json!({"slot": Slot::Hover.name(), "key": key}));
                }
                let key;
                let slot = if p.get("before").and_then(Value::as_bool).unwrap_or(false) {
                    let job =
                        self.sched.job_for(Slot::Before, self.session.render_job(id, w, h, true, apply_crop).ok_or_else(|| bad("no such photo"))?);
                    key = job.key;
                    self.sched.request(Slot::Before, job, 90);
                    Slot::Before
                } else {
                    // a drag renders a draft: smaller the slower this host renders (as egui's loupe)
                    // (each slider learns its own: `DraftBudget`)
                    let drag = draft.then(|| self.session.interaction.as_ref().map_or("", |i| i.label.as_str()));
                    let scale = f64::from(self.sched.draft_scale(drag, w as f64 * h as f64));
                    let (dw, dh) = ((w as f64 * scale).round().max(8.0) as usize, (h as f64 * scale).round().max(8.0) as usize);
                    let job = self.session.loupe_job(id, dw, dh, apply_crop).ok_or_else(|| bad("no such photo"))?;
                    let shown = overlay(p.get("overlay"));
                    // soft proofing: the photo as `space` (or a device profile) holds it, out-of-gamut colours marked
                    let proof = match p.get("proof").filter(|v| !v.is_null()) {
                        Some(v) => Some(serde_json::from_value::<lightcraft_pipeline::Proof>(v.clone()).map_err(|e| bad(&format!("`proof`: {e}")))?),
                        None => None,
                    };
                    let job = self
                        .sched
                        .job_for(Slot::Main, if draft { job.draft() } else { job }.with_overlay(shown).with_proof(proof).with_film_frame(film_frame));
                    key = job.key;
                    let edit = edit_of(&job);
                    self.drawn_edits.retain(|(k, _)| *k != key);
                    if self.drawn_edits.len() >= 64 {
                        self.drawn_edits.pop_front();
                    }
                    self.drawn_edits.push_back((key, edit));
                    self.sched.request(Slot::Main, job, 100);
                    // zoomed in: the window on screen at the zoom scale too (a drag keeps the one there is;
                    // a proof is of the whole frame, as egui's)
                    match p.get("zoom") {
                        Some(zoom) if !draft && proof.is_none() => self.request_region(id, (w, h), apply_crop, zoom, shown, film_frame),
                        Some(_) => {}
                        None => self.no_region(),
                    }
                    // until the loupe has this photo: its cached render, embedded preview or thumbnail
                    if self.sched.textures.get(&Slot::Main).is_none_or(|t| t.photo != id)
                        && let Some(q) = self.session.quick_view_job(id, w.max(h), apply_crop)
                    {
                        self.sched.request_quick(Slot::Preview, q, 110);
                    }
                    Slot::Main
                };
                self.busy = true;
                // the render the slot's picture will be once it comes (its image event's `key`), so a UI can say
                // it is still working on it: a string, as JSON numbers past 2^53 lose bits in some readers
                Ok(json!({"slot": slot.name(), "key": key.to_string()}))
            }
            "render.candidate" => {
                let i = p.get("index").and_then(Value::as_u64).ok_or_else(|| bad("missing `index`"))?;
                let edge = size(p.get("edge")).unwrap_or(256);
                let c = usize::try_from(i).ok().and_then(|i| self.candidates.get(i)).cloned().ok_or_else(|| bad("no such candidate"))?;
                let slot = Slot::Import(u32::try_from(i).unwrap_or(u32::MAX));
                if let Some(job) = self.session.candidate_thumb_job(&c, edge, i) {
                    self.sched.request_quick(slot, job, 4);
                    self.busy = true;
                }
                Ok(json!({"slot": slot.name()}))
            }
            "render.variant" => {
                let id = photo(p, &self.session).ok_or_else(|| bad("no photo"))?;
                let edge = size(p.get("edge")).unwrap_or(160);
                let d = self.session.develop_of(id).ok_or_else(|| bad("no such photo"))?;
                let settings = if let Some(pid) = p.get("preset").and_then(Value::as_str) {
                    // over the original photo (framed as it is), not its edit: the presets panel's pictures stay put
                    // while presets are applied, and a B&W one applied doesn't turn every other picture grey
                    let amount = p.get("amount").and_then(Value::as_f64).unwrap_or(100.0) / 100.0;
                    self.session.preset_variant(id, pid, amount).map_err(|e| bad(&e))?
                } else if let Some(profile) = p.get("profile").and_then(Value::as_str) {
                    d.with_profile(profile)
                } else if let Some(v) = p.get("version").and_then(Value::as_u64) {
                    let photo = self.session.catalog.photo(id).ok_or_else(|| bad("no such photo"))?;
                    let version = usize::try_from(v).ok().and_then(|v| photo.versions.get(v)).ok_or_else(|| bad("no such version"))?;
                    (*version.settings).clone()
                } else if let Some(h) = p.get("history").and_then(Value::as_u64) {
                    // an earlier step of the photo's edit (a video of the edit's steps)
                    let photo = self.session.catalog.photo(id).ok_or_else(|| bad("no such photo"))?;
                    let step = usize::try_from(h).ok().and_then(|h| photo.history.get(h)).ok_or_else(|| bad("no such history step"))?;
                    (*step.settings).clone()
                } else if let Some(m) = p.get("merge").filter(|m| m.is_object()) {
                    // settings someone shared, over the photo as it is (the import sheet's preview of a link)
                    d.merged(m).map_err(|e| bad(&e.to_string()))?
                } else if p.get("original").and_then(Value::as_bool) == Some(true) {
                    // as imported, before any edit (the Before of a before/after)
                    self.session.catalog.photo(id).ok_or_else(|| bad("no such photo"))?.import_defaults()
                } else if p.get("edited").and_then(Value::as_bool) == Some(true) {
                    // the photo as it is (Compare, Survey, the filmstrip: several photos large at once)
                    (*d).clone()
                } else {
                    return Err(bad("give `preset`, `profile`, `version`, `history`, `merge`, `original: true` or `edited: true`"));
                };
                // `level: "preview"` draws from the preview-level source (up to 2560 px) when `edge` is past a thumbnail's 512
                // (a video of the edit); the default is the thumbnail level, as the browsers' pictures are
                let level = match p.get("level").and_then(Value::as_str) {
                    None | Some("thumb") => lightcraft_engine::SourceLevel::Thumb,
                    Some("preview") if edge > lightcraft_engine::SourceLevel::Thumb.max_edge() => lightcraft_engine::SourceLevel::Preview,
                    Some("preview") => lightcraft_engine::SourceLevel::Thumb,
                    Some(other) => return Err(bad(&format!("`level` is thumb or preview, not `{other}`"))),
                };
                let job = self.session.variant_job_at(id, &settings, edge, level).ok_or_else(|| bad("no such photo"))?;
                let key = job.key;
                if self.sched.variant(job.clone()).is_none() {
                    self.variants.insert(key, (job, Instant::now()));
                    self.busy = true;
                }
                Ok(json!({"slot": Slot::Variant(key).name()}))
            }
            "render.face" => {
                // a face as People shows it: `rect` as people.list and faces.person give it (on the upright photo)
                let id = photo(p, &self.session).ok_or_else(|| bad("no photo"))?;
                let edge = size(p.get("edge")).unwrap_or(160);
                let r = p.get("rect").ok_or_else(|| bad("missing `rect`"))?;
                let num = |k: &str, i: usize| r.get(k).or_else(|| r.get(i)).and_then(Value::as_f64).filter(|v| v.is_finite());
                let (Some(x0), Some(y0), Some(x1), Some(y1)) = (num("x0", 0), num("y0", 1), num("x1", 2), num("y1", 3)) else {
                    return Err(bad("`rect` must be {x0, y0, x1, y1} or [x0, y0, x1, y1]"));
                };
                let view = self.session.face_view(id, lightcraft_geom::Rect { x0, y0, x1, y1 });
                let job = self.session.face_job(id, view, edge).ok_or_else(|| bad("no such photo"))?;
                let key = job.key;
                if self.sched.variant(job.clone()).is_none() {
                    self.variants.insert(key, (job, Instant::now()));
                    self.busy = true;
                }
                Ok(json!({"slot": Slot::Variant(key).name()}))
            }
            "render.prefetch" => {
                let (w, h) = (size(p.get("width")).unwrap_or(1024), size(p.get("height")).unwrap_or(1024));
                let photos = p.get("photos").and_then(Value::as_array).ok_or_else(|| bad("missing `photos`"))?;
                for (n, id) in photos.iter().filter_map(Value::as_u64).take(2).enumerate() {
                    if let Some(job) = self.session.loupe_job(PhotoId(id), w, h, true) {
                        self.sched.prefetch(Slot::Prefetch(n as u8), job, PREFETCH_PRIORITY);
                    }
                }
                self.busy = true;
                Ok(json!({}))
            }
            "render.cancel" => {
                let slots = p.get("slots").and_then(Value::as_array).ok_or_else(|| bad("missing `slots`"))?;
                for s in slots.iter().filter_map(Value::as_str) {
                    let slot = Slot::parse(s).ok_or_else(|| bad(&format!("no slot `{s}`")))?;
                    self.sched.cancel(slot);
                }
                Ok(json!({}))
            }
            "render.retain" => {
                let keep: HashSet<PhotoId> =
                    p.get("thumbs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_u64).map(PhotoId).collect();
                let max = p.get("max").and_then(Value::as_u64).map_or(MAX_THUMBS, |n| n.clamp(1, 100_000) as usize);
                self.sched.evict_thumbs_beyond(&keep, max);
                self.thumbs_wanted.retain(|id, _| keep.contains(id));
                Ok(json!({}))
            }
            "ui.reply" => {
                let ui = p.get("id").and_then(Value::as_u64).ok_or_else(|| bad("missing `id`"))?;
                let (id, reply) = self.ui_pending.remove(&ui).ok_or_else(|| bad("no such request"))?;
                let event = match p.get("error") {
                    Some(e) if !e.is_null() => Event::err(id, ErrorBody::new("ui", e.as_str().map_or_else(|| e.to_string(), str::to_string))),
                    _ => Event::ok(id, p.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = reply.send(event);
                Ok(json!({}))
            }
            other => Err(ErrorBody::new("unknownMethod", format!("unknown method `{other}`"))),
        }
    }

    /// Collect finished renders, save, and report what changed.
    fn tick(&mut self) {
        // previews still wanted: asked again (until they render, for a few seconds)
        let now = Instant::now();
        let sched = &mut self.sched;
        self.variants.retain(|_, (job, at)| now.duration_since(*at) < VARIANT_WANTED && sched.variant(job.clone()).is_none());
        if !self.variants.is_empty() {
            self.busy = true;
        }
        // (a synced photo's variant waits for its preview: keep asking the server for it, as a grid cell does every frame)
        for (job, _) in self.variants.values() {
            // (a face the server cuts is no reason to download the whole preview: until the tile can't be had, and the render fails)
            if job.server_tile.is_none() || self.sched.failure(Slot::Variant(job.key)).is_some() {
                self.session.note_thumb_ask(job.photo, true);
            }
        }
        let mut collect = Collect::default();
        let part = Instant::now();
        let polled = self.sched.poll(&mut self.session, &mut collect);
        self.note_slow("tick: renders", part);
        for (slot, image, hdr) in collect.0 {
            let Some(shown) = self.sched.textures.get(&slot) else { continue };
            let (width, height) = (u32::try_from(image.width).unwrap_or(u32::MAX), u32::try_from(image.height).unwrap_or(u32::MAX));
            let name = slot.name();
            let token = self.leases.put_image(&name, Arc::new(image));
            // (the HDR rendition of the same render, a lease of its own)
            let hdr = hdr.map(|h| json!({"token": self.leases.put_hdr(&name, h.clone()), "width": h.width, "height": h.height, "peak": h.peak}));
            // (with a display space every picture is made for it: the loupe's slots render into its primaries, the rest are
            // converted, `display::present`; an HDR picture's 8-bit reduction is Display P3 either way)
            let space = (self.sched.display().is_some() || hdr.is_some()).then_some("displayP3");
            // (with the share of pixels clipped to black and to white: the clipping warnings). A draft's at most every
            // DRAFT_HISTOGRAM_EVERY: a drag sends ~120 pictures a second, each histogram 1,024 numbers to write here and
            // for the frontend to read (~0.5 ms of its event thread a picture), and the frontend keeps the last one
            let histogram = (slot == Slot::Main && with_histogram(shown.draft, self.histogram_sent, Instant::now()))
                .then(|| {
                    shown.histogram.as_ref().map(|h| {
                        let mut v = serde_json::to_value(h).unwrap_or_default();
                        // (an HDR edit's highlights are clipped at its headroom limit, `Histogram::clipping_at`)
                        let limit = self.session.develop_of(shown.photo).map_or(f64::NAN, |d| d.hdr.max_ev);
                        let (lo, hi) = h.clipping_at(limit);
                        v["clipping"] = json!([lo, hi]);
                        v
                    })
                })
                .flatten();
            if histogram.is_some() {
                self.histogram_sent = Some(Instant::now());
            }
            let quick = shown.quick.map(|q| serde_json::to_value(q).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default());
            // a zoom window: where it goes in the zoomed frame
            let region = (slot == Slot::Region).then(|| self.region.filter(|r| r.key == shown.key)).flatten();
            let edit = match slot {
                Slot::Main => self.drawn_edits.iter().find(|(k, _)| *k == shown.key).map(|(_, e)| *e),
                _ => region.map(|r| r.edit),
            };
            let window = region.map(|r| json!({"full": [r.full.0, r.full.1], "x": r.window.x, "y": r.window.y, "w": r.window.w, "h": r.window.h}));
            let event = Event::Image {
                slot: name,
                photo: shown.photo,
                key: shown.key,
                token,
                width,
                height,
                is_final: !shown.draft && shown.quick.is_none(),
                draft: shown.draft,
                quick,
                ms: shown.ms,
                histogram,
                window,
                edit,
                hdr,
                space,
            };
            if trace::on() {
                trace::line(&format!(
                    "image {} {}x{} draft {} final {} render {:.1} ms",
                    slot.name(),
                    width,
                    height,
                    shown.draft,
                    !shown.draft && shown.quick.is_none(),
                    shown.ms
                ));
            }
            self.events.push(event.to_value());
        }
        for (slot, photo, key, error) in polled.failed {
            self.events.push(Event::RenderFailed { slot: slot.name(), photo, key, error }.to_value());
        }
        self.busy = polled.wake_after.is_some_and(|d| d <= BUSY_TICK);
        let part = Instant::now();
        let synced = self.sync.poll(&mut self.session, self.in_front, Some(&*self.sync_exec));
        self.note_slow("tick: sync", part);
        let part = Instant::now();
        let (sched, session) = (&mut self.sched, &mut self.session);
        let mut built = false;
        self.thumbs_wanted.retain(|id, (edge, priority)| {
            if sched.thumb(*id).is_some() {
                return false;
            }
            built |= sched.request_thumb(session, *id, *edge, *priority);
            true
        });
        self.busy |= built;
        self.note_slow("tick: thumbnails", part);
        if let Some(url) = synced.link {
            self.events.push(Event::Copy { text: url.clone() }.to_value());
            self.events.push(Event::Message { text: format!("Link copied: {url}"), level: "info".into() }.to_value());
        }
        if synced.ask_conflict {
            self.events.push(Event::Ask { dialog: "syncChoice".into(), params: json!({}) }.to_value());
        }
        let part = Instant::now();
        self.pump_faces();
        self.pump_focus();
        self.poll_export();
        self.poll_super_res();
        self.poll_similar();
        self.poll_expand();
        self.poll_erase();
        self.poll_deblur();
        self.poll_merge();
        self.poll_vision();
        self.poll_lightroom();
        self.poll_admin();
        self.poll_scan();
        self.poll_import();
        self.poll_browse();
        self.note_slow("tick: background jobs", part);
        let part = Instant::now();
        self.session.persist_if_dirty();
        self.note_slow("tick: saving", part);
        let part = Instant::now();
        let state = self.snapshot();
        self.note_slow("tick: state", part);
        if self.state.as_ref() != Some(&state) {
            self.events.push(Event::State { state: state.clone() }.to_value());
            self.state = Some(state);
        }
        // a row that starts or ends is sent at once (a short export's row too); progress at most every ACTIVITY_EVERY; a row
        // whose age alone moved is not sent again: every 100 ms for as long as any work ran, each event made the frontend
        // lay its views out and animate them again (a held index run cost a frontend 20 % of a core, card #516);
        // work that is paused, stopped or resumed shows at once
        let now = Instant::now();
        let tasks = self.session.activity.list();
        let held = self.session.held_work();
        let due = held != self.held
            || self.activity.as_ref().is_none_or(|(last, at)| {
                !same_but_age(last, &tasks)
                    && (now.duration_since(*at) >= ACTIVITY_EVERY || !last.iter().map(|t| t.id).eq(tasks.iter().map(|t| t.id)))
            });
        if due {
            self.events.push(Event::Activity { tasks: tasks.clone(), held: held.clone() }.to_value());
            self.activity = Some((tasks, now));
            self.held = held;
        }
    }

    /// Start `app.export` on a worker; `None` (answered when it ends) or the error now.
    fn start_export(&mut self, id: u64, call: Option<&Sender<Event>>, params: &Value) -> Option<Event> {
        if self.export.is_some() {
            return Some(Event::err(id, ErrorBody::new("other", "an export is already running")));
        }
        // a photo dragged into another app (`remember: false`) isn't what Export with Previous repeats
        let mut params = params.clone();
        let remember = params.as_object_mut().and_then(|o| o.remove("remember")) != Some(Value::Bool(false));
        let params = &params;
        // (a look still to be fetched: the answer has a code of its own, so the frontend fetches it and exports again)
        if let Some(e) = crate::export::lacking_look(&mut self.session, params) {
            return Some(Event::err(id, ErrorBody::engine(&e)));
        }
        let started = crate::export::prepare(&mut self.session, params).and_then(|prepared| {
            let write: crate::export::SharedWrite = Arc::new(lightcraft_engine::export::write_file);
            crate::export::Batch::start(&self.session, prepared, write, "Adding to Apple Photos…".into())
        });
        match started {
            Ok(batch) => {
                // for Export with Previous (the phone's export folder is a staging one: not kept)
                if remember {
                    crate::export::remember(&mut self.session, params, None);
                }
                self.export = Some(PendingExport { id, reply: call.cloned(), batch });
                None
            }
            Err(e) => Some(Event::err(id, ErrorBody::new("other", e))),
        }
    }

    /// Inspect or import a Lightroom catalog (`library.inspectLightroom` `{path, typesOnly?}` / `library.importLightroom`
    /// `{path, updateExisting?, albumsOnly?, fileTypes?}`, `path` the `.lrcat` or a folder holding it): `None` (answered when
    /// it ends) or the error now. `{status: true, cancel?}`: what runs or last ran, at once.
    fn start_lightroom(&mut self, id: u64, call: Option<&Sender<Event>>, command: &str, p: &Value) -> Option<Event> {
        let path = p.get("path").and_then(Value::as_str);
        if p.get("status").and_then(Value::as_bool) == Some(true) || path.is_none() {
            if p.get("cancel").and_then(Value::as_bool) == Some(true) {
                self.lightroom.cancel();
            }
            return Some(Event::ok(id, self.lightroom.status()));
        }
        if self.scan.is_some() || self.import.is_some() || self.browse.is_some() {
            return Some(Event::err(id, ErrorBody::new("other", "an import is running")));
        }
        let path = std::path::PathBuf::from(path.unwrap_or_default());
        let wake: crate::lightroom::Wake = Arc::new(|| {});
        let words = |w: &'static str| w.to_string();
        let started = if command == "library.inspectLightroom" {
            lightcraft_engine::lightroom_catalog::types_only(p)
                .and_then(|types_only| self.lightroom.start_inspect(&self.session, &path, types_only, wake, &words))
        } else {
            crate::lightroom::ImportOptions::from_params(p)
                .and_then(|options| self.lightroom.start_import(&mut self.session, &path, options, wake, &words))
        };
        match started {
            Ok(_) => {
                self.lightroom_reply = Some((id, call.cloned()));
                None
            }
            Err(e) => Some(Event::err(id, ErrorBody::new("other", e))),
        }
    }

    /// A Lightroom task that ended answers its request (an error or a cancel as an error).
    fn poll_lightroom(&mut self) {
        if !self.lightroom.running() {
            return;
        }
        self.busy = true;
        let words = |w: &'static str| w.to_string();
        let Some(done) = self.lightroom.poll(&mut self.session, Arc::new(|| {}), &words) else { return };
        let Some((id, reply)) = self.lightroom_reply.take() else { return };
        let event = match (done.value.get("error").and_then(Value::as_str), done.value.get("cancelled").and_then(Value::as_bool)) {
            (Some(e), _) => Event::err(id, ErrorBody::new("other", e)),
            (None, Some(true)) => Event::err(id, ErrorBody::new("cancelled", "cancelled")),
            _ => Event::ok(id, done.value),
        };
        Self::reply(&self.events, reply, event);
    }

    /// Start scanning `paths` for the import review; `None` (answered when it ends) or the error now.
    fn start_scan(&mut self, id: u64, call: Option<&Sender<Event>>, p: &Value) -> Option<Event> {
        let bad = |m: &str| Some(Event::err(id, ErrorBody::new("badParams", format!("`import.scan`: {m}"))));
        if self.scan.is_some() || self.import.is_some() || self.browse.is_some() {
            return Some(Event::err(id, ErrorBody::new("other", "an import is running")));
        }
        if !self.session.library.as_ref().is_some_and(|l| l.on_disk) {
            return Some(Event::err(id, ErrorBody::new("other", "photos can't be imported: the library isn't saved on this device")));
        }
        let paths: Vec<String> =
            p.get("paths").and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
        if paths.is_empty() {
            return bad("missing `paths`");
        }
        self.sched.forget_imports();
        self.candidates.clear();
        let scan = crate::import::Scan::start(&mut self.session, &paths, "Scanning folder");
        self.scan = Some(PendingScan { id, reply: call.cloned(), scan });
        None
    }

    /// A scan that has ended: the candidates (each with `inTrash` when its duplicate is in
    /// Recently Deleted), kept for `render.candidate`.
    fn poll_scan(&mut self) {
        let Some(outcome) =
            self.scan.as_ref().and_then(|p| if p.scan.cancelled() { Some(Err("cancelled".into())) } else { p.scan.poll("Looking for photos…") })
        else {
            return;
        };
        let Some(p) = self.scan.take() else { return };
        let event = match outcome {
            Ok(out) => {
                self.session.import_probes = out.probes;
                let catalog = &self.session.catalog;
                let candidates: Vec<Value> = out
                    .candidates
                    .iter()
                    .map(|c| {
                        let mut v = serde_json::to_value(c).unwrap_or_default();
                        let trashed = c.duplicate.is_some() && c.existing.is_some_and(|e| catalog.photo(PhotoId(e)).is_some_and(|ph| ph.deleted));
                        v["inTrash"] = json!(trashed);
                        v
                    })
                    .collect();
                self.candidates = out.candidates;
                Event::ok(p.id, json!({"candidates": candidates}))
            }
            Err(e) => Event::err(p.id, ErrorBody::new("other", e)),
        };
        Self::reply(&self.events, p.reply, event);
    }

    /// Start importing (`paths`, or `indexes` of the last scan's candidates, with `library.import`'s
    /// params; `albumName` makes a new album first); `None` (answered when it ends) or the error now.
    fn start_import(&mut self, id: u64, call: Option<&Sender<Event>>, p: &Value) -> Option<Event> {
        if self.import.is_some() || self.scan.is_some() || self.browse.is_some() {
            return Some(Event::err(id, ErrorBody::new("other", "an import is running")));
        }
        let mut paths: Vec<String> =
            p.get("paths").and_then(Value::as_array).into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
        for i in p.get("indexes").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_u64) {
            if let Some(c) = usize::try_from(i).ok().and_then(|i| self.candidates.get(i)) {
                paths.push(c.path.clone());
            }
        }
        if paths.is_empty() {
            return Some(Event::err(id, ErrorBody::new("badParams", "`import.start`: no photos chosen")));
        }
        let undo0 = self.session.undo_depth();
        let mut params = p.clone();
        if let Some(o) = params.as_object_mut() {
            o.remove("paths");
            o.remove("indexes");
        }
        // a new album, named in the review, is made first
        if let Some(name) = p.get("albumName").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()) {
            match self.session.execute("album.create", &json!({"name": name})) {
                Ok(r) => params["album"] = r["id"].clone(),
                Err(e) => return Some(Event::err(id, ErrorBody::engine(&e))),
            }
            if let Some(o) = params.as_object_mut() {
                o.remove("albumName");
            }
        }
        let watch: Arc<dyn crate::import::Watch> = Arc::new(WakeOnReady(self.wake.clone()));
        match crate::import::Run::begin(&mut self.session, paths, &params, Some(watch)) {
            Ok(run) => {
                let guard = self.session.activity.start("import", "Importing", lightcraft_engine::activity::Cancel::Flag(run.cancel.clone()));
                self.import = Some(PendingImport { id, reply: call.cloned(), run, tally: Default::default(), guard, undo0, cancelled: false });
                None
            }
            Err(e) => Some(Event::err(id, ErrorBody::new("other", e))),
        }
    }

    /// Add the batches the import's worker has readied; when it is done, one undo step, the first
    /// photo selected, and the answer (the tally; `cancelled` when ✕ stopped it).
    fn poll_import(&mut self) {
        let Some(imp) = self.import.as_mut() else { return };
        let batches = imp.run.next_batches();
        let finished = batches.is_none();
        for prepared in batches.into_iter().flatten() {
            let n = prepared.len();
            match crate::import::commit(&mut self.session, &mut imp.run, prepared) {
                Ok(v) => imp.tally.add(&v),
                Err(e) => {
                    log::warn!("import: {e}");
                    imp.tally.failed += n;
                }
            }
        }
        let (done, total) = (imp.run.done.load(std::sync::atomic::Ordering::Relaxed), imp.run.total.load(std::sync::atomic::Ordering::Relaxed));
        imp.guard.progress(done as u64, total as u64);
        imp.cancelled |= imp.guard.is_cancelled();
        if !finished {
            self.busy = true;
            return;
        }
        let Some(imp) = self.import.take() else { return };
        let steps = self.session.undo_depth().saturating_sub(imp.undo0);
        self.session.merge_undo(steps, &imp.tally.label());
        if let Some(first) = imp.tally.first {
            let _ = self.session.execute("library.select", &json!({"ids": [first]}));
        }
        self.sched.forget_imports();
        let mut out = imp.tally.to_json();
        out["cancelled"] = json!(imp.cancelled);
        out["album"] = json!(imp.run.album);
        Self::reply(&self.events, imp.reply, Event::ok(imp.id, out));
    }

    /// Answer a request that waited: on its own channel (`Host::call`), else as an event.
    fn reply(events: &Events, reply: Option<Sender<Event>>, event: Event) {
        match reply {
            Some(tx) => {
                let _ = tx.send(event);
            }
            None => events.push(event.to_value()),
        }
    }

    /// An export that has ended: its answer (the files; `cancelled` when ✕ stopped it).
    /// The window of the zoomed loupe that is on screen (`render.view {zoom: {drawn, visible}}`:
    /// the photo's long edge as drawn, in pixels, and the part of it on screen, as fractions),
    /// planned with [`crate::region`] and rendered at the zoom scale to be drawn over `main`.
    fn request_region(
        &mut self,
        id: PhotoId,
        canvas: (usize, usize),
        apply_crop: bool,
        zoom: &Value,
        overlay: lightcraft_pipeline::Overlay,
        film_frame: bool,
    ) {
        use crate::region;
        let drawn = zoom.get("drawn").and_then(Value::as_f64).filter(|v| v.is_finite());
        let visible: Vec<f64> = zoom
            .get("visible")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_f64).filter(|v| v.is_finite()).collect())
            .unwrap_or_default();
        let (Some(drawn), [x0, y0, x1, y1]) = (drawn, visible.as_slice()) else {
            self.no_region();
            return;
        };
        let Some(photo) = self.session.catalog.photo(id) else { return };
        let d = self.session.develop_of(id).unwrap_or_default();
        let lens = self.session.embedded_lens(id);
        let frame =
            lightcraft_pipeline::geometry::Frame::with_lens(photo.width.max(1) as usize, photo.height.max(1) as usize, &d, apply_crop, lens.as_ref());
        let (nw, nh) = frame.native_size();
        if !(nw.is_finite() && nh.is_finite() && nw >= 1.0 && nh >= 1.0) {
            return;
        }
        // a phone ends the app past its memory limit: when decoding the original for a window past the
        // preview's size would take it there, the windows are cut from the preview's frame instead
        // (magnified past it: soft, but the app stays)
        let native_long = nw.max(nh).round() as usize;
        let decoded = self.session.media.has_source(id, lightcraft_engine::SourceLevel::Full);
        let px = f64::from(photo.width) * f64::from(photo.height);
        let native_long = if original_fits(lightcraft_sysmem::available_memory(), decoded, px) {
            native_long
        } else {
            log::info!("zoom: the original of photo {} doesn't fit in the memory left: windows from the preview", id.0);
            native_long.min(lightcraft_engine::SourceLevel::Preview.max_edge())
        };
        // (against the whole-frame picture, which fits the canvas: a portrait photo in a wide one is only as long as the canvas is high)
        let fitted = (canvas.0 as f64 / nw).min(canvas.1 as f64 / nh) * nw.max(nh);
        let sizes = region::ViewSizes {
            drawn_long: drawn as f32,
            canvas_long: fitted as f32,
            native_long,
            texture_side: TEXTURE_SIDE,
            draft: None,
            windows: region::overlay_supports_window(overlay),
        };
        let Some(edge) = region::plan(0, sizes).window_edge else {
            self.no_region();
            return;
        };
        let aspect = nw / nh;
        let (fw, fh) = if aspect >= 1.0 { (edge as f64, edge as f64 / aspect) } else { (edge as f64 * aspect, edge as f64) };
        let (fw, fh) = (fw.round().max(1.0) as usize, fh.round().max(1.0) as usize);
        let visible = ((x0 * fw as f64) as f32, (y0 * fh as f64) as f32, (x1 * fw as f64) as f32, (y1 * fh as f64) as f32);
        // refused: what the window reads (a spot's source, an Auto Mask stroke) is too far for one render
        let job = region::window_for(fw, fh, visible, region::max_span(TEXTURE_SIDE))
            .and_then(|win| Some((win, self.session.region_job(id, fw, fh, win, apply_crop)?)));
        let Some((window, job)) = job else {
            self.no_region();
            return;
        };
        // the original a window is cut from stays decoded while the view is zoomed (over the cache budget: a
        // 48 MP one is 280 MB in half floats), or every pan would decode it again
        if job.level == lightcraft_engine::SourceLevel::Full {
            self.session.media.set_on_screen(Some(id));
        }
        // (as the scheduler renders it: for a wide-gamut or HDR display it has another key, by which its picture is told from an older one)
        let job = self.sched.job_for(Slot::Region, job.with_overlay(overlay).with_film_frame(film_frame));
        // another window: what the last one's stages hold can't serve it (only a pan back), and a phone needs the room
        if self.memory_limited && self.region.as_ref().is_some_and(|r| (r.full, r.window) != ((fw, fh), window)) {
            self.sched.clear_stages(Slot::Region);
        }
        self.region = Some(RegionShown { key: job.key, edit: edit_of(&job), full: (fw, fh), window });
        self.sched.request(Slot::Region, job, 95);
        self.busy = true;
    }

    /// The loupe shows no window: the original windows were cut from may go (zoomed out: memory back at once).
    fn no_region(&mut self) {
        self.region = None;
        self.session.media.set_on_screen(None);
    }

    /// Start enlarging `{id?}` (the active photo); `None` (answered when it ends) or the error now.
    fn start_super_res(&mut self, id: u64, call: Option<&Sender<Event>>, p: &Value) -> Option<Event> {
        if self.super_res.is_some() {
            return Some(Event::err(id, ErrorBody::new("other", "Super Resolution is already running")));
        }
        let Some(photo) = p.get("id").and_then(Value::as_u64).map(PhotoId).or(self.session.active()) else {
            return Some(Event::err(id, ErrorBody::new("badParams", "`enhance.superRes`: no photo")));
        };
        match crate::superres::Running::start(&mut self.session, photo, None) {
            Ok(running) => {
                self.super_res = Some(PendingSuperRes { id, reply: call.cloned(), running });
                self.busy = true;
                None
            }
            Err(e) => Some(Event::err(id, ErrorBody::new("other", e))),
        }
    }

    /// Start looking for photos like one (`library.findSimilar`'s parameters); `None` (answered when it ends) or the error now.
    fn start_similar(&mut self, id: u64, call: Option<&Sender<Event>>, p: &Value) -> Option<Event> {
        match crate::similar::Running::start(&mut self.session, p) {
            Ok(running) => {
                self.similar = Some(PendingSimilar { id, reply: call.cloned(), running });
                self.busy = true;
                None
            }
            Err(e) => Some(Event::err(id, ErrorBody::new("other", e))),
        }
    }

    fn poll_similar(&mut self) {
        let Some(pending) = self.similar.as_mut() else { return };
        let Some(end) = pending.running.poll(&mut self.session) else {
            self.busy = true;
            return;
        };
        let Some(p) = self.similar.take() else { return };
        let event = match end {
            crate::similar::End::Found(v) => Event::ok(p.id, v),
            crate::similar::End::Dropped(why) => Event::err(p.id, ErrorBody::new("cancelled", why)),
            crate::similar::End::Failed(e) => Event::err(p.id, ErrorBody::new("other", e)),
        };
        Self::reply(&self.events, p.reply, event);
    }

    /// A Generative Expand started with `crop.generate {wait: false}`: store its fill when it ends
    /// (one undo step) and say how it went, as egui's `expand::poll`.
    fn poll_expand(&mut self) {
        let Some(r) = self.session.poll_expand() else { return };
        let (text, level) = match r {
            Ok(m) => (format!("New area painted with {}", m.label()), "info"),
            Err(e) if e.starts_with("cancelled") => ("Generate cancelled".to_string(), "info"),
            Err(e) => (format!("Generate failed: {e}"), "error"),
        };
        self.events.push(Event::Message { text, level: level.into() }.to_value());
    }

    /// AI Remove fills painted on a worker (`spot.add` / `spot.erase` with `wait: false`): store the finished ones, one
    /// undo step each, and say which failed.
    fn poll_erase(&mut self) {
        for e in self.session.poll_erase() {
            self.events.push(Event::Message { text: format!("AI Remove failed: {e}"), level: "error".into() }.to_value());
        }
        if self.session.erase_running() > 0 {
            self.busy = true;
        }
    }

    /// Deblur areas restored on a worker (`deblur.add` / `deblur.run` with `wait: false`), as [`Self::poll_erase`].
    fn poll_deblur(&mut self) {
        for e in self.session.poll_deblur() {
            self.events.push(Event::Message { text: e, level: "error".into() }.to_value());
        }
        if self.session.deblur_running() > 0 {
            self.busy = true;
        }
    }

    fn poll_super_res(&mut self) {
        let Some(outcome) = self.super_res.as_ref().and_then(|p| p.running.poll(&mut self.session)) else { return };
        let Some(p) = self.super_res.take() else { return };
        let event = match outcome {
            Ok(v) => Event::ok(p.id, v),
            Err(e) => Event::err(p.id, ErrorBody::new(if e.contains("cancelled") { "cancelled" } else { "other" }, e)),
        };
        Self::reply(&self.events, p.reply, event);
    }

    fn start_merge_preview(&mut self, id: u64, call: Option<&Sender<Event>>, p: &Value) -> Option<Event> {
        let ids = merge_ids(&self.session, p);
        if ids.len() < 2 {
            return Some(Event::err(id, ErrorBody::new("badParams", "select at least 2 photos to merge")));
        }
        // the preview waiting is dropped for this one
        if let Some((old, reply)) = self.merge_preview.take() {
            Self::reply(&self.events, reply, Event::err(old, ErrorBody::new("cancelled", "a newer preview took its place")));
        }
        match self.merge.preview(&self.session, &merge_options(p), &ids) {
            Ok(()) => {
                self.merge_preview = Some((id, call.cloned()));
                self.busy = true;
                None
            }
            Err(e) => Some(Event::err(id, ErrorBody::new("other", e))),
        }
    }

    /// A merge preview's picture (slot `merge`) and its answer; a full merge's message.
    fn poll_merge(&mut self) {
        if !self.merge.busy() {
            return;
        }
        self.busy = true;
        for done in self.merge.poll(&mut self.session, &|stage| stage.to_string()) {
            match done {
                crate::merge::Done::Preview { result, .. } => {
                    let Some((id, reply)) = self.merge_preview.take() else { continue };
                    let event = match result {
                        Ok((img, info)) => {
                            if let Some(img) = img {
                                self.merge_shown += 1;
                                let (width, height) = (u32::try_from(img.width).unwrap_or(u32::MAX), u32::try_from(img.height).unwrap_or(u32::MAX));
                                let token = self.leases.put_image("merge", Arc::new(img));
                                self.events.push(
                                    Event::Image {
                                        slot: "merge".into(),
                                        photo: PhotoId(0),
                                        key: self.merge_shown,
                                        token,
                                        width,
                                        height,
                                        is_final: true,
                                        draft: false,
                                        quick: None,
                                        ms: 0.0,
                                        histogram: None,
                                        window: None,
                                        edit: None,
                                        hdr: None,
                                        // (the merge preview is sRGB: it does not go through the scheduler's display)
                                        space: None,
                                    }
                                    .to_value(),
                                );
                            }
                            Event::ok(id, json!({"info": info, "slot": "merge"}))
                        }
                        Err(e) => Event::err(id, ErrorBody::new("other", e)),
                    };
                    Self::reply(&self.events, reply, event);
                }
                crate::merge::Done::Merged { options, result, cancelled } => {
                    let what = crate::merge::what(&options.command);
                    let (text, level) = match result {
                        Ok(info) => (merge_added(what, &info), "info"),
                        Err(_) if cancelled => (format!("{what} merge cancelled"), "info"),
                        Err(e) => (format!("{what} merge failed: {e}"), "error"),
                    };
                    self.events.push(Event::Message { text, level: level.into() }.to_value());
                }
            }
        }
    }

    /// A search by description that finished becomes the view's filter (the state event shows it);
    /// what background vision work has to say is said.
    fn poll_vision(&mut self) {
        let polled = self.session.vision_poll();
        for text in polled.messages {
            self.events.push(Event::Message { text, level: "info".into() }.to_value());
        }
        // a model that is ready gets to work on the photos it hasn't seen (on a phone, only while the app is in front)
        if (!self.mobile || self.in_front) && self.session.vision_catch_up() {
            self.busy = true;
        }
        // (a run held for Low Power Mode or heat only waits: looked at every BUSY_TICK, it kept the engine thread at a
        // render's pace for as long as the device saved power or stayed hot, card #938)
        let vision = &self.session.vision;
        if (vision.busy() && !vision.held()) || vision.searching() {
            self.busy = true;
        }
    }

    fn poll_export(&mut self) {
        let Some(outcome) = self.export.as_ref().and_then(|p| p.batch.poll()) else { return };
        let Some(p) = self.export.take() else { return };
        let event = match outcome {
            Ok((files, photos, cancelled)) => {
                let mut out = crate::export::answer(files, photos);
                out["cancelled"] = json!(cancelled);
                Event::ok(p.id, out)
            }
            Err(e) => Event::err(p.id, ErrorBody::new("other", e)),
        };
        Self::reply(&self.events, p.reply, event);
    }

    /// Face recognition's background scan (Settings ▸ Faces): the next photos for its workers, as
    /// fast as what the user is doing allows.
    fn pump_faces(&mut self) {
        let now = Instant::now();
        if now < self.faces_next {
            return;
        }
        let worked = now.duration_since(self.last_request).as_secs_f64();
        let pace = crate::faces::pace_for(self.in_front, !self.in_front, worked, worked, false);
        let answer = self.session.execute("faces.pump", &json!({"pace": pace})).unwrap_or(Value::Null);
        // what Settings ▸ Faces shows of it (the state event carries it)
        self.faces_scan = (answer["active"] == true).then(
            || json!({"pendingPhotos": answer["pendingPhotos"].as_u64().unwrap_or(0), "indexedFaces": answer["indexedFaces"].as_u64().unwrap_or(0)}),
        );
        let wait = crate::faces::next_pump(&answer);
        if wait > 0.0 && wait < IDLE_TICK.as_secs_f64() {
            // photos waiting for the workers: look again soon (the loop ticks fast meanwhile)
            self.faces_next = now + Duration::from_secs_f64(wait);
            self.busy = true;
        } else {
            // idle or off: every idle tick is soon enough (switching it on is seen at once)
            self.faces_next = now + Duration::from_secs_f64(wait.max(IDLE_TICK.as_secs_f64()));
        }
    }

    /// Reading the camera's focus points for photos imported before they were read (`focus.pump`): a few KB of each file, at
    /// the pace face recognition keeps to (nothing new while the user works). The job shows as a row in the activity stack.
    fn pump_focus(&mut self) {
        let now = Instant::now();
        if now < self.focus_next {
            return;
        }
        let worked = now.duration_since(self.last_request).as_secs_f64();
        let pace = crate::faces::pace_for(self.in_front, !self.in_front, worked, worked, false);
        // (a running reader commits its batches from here: every idle tick is often enough, and the loop needs no faster one)
        self.session.execute("focus.pump", &json!({"pace": pace})).ok();
        self.focus_next = now + IDLE_TICK;
    }

    fn snapshot(&mut self) -> HostState {
        let (visible_gen, visible) = self.session.visible_shared();
        HostState {
            catalog_revision: self.session.catalog.revision,
            journal_seq: self.session.journal_shadow_seq(),
            visible_gen,
            visible_count: visible.len(),
            library_generation: self.session.library_generation(),
            presets_generation: presets_generation(&self.session),
            shader_effects_generation: self.session.shader_effects_generation(),
            sensitive_rev: self.session.vision.sensitive_rev(),
            people_rev: self.session.vision.found_people_rev(),
            active: self.session.active(),
            selection_count: self.session.selection.ids.len(),
            undo: self.session.undo.last().map(|u| u.label.clone()),
            redo: self.session.redo.last().map(|u| u.label.clone()),
            interaction: self.session.interaction.as_ref().map(|i| i.label.clone()),
            active_mask: self.session.active_mask,
            active_spot: self.session.active_spot,
            active_deblur: self.session.active_deblur,
            unsaved: self.session.unsaved().map_or(0, |(n, _)| n),
            sync: crate::sync::summary(&self.session),
            faces: self.faces_scan.clone(),
            icloud: self
                .session
                .icloud_rev()
                .map(|rev| serde_json::json!({"rev": rev, "epoch": self.session.icloud_epoch(), "folder": self.session.icloud_folder().is_some()})),
            photo_library: self.session.photo_library_home,
        }
    }

    /// Write everything that isn't on disk yet: an app in the background may be ended without notice.
    fn save(&mut self) {
        if let Err(e) = self.session.persist() {
            log::error!("saving the library: {e}");
        }
        self.session.save_view();
        self.session.settle_unfinished();
    }

    /// Bring back what an external editor saved to the files Edit In handed it, and say so.
    fn check_external_edits(&mut self) -> Result<Value, lightcraft_engine::EngineError> {
        let (r, text) = self.edits.check(&mut self.session)?;
        self.note_external_edits(text);
        Ok(r)
    }

    /// Tell the frontend what came back from an external editor (nothing: `None`).
    fn note_external_edits(&mut self, text: Option<String>) {
        if let Some(text) = text {
            self.events.push(Event::Message { text, level: "info".into() }.to_value());
            self.busy = true;
        }
    }

    fn lifecycle(&mut self, event: &str) -> Result<(), String> {
        log::info!("lifecycle: {event}");
        match event {
            "resignActive" => {
                self.in_front = false;
                self.save();
                // (no GPU work once in the background: the run stops now, while the app is still on screen)
                if self.mobile && self.session.vision_pause() {
                    log::info!("lifecycle: indexing paused until the app is back");
                }
            }
            "background" => {
                self.in_front = false;
                if self.mobile {
                    self.session.vision_pause();
                }
                // Hidden locks while nobody can see the app
                self.session.hidden_lock();
                self.save();
                // no GPU in the background, and a much smaller memory limit
                lightcraft_engine::gpu::pause();
                let freed = self.session.release_memory();
                log::info!("background: {} MB of decoded photos released", freed >> 20);
            }
            "foreground" | "active" => {
                self.in_front = true;
                lightcraft_engine::gpu::resume();
                // (an editor saved while the app was away)
                if let Err(e) = self.check_external_edits() {
                    log::warn!("checking the external edits: {e}");
                }
            }
            "memoryWarning" => {
                let freed = self.session.release_memory();
                log::warn!("memory warning: {} MB of decoded photos released", freed >> 20);
            }
            // The loupe is gone (back to the grid): its pictures and stage caches, the decoded photos and the GPU's spare
            // buffers go, as a memory warning would free them, without the system asking. A phone keeps a zoomed 48 MP
            // photo's original, its stages and a GPU copy (~2 GB) for a photo that is no longer shown otherwise.
            "photoClosed" => {
                for slot in [Slot::Main, Slot::Preview, Slot::Region, Slot::RegionBefore, Slot::Before, Slot::Hover] {
                    self.sched.cancel(slot);
                }
                let freed = self.session.release_memory();
                log::info!("photo closed: {} MB of decoded photos released", freed >> 20);
            }
            "terminate" => {
                self.save();
                if !self.demo
                    && let Err(e) = self.session.close_library()
                {
                    log::error!("closing the library: {e}");
                }
            }
            other => return Err(format!("unknown lifecycle event `{other}`")),
        }
        Ok(())
    }

    fn shutdown(&mut self) {
        self.sched.set_notify(None);
        self.sched.shutdown(Duration::from_secs(2));
        self.save();
        if !self.demo
            && let Err(e) = self.session.close_library()
        {
            log::error!("closing the library: {e}");
        }
        for (_, (id, reply)) in self.ui_pending.drain() {
            let _ = reply.send(Event::err(id, ErrorBody::new("closed", "the engine has stopped")));
        }
        self.events.push(Event::Closed.to_value());
    }
}

/// Where `path` (from a script) points: relative paths are next to the script.
pub(crate) fn beside(script: &Path, path: &str) -> String {
    let p = Path::new(path);
    if p.is_relative()
        && let Some(dir) = script.parent()
    {
        return dir.join(p).to_string_lossy().to_string();
    }
    path.to_string()
}

/// `render.view`'s `overlay`: `{kind: "mask", id, view?, color?: [r,g,b], opacity?}`, every visible
/// mask at once `{kind: "allMasks", view?, color?, opacity?}`, `{kind: "spots", threshold?}`,
/// `{kind: "pointColor", index}` or `{kind: "hdr"}`; anything else draws none.
fn overlay(v: Option<&Value>) -> lightcraft_pipeline::Overlay {
    use lightcraft_pipeline::{MaskView, Overlay};
    let Some(v) = v else { return Overlay::None };
    let num = |k: &str, max: f64, d: f64| v.get(k).and_then(Value::as_f64).filter(|n| n.is_finite()).unwrap_or(d).round().clamp(0.0, max);
    let c = v.get("color").and_then(Value::as_array);
    let ch = |i: usize, d: u8| c.and_then(|c| c.get(i)).and_then(Value::as_u64).map_or(d, |n| n.min(255) as u8);
    let view = v.get("view").and_then(Value::as_str).and_then(MaskView::parse).unwrap_or_default();
    match v.get("kind").and_then(Value::as_str) {
        Some("mask") => {
            let Some(id) = v.get("id").and_then(Value::as_u64) else { return Overlay::None };
            Overlay::Mask {
                id: id.min(u64::from(u16::MAX)) as u16,
                view,
                color: [ch(0, 230), ch(1, 30), ch(2, 40)],
                opacity: num("opacity", 100.0, 50.0) as u8,
            }
        }
        Some("allMasks") => Overlay::AllMasks { view, color: [ch(0, 230), ch(1, 30), ch(2, 40)], opacity: num("opacity", 100.0, 50.0) as u8 },
        Some("spots") => Overlay::Spots(num("threshold", 100.0, 50.0) as u8),
        Some("pointColor") => v.get("index").and_then(Value::as_u64).map_or(Overlay::None, |i| Overlay::PointColorRange(i.min(255) as u8)),
        Some("hdr") => Overlay::HdrRange,
        Some("depth") => Overlay::Depth,
        _ => Overlay::None,
    }
}

/// The develop settings undoing `op` (an undo step) gives photo `id` back, if it changes them.
fn undone_develop(op: &lightcraft_catalog::Op, id: PhotoId, depth: u8) -> Option<Arc<lightcraft_engine::develop::DevelopSettings>> {
    use lightcraft_catalog::Op;
    match op {
        Op::SetDevelop { id: i, settings, .. } if *i == id => Some(settings.clone()),
        // (batches nest a few deep: a step's ops, a photo's develop + history)
        Op::Batch { ops } if depth < 8 => ops.iter().find_map(|o| undone_develop(o, id, depth + 1)),
        _ => None,
    }
}

/// The photos a `host.merge.*` request names (`ids`), else the selection.
fn merge_ids(s: &Session, p: &Value) -> Vec<PhotoId> {
    match p.get("ids").and_then(Value::as_array) {
        Some(a) => a.iter().filter_map(Value::as_u64).map(PhotoId).collect(),
        None => s.selected(),
    }
}

/// The message of a merge that was added (`what`: "Panorama", …; `info`: its result): one smaller than its photos' own
/// resolution says so, and why.
fn merge_added(what: &str, info: &Value) -> String {
    use crate::merge::Smaller;
    match crate::merge::smaller(info) {
        Some((Smaller::Memory, mp, full)) => {
            format!("{what} merge added at {mp:.0} MP: its full size, {full:.0} MP, needs more memory than this device has")
        }
        Some((Smaller::Largest, mp, full)) => {
            format!("{what} merge added at {mp:.0} MP, the largest a panorama can be (its full size is {full:.0} MP)")
        }
        None => format!("{what} merge added"),
    }
}

/// A `host.merge.*` request's options: `options` (the dialog's), for `command`.
fn merge_options(p: &Value) -> crate::merge::MergeOptions {
    let mut o: crate::merge::MergeOptions = p.get("options").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
    if let Some(c) = p.get("command").and_then(Value::as_str) {
        o.command = c.to_string();
    }
    o
}

/// The state's `presetsGeneration`: the preset list's generation, moved also by the imported profiles (LUT
/// profiles imported here or brought by the sync, camera profiles imported or deleted here: the profile browser
/// lists them, and a preset that uses one looks different once it is here), and by the presets and groups hidden
/// and the groups' order.
fn presets_generation(s: &Session) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.presets.generation().hash(&mut h);
    s.hidden_presets.hash(&mut h);
    s.preset_group_order.hash(&mut h);
    s.item_order.hash(&mut h);
    for p in &s.lut_profiles {
        (&p.id, &p.name, &p.group, &p.file).hash(&mut h);
    }
    for p in &s.dcp_profiles {
        (&p.id, &p.name, &p.file).hash(&mut h);
    }
    h.finish()
}

#[cfg(test)]
mod tests;

/// Whether the loupe's picture goes out with its histogram: a sharp one always, a draft at most every
/// [`DRAFT_HISTOGRAM_EVERY`] after the last one sent (`last`).
fn with_histogram(draft: bool, last: Option<Instant>, now: Instant) -> bool {
    !draft || last.is_none_or(|t| now.saturating_duration_since(t) >= DRAFT_HISTOGRAM_EVERY)
}

#[cfg(test)]
mod histogram_tests {
    use super::*;

    #[test]
    fn drafts_carry_a_histogram_at_most_every_33_ms_and_sharp_pictures_always() {
        let t = Instant::now();
        assert!(with_histogram(true, None, t), "the first draft has one");
        assert!(!with_histogram(true, Some(t), t + Duration::from_millis(10)), "a draft right after does not");
        assert!(with_histogram(true, Some(t), t + DRAFT_HISTOGRAM_EVERY));
        assert!(with_histogram(false, Some(t), t), "the sharp picture always");
    }
}

/// `LIGHTCRAFT_HOST_TRACE=1`: the engine thread prints every request it handles (with how long it took) and every
/// picture it sends, timed from the first line, to stderr: where a slider step's time goes.
mod trace {
    use std::sync::OnceLock;
    use std::time::Instant;

    pub fn on() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var("LIGHTCRAFT_HOST_TRACE").is_ok_and(|v| v == "1"))
    }

    /// A request's method, with the command it runs.
    pub fn name(req: &super::Request) -> String {
        let p = &req.params;
        match p.get("command").and_then(serde_json::Value::as_str) {
            Some(c) => format!("{} {c}", req.method),
            // (a render's size, and whether it is a draft or zoomed in)
            None if req.method == "render.view" => format!(
                "render.view {}x{}{}{}",
                p.get("width").unwrap_or(&serde_json::Value::Null),
                p.get("height").unwrap_or(&serde_json::Value::Null),
                if p.get("draft").and_then(serde_json::Value::as_bool) == Some(true) { " draft" } else { "" },
                if p.get("zoom").is_some_and(|z| !z.is_null()) { " zoom" } else { "" }
            ),
            None => req.method.clone(),
        }
    }

    pub fn line(what: &str) {
        static START: OnceLock<Instant> = OnceLock::new();
        eprintln!("host {:>9.1} {what}", START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1e3);
    }
}
