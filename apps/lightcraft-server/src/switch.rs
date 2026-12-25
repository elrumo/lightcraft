//! The server-wide switches for search by description, reading the text in photos and checking photos
//! for sensitive content, and fetching the models of those three and of People from the admin page.
//!
//! With a switch on and its model installed, every device that signs in to this server uses it
//! without downloading anything. The switches are `<data>/search.json`
//! (`{"enabled": bool, "text": bool}`; missing, or damaged, means on: a server that had the models
//! installed before there were switches keeps working). They are read each time they matter, so
//! `lightcraft-server model disable` takes effect in a running server too. People has no switch
//! here: it is per user (`user faces NAME on`), because faces are personal data.
//!
//! A download is the CLI's (`model download`: resumable, pinned sizes and SHA-256) run on a
//! thread, so an admin needs no shell on the server: the admin page starts it after showing the
//! licence, watches [`Switch::status`] and can cancel it.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lightcraft_engine::guard;
use lightcraft_vision::models::{self, Options, Progress};
use serde::Serialize;
use serde_json::{Value, json};

/// The file in the data folder.
pub const FILE: &str = "search.json";
/// How far back the admin page's pace looks.
const PACE_WINDOW: Duration = Duration::from_secs(10 * 60);

/// The models an admin can fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    /// SigLIP 2: search by description.
    Search,
    /// PP-OCRv6: the text in photos.
    Text,
    /// YuNet and SFace: the people in photos.
    Faces,
    /// Falconsai's NSFW classifier: the photos that might be sensitive.
    Sensitive,
}

impl Part {
    fn slot(self) -> usize {
        self as usize
    }

    /// The name its pause and time window go by in `search.json` and in the admin API.
    pub fn key(self) -> &'static str {
        match self {
            Part::Search => "search",
            Part::Text => "text",
            Part::Faces => "faces",
            Part::Sensitive => "sensitive",
        }
    }

    pub fn from_key(k: &str) -> Option<Part> {
        [Part::Search, Part::Text, Part::Faces, Part::Sensitive].into_iter().find(|p| p.key() == k)
    }

    pub(crate) fn what(self) -> &'static str {
        match self {
            Part::Search => "the search model",
            Part::Text => "the text-reading models",
            Part::Faces => "the face models",
            Part::Sensitive => "the sensitive-content model",
        }
    }
}

/// Where a model download is, as the admin page shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Fetch {
    pub running: bool,
    pub done: u64,
    pub total: u64,
    /// The file being fetched.
    pub file: String,
    /// Why the last download stopped, if it did (cleared when a new one starts).
    pub error: Option<String>,
    /// The last download finished and the files are in place.
    pub finished: bool,
}

/// The minute of the day now, in UTC.
fn utc_minute() -> u32 {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    (secs / 60 % 1440) as u32
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Slot {
    fetch: Arc<Mutex<Fetch>>,
    cancel: Arc<AtomicBool>,
}

/// How fast one kind of work goes: per user, the batches of photos finished lately (when each ended, how many it had and
/// the seconds it took; the newest is kept however old), for the admin page.
#[derive(Default)]
pub struct Pace(Mutex<HashMap<String, VecDeque<(Instant, usize, f64)>>>);

impl Pace {
    /// `photos` of `user`'s were finished, in `secs`.
    pub fn record(&self, user: &str, photos: usize, secs: f64) {
        if photos == 0 {
            return;
        }
        let now = Instant::now();
        let mut p = lock(&self.0);
        let q = p.entry(user.to_string()).or_default();
        q.push_back((now, photos, secs));
        while q.len() > 1 && q.front().is_some_and(|b| now.duration_since(b.0) > PACE_WINDOW) {
            q.pop_front();
        }
    }

    /// Photos a minute in the last ten minutes, for `user` or (`None`) everyone, counting the time spent on other work and
    /// users too; `None` when there were none.
    pub fn per_minute(&self, user: Option<&str>) -> Option<f64> {
        let now = Instant::now();
        let p = lock(&self.0);
        let (mut photos, mut began) = (0, now);
        for (_, q) in p.iter().filter(|(u, _)| user.is_none_or(|w| w == u.as_str())) {
            for &(end, n, secs) in q.iter().filter(|b| now.duration_since(b.0) <= PACE_WINDOW) {
                photos += n;
                began = began.min(end.checked_sub(Duration::try_from_secs_f64(secs).unwrap_or_default()).unwrap_or(end));
            }
        }
        let secs = now.duration_since(began).min(PACE_WINDOW).as_secs_f64().max(1.0);
        (photos > 0).then_some(photos as f64 * 60.0 / secs)
    }

    /// How long ago the last photo was finished, for `user` or (`None`) anyone.
    pub fn last(&self, user: Option<&str>) -> Option<Duration> {
        let p = lock(&self.0);
        p.iter().filter(|(u, _)| user.is_none_or(|w| w == u.as_str())).filter_map(|(_, q)| q.back()).map(|b| b.0.elapsed()).min()
    }
}

/// Whether search and text reading are on, and the model downloads an admin started.
#[derive(Default)]
pub struct Switch {
    /// `<data>/search.json` (`None`: no data folder, always on).
    file: Option<PathBuf>,
    slots: [Slot; 4],
    /// How fast each part goes.
    pace: [Pace; 4],
    /// The part an admin put first: the worker does it for everyone before the others' turns.
    first: Mutex<Option<Part>>,
    /// The part and user the worker is on, and since when.
    now: Mutex<Option<(Part, String, Instant)>>,
}

impl Switch {
    pub fn new(data: &Path) -> Switch {
        Switch { file: Some(data.join(FILE)), ..Switch::default() }
    }

    /// The settings file's object (empty when there is none, or it is damaged).
    fn read(&self) -> serde_json::Map<String, Value> {
        let Some(file) = &self.file else { return Default::default() };
        match std::fs::read(file).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
            Some(Value::Object(o)) => o,
            _ => Default::default(),
        }
    }

    fn on(&self, key: &str) -> bool {
        self.read().get(key).and_then(Value::as_bool) != Some(false)
    }

    fn put(&self, key: &str, v: Value) -> Result<(), String> {
        let Some(file) = &self.file else { return Err("this server has no data folder to keep the setting in".into()) };
        let mut o = self.read();
        o.insert(key.to_string(), v);
        crate::accounts::write_private_json(file, &Value::Object(o))
    }

    fn set(&self, key: &str, on: bool) -> Result<(), String> {
        self.put(key, json!(on))
    }

    /// Whether an admin paused making `part`'s index of the photos (search itself keeps working).
    pub fn paused(&self, part: Part) -> bool {
        self.work_paused(part.key())
    }

    /// Whether an admin paused this kind of work (`previews`, `video` or a part's name). Kept across a restart.
    pub fn work_paused(&self, kind: &str) -> bool {
        self.read().get(&format!("paused_{kind}")).and_then(Value::as_bool) == Some(true)
    }

    /// Pause this kind of work, or let it go on.
    pub fn pause_work(&self, kind: &str, paused: bool) -> Result<(), String> {
        self.put(&format!("paused_{kind}"), json!(paused))
    }

    /// The daily window making the index is limited to, as minutes of the day in UTC (the admin page
    /// converts to and from its browser's time zone). `None`: any time.
    pub fn window(&self, part: Part) -> Option<(u32, u32)> {
        let o = self.read();
        let m = |k: &str| o.get(&format!("{k}_{}", part.key())).and_then(Value::as_u64).filter(|m| *m < 1440);
        Some((m("from")? as u32, m("to")? as u32))
    }

    pub fn set_schedule(&self, part: Part, paused: bool, window: Option<(u32, u32)>) -> Result<(), String> {
        if window.is_some_and(|(a, b)| a >= 1440 || b >= 1440) {
            return Err("a time of day is 0 to 1439 minutes".into());
        }
        let k = part.key();
        self.put(&format!("paused_{k}"), json!(paused))?;
        self.put(&format!("from_{k}"), window.map_or(Value::Null, |w| json!(w.0)))?;
        self.put(&format!("to_{k}"), window.map_or(Value::Null, |w| json!(w.1)))
    }

    /// Whether the worker may make `part`'s index now: not paused, and inside its window if it has one.
    pub fn may_run(&self, part: Part) -> bool {
        !self.paused(part) && self.in_window(part, utc_minute())
    }

    fn in_window(&self, part: Part, now: u32) -> bool {
        match self.window(part) {
            None => true,
            Some((a, b)) if a == b => true,
            Some((a, b)) if a < b => (a..b).contains(&now),
            // (past midnight: 22:00 to 06:00)
            Some((a, b)) => now >= a || now < b,
        }
    }

    /// How fast `part` goes, and when it last finished a photo.
    pub fn pace(&self, part: Part) -> &Pace {
        &self.pace[part.slot()]
    }

    /// Records that the worker finished `photos` of `user`'s photos for `part`, in `secs`.
    pub fn record(&self, part: Part, user: &str, photos: usize, secs: f64) {
        self.pace(part).record(user, photos, secs);
    }

    /// The part an admin put first, until it has nothing left to do.
    pub fn first(&self) -> Option<Part> {
        *lock(&self.first)
    }

    pub fn set_first(&self, part: Option<Part>) {
        *lock(&self.first) = part;
    }

    /// What the worker is on (`None`: nothing).
    pub fn working(&self, on: Option<(Part, &str)>) {
        *lock(&self.now) = on.map(|(part, user)| (part, user.to_string(), Instant::now()));
    }

    /// The part and user the worker is on, and for how long.
    pub fn now(&self) -> Option<(Part, String, Duration)> {
        lock(&self.now).as_ref().map(|(part, user, since)| (*part, user.clone(), since.elapsed()))
    }

    /// Search by description: on unless an admin turned it off.
    pub fn enabled(&self) -> bool {
        self.on("enabled")
    }

    pub fn set_enabled(&self, on: bool) -> Result<(), String> {
        self.set("enabled", on)
    }

    /// Reading the text in photos: on unless an admin turned it off.
    pub fn text_enabled(&self) -> bool {
        self.on("text")
    }

    pub fn set_text_enabled(&self, on: bool) -> Result<(), String> {
        self.set("text", on)
    }

    /// Checking photos for sensitive content: on unless an admin turned it off (it needs its model first,
    /// which only an admin downloads).
    pub fn sensitive_enabled(&self) -> bool {
        self.on("sensitive")
    }

    pub fn set_sensitive_enabled(&self, on: bool) -> Result<(), String> {
        self.set("sensitive", on)
    }

    pub fn status(&self, part: Part) -> Fetch {
        lock(&self.slots[part.slot()].fetch).clone()
    }

    /// Ask a running download to stop (what has arrived is kept, and a new download resumes it).
    pub fn cancel(&self, part: Part) -> bool {
        let slot = &self.slots[part.slot()];
        let running = lock(&slot.fetch).running;
        if running {
            slot.cancel.store(true, Ordering::SeqCst);
        }
        running
    }

    /// Fetch `part`'s models into the model folder `dir` on a thread. False when that one is
    /// already running.
    pub fn start(&self, part: Part, dir: &Path, mirrors_file: Option<PathBuf>) -> Result<bool, String> {
        let env = std::env::var(models::MIRRORS_ENV).ok();
        let (env, file) = (env.as_deref(), mirrors_file.as_deref());
        let sets: Vec<models::Download> = match part {
            Part::Search => vec![(models::SIGLIP_FILES, models::mirrors(env, file), dir.to_path_buf())],
            Part::Text => models::ocr_downloads(&dir.join(lightcraft_engine::vision::TEXT_DIR), env, file),
            Part::Faces => models::face_downloads(&dir.join(lightcraft_engine::vision::FACES_DIR), env, file),
            Part::Sensitive => models::nsfw_downloads(&dir.join(lightcraft_engine::vision::SENSITIVE_DIR), env, file),
        };
        let slot = &self.slots[part.slot()];
        {
            let mut f = lock(&slot.fetch);
            if f.running {
                return Ok(false);
            }
            let total = sets.iter().flat_map(|(files, _, _)| files.iter()).filter_map(|f| f.size).sum();
            *f = Fetch { running: true, total, ..Fetch::default() };
        }
        slot.cancel.store(false, Ordering::SeqCst);
        let (fetch, cancel) = (slot.fetch.clone(), slot.cancel.clone());
        let what = part.what();
        let spawned = std::thread::Builder::new().name("lc-model-download".into()).spawn(move || {
            // (bytes of the sets finished so far, which the next set's progress adds to)
            let mut before = 0u64;
            let mut result = Ok(());
            for (files, mirrors, to) in &sets {
                let mut report = |p: &Progress| {
                    let mut f = lock(&fetch);
                    f.done = before + p.done;
                    f.total = f.total.max(f.done);
                    f.file.clone_from(&p.file);
                };
                let done =
                    guard::catch(what, || models::download(files, mirrors, to, &Options::default(), &cancel, &mut report).map_err(|e| e.to_string()));
                if let Ok(Err(e)) | Err(e) = done {
                    result = Err(e);
                    break;
                }
                before += files.iter().filter_map(|f| f.size).sum::<u64>();
            }
            let mut f = lock(&fetch);
            f.running = false;
            match result {
                Ok(()) => f.finished = true,
                Err(e) => {
                    log::warn!("downloading {what}: {e}");
                    f.error = Some(e);
                }
            }
        });
        match spawned {
            Ok(_) => Ok(true),
            Err(e) => {
                lock(&slot.fetch).running = false;
                Err(format!("can't start the download: {e}"))
            }
        }
    }

    /// Stops what runs (the server is shutting down).
    pub fn shut_down(&self) {
        for s in &self.slots {
            s.cancel.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lc-switch-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::create_dir_all(&d);
        d
    }

    #[test]
    fn on_until_turned_off_and_a_damaged_file_means_on() {
        let d = dir("flag");
        let s = Switch::new(&d);
        assert!(s.enabled() && s.text_enabled(), "a server with no file keeps working");
        s.set_enabled(false).unwrap();
        assert!(!s.enabled());
        assert!(s.text_enabled(), "one switch doesn't turn the other off");
        s.set_text_enabled(false).unwrap();
        assert!(!s.text_enabled() && !s.enabled(), "and setting one keeps the other");
        s.set_enabled(true).unwrap();
        assert!(s.enabled() && !s.text_enabled());
        std::fs::write(d.join(FILE), b"{not json").unwrap();
        assert!(s.enabled() && s.text_enabled(), "damaged: on, not a crash");
        s.set_text_enabled(false).unwrap();
        assert!(!s.text_enabled(), "and it can be written over");
        assert!(Switch::default().enabled());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn schedule_window_wraps_midnight_and_pause_is_kept() {
        let d = dir("sched");
        let s = Switch::new(&d);
        assert!(!s.paused(Part::Text) && s.window(Part::Text).is_none() && s.in_window(Part::Text, 700));
        s.set_schedule(Part::Text, true, Some((22 * 60, 6 * 60))).unwrap();
        assert!(s.paused(Part::Text) && !s.paused(Part::Search), "per part");
        assert!(s.in_window(Part::Text, 23 * 60) && s.in_window(Part::Text, 60) && !s.in_window(Part::Text, 12 * 60));
        s.set_schedule(Part::Text, false, Some((60, 120))).unwrap();
        assert!(s.in_window(Part::Text, 90) && !s.in_window(Part::Text, 120));
        s.set_schedule(Part::Text, false, None).unwrap();
        assert!(s.window(Part::Text).is_none());
        assert!(s.set_schedule(Part::Text, false, Some((1440, 0))).is_err());
        // (a pause leaves the window, and any kind of work can be paused)
        s.set_schedule(Part::Text, false, Some((60, 120))).unwrap();
        s.pause_work("text", true).unwrap();
        s.pause_work("previews", true).unwrap();
        let s = Switch::new(&d);
        assert!(s.paused(Part::Text) && s.window(Part::Text) == Some((60, 120)) && s.work_paused("previews") && !s.work_paused("video"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_pace_is_per_part_and_user_and_counts_the_time_between_batches() {
        let s = Switch::default();
        let per_minute = |part: Part, user: Option<&str>| s.pace(part).per_minute(user);
        assert_eq!(per_minute(Part::Search, None), None);
        assert!(s.pace(Part::Search).last(None).is_none());
        s.record(Part::Search, "ann", 0, 1.0);
        assert_eq!(per_minute(Part::Search, None), None, "nothing done is no pace");
        s.record(Part::Search, "ann", 30, 30.0);
        s.record(Part::Search, "bob", 10, 5.0);
        let all = per_minute(Part::Search, None).unwrap();
        let ann = per_minute(Part::Search, Some("ann")).unwrap();
        assert!((all - 80.0).abs() < 2.0, "40 photos since ann's batch began, 30 s ago: {all}");
        assert!((ann - 60.0).abs() < 2.0, "{ann}");
        assert_eq!(per_minute(Part::Text, None), None, "per part");
        assert_eq!(per_minute(Part::Search, Some("cat")), None);
        assert!(s.pace(Part::Search).last(None).is_some_and(|d| d < Duration::from_secs(5)));
        assert!(s.pace(Part::Search).last(Some("cat")).is_none());
        // (a batch that ended long ago no longer counts, but says when the last photo was done)
        lock(&s.pace(Part::Faces).0).insert("ann".into(), VecDeque::from([(Instant::now() - Duration::from_secs(3600), 5, 1.0)]));
        assert_eq!(per_minute(Part::Faces, None), None);
        assert!(s.pace(Part::Faces).last(None).is_some_and(|d| d >= Duration::from_secs(3600)));
        s.working(Some((Part::Text, "ann")));
        assert!(s.now().is_some_and(|(p, u, _)| p == Part::Text && u == "ann"));
        s.working(None);
        assert!(s.now().is_none());
    }

    #[test]
    fn a_second_download_does_not_start_while_one_runs() {
        let s = Switch::default();
        lock(&s.slots[Part::Text.slot()].fetch).running = true;
        assert_eq!(s.start(Part::Text, Path::new("nowhere"), None), Ok(false));
        assert!(s.cancel(Part::Text), "a running download is asked to stop");
        assert!(!s.cancel(Part::Search), "the others are not running");
        lock(&s.slots[Part::Text.slot()].fetch).running = false;
        assert!(!s.cancel(Part::Text), "nothing to stop");
    }
}
