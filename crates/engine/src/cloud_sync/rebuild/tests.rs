//! Rebuild Previews paused, resumed and stopped (`activity.pause {work: rebuildPreviews}`), against a server that takes each
//! preview only once the test lets it: the photos in hand stay in hand meanwhile.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lightcraft_catalog::PhotoId;
use serde_json::{Value, json};

use crate::Session;
use crate::activity::TaskInfo;
use crate::cloud_sync::{SyncConfig, SyncState};
use crate::work::{HeldState, HeldWork, REBUILD_PREVIEWS};

/// More than any machine has in hand at once ([`crate::prep::proxy_lanes`], at most 4).
const PHOTOS: usize = 9;

struct Server {
    url: String,
    /// It answers (else a request waits).
    open: Arc<AtomicBool>,
    /// The previews it was sent (`/api/blobs/mini/…`), one entry a time.
    minis: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (open, minis) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(Vec::new())));
        let (o, m) = (open.clone(), minis.clone());
        std::thread::spawn(move || {
            for c in listener.incoming().flatten() {
                let (o, m) = (o.clone(), m.clone());
                std::thread::spawn(move || answer(c, &o, &m));
            }
        });
        Self { url, open, minis }
    }

    fn minis(&self) -> usize {
        self.minis.lock().unwrap().len()
    }
}

/// One connection: a request at a time, answered once the server is open.
fn answer(mut c: std::net::TcpStream, open: &AtomicBool, minis: &Mutex<Vec<String>>) {
    let mut r = BufReader::new(c.try_clone().unwrap());
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let path = line.split(' ').nth(1).unwrap_or_default().to_string();
        let mut size = 0u64;
        loop {
            let mut h = String::new();
            if r.read_line(&mut h).unwrap_or(0) == 0 {
                return;
            }
            if let Some(n) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                size = n.trim().parse().unwrap();
            }
            if h.trim().is_empty() {
                break;
            }
        }
        std::io::copy(&mut (&mut r).take(size), &mut std::io::sink()).unwrap();
        while !open.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(2));
        }
        if path.contains("/mini/") {
            minis.lock().unwrap().push(path);
        }
        if c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").is_err() {
            return;
        }
    }
}

struct Case {
    dir: PathBuf,
    server: Server,
    s: Session,
    ids: Vec<u64>,
}

/// A library of [`PHOTOS`] photos signed in to `Server`, its sign-in kept with it.
fn case(tag: &str) -> Case {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!("lc-rebuild-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("in")).unwrap();
    for n in 0..PHOTOS {
        let img = lightcraft_raster::Rgba8 { width: 48, height: 32, data: vec![[20 * n as u8, 90, 200, 255]; 48 * 32] };
        let png = lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&img), &lightcraft_codecs::EncodeMeta::default()).unwrap();
        std::fs::write(dir.join(format!("in/p{n}.png")), png).unwrap();
    }
    let mut s = open(&dir);
    let r = s.execute("library.import", &json!({"paths": [dir.join("in").to_string_lossy()]})).unwrap();
    let ids: Vec<u64> = r["imported"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap()).collect();
    assert_eq!(ids.len(), PHOTOS, "{r}");
    let server = Server::start();
    let mut st = SyncState::new(SyncConfig { server: server.url.clone(), user: "ann".into(), token: "t".into(), ..Default::default() });
    st.save_config(s.library.as_mut().unwrap().files_mut(), None).unwrap();
    s.sync = Some(st);
    Case { dir, server, s, ids }
}

fn open(dir: &Path) -> Session {
    let mut s = Session::new().with_fs();
    s.open_library(dir.join("lib"), false).unwrap();
    s
}

fn row(s: &Session) -> Option<TaskInfo> {
    s.activity.list().into_iter().find(|t| t.label == "Rebuilding previews")
}

fn held(s: &Session) -> Option<HeldWork> {
    s.held_work().into_iter().find(|h| h.work == REBUILD_PREVIEWS)
}

fn until(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn rebuilding(s: &mut Session) -> Value {
    s.execute("sync.status", &json!({})).unwrap()["rebuilding"].clone()
}

impl Case {
    fn rebuild(&mut self, ids: &[u64]) -> u64 {
        self.s.execute("sync.rebuildPreviews", &json!({"ids": ids})).unwrap()["queued"].as_u64().unwrap()
    }

    /// Asks for every photo and waits until each worker has one in hand. Its row, and how many are in hand.
    fn start_all(&mut self) -> (TaskInfo, usize) {
        let ids = self.ids.clone();
        assert_eq!(self.rebuild(&ids), PHOTOS as u64);
        let job = self.s.sync.as_ref().unwrap().rebuild.as_ref().unwrap().0.clone();
        let lanes = crate::prep::proxy_lanes();
        until("each worker takes a photo", || super::lock(&job.queue).len() == PHOTOS - lanes);
        let r = row(&self.s).unwrap();
        assert_eq!((r.work, r.done, r.total), (Some(REBUILD_PREVIEWS), 0, PHOTOS as u64));
        (r, lanes)
    }

    /// The same, then paused.
    fn pause_all(&mut self) -> usize {
        let (row, lanes) = self.start_all();
        self.s.execute("activity.pause", &json!({"id": row.id})).unwrap();
        lanes
    }

    fn ended(&self) {
        until("the row never went", || row(&self.s).is_none());
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        self.server.open.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_paused_rebuild_is_kept_and_goes_on_with_what_is_left() {
    let mut c = case("pause");
    assert!(c.s.execute("activity.pause", &json!({"work": REBUILD_PREVIEWS})).is_err(), "nothing runs: nothing to pause");
    let hand = c.pause_all();
    let paused = |s: &Session| {
        let h = held(s).expect("not held");
        assert_eq!((h.kind, h.label, h.state, h.done, h.total), ("sync", "Rebuilding previews", HeldState::Paused, hand as u64, PHOTOS as u64));
    };
    paused(&c.s);
    assert_eq!(rebuilding(&mut c.s)["count"], hand, "only those in hand are marked in the grid");
    // (pressed again while those end: the photos left are still kept)
    c.s.execute("activity.pause", &json!({"work": REBUILD_PREVIEWS})).unwrap();
    paused(&c.s);
    c.server.open.store(true, Ordering::Relaxed);
    c.ended();
    assert_eq!(c.server.minis(), hand, "the photos in hand are finished, no other is begun");

    // still paused after a restart, and nothing starts by itself
    c.s = Session::new();
    c.s = open(&c.dir);
    paused(&c.s);
    assert!(row(&c.s).is_none());
    // signed out it can't go on: it says so and stays as it is
    let sync = c.s.sync.take();
    assert!(held(&c.s).is_none(), "nothing to show without a server");
    assert!(c.s.execute("activity.resume", &json!({"work": REBUILD_PREVIEWS})).is_err());
    c.s.sync = sync;
    paused(&c.s);

    c.server.open.store(false, Ordering::Relaxed);
    c.s.execute("activity.resume", &json!({"work": REBUILD_PREVIEWS})).unwrap();
    assert!(held(&c.s).is_none());
    let r = row(&c.s).unwrap();
    assert_eq!((r.done, r.total), (hand as u64, PHOTOS as u64), "the bar goes on from where it was");
    c.server.open.store(true, Ordering::Relaxed);
    c.ended();
    let mut sent = c.server.minis.lock().unwrap().clone();
    sent.sort_unstable();
    sent.dedup();
    assert_eq!((c.server.minis(), sent.len()), (PHOTOS, PHOTOS), "every photo once");
    c.s = Session::new();
    c.s = open(&c.dir);
    assert!(held(&c.s).is_none(), "resuming is saved too");
    c.s.execute("activity.resume", &json!({"work": REBUILD_PREVIEWS})).unwrap();
    assert!(row(&c.s).is_none(), "nothing was held: nothing to do");
}

/// Resumed before the photos in hand ended, the run counts on; asked for other photos while paused, it does those as well.
#[test]
fn a_paused_rebuild_goes_on_when_more_is_asked_for() {
    let mut c = case("more");
    let hand = c.pause_all();
    let first = c.ids[0];
    c.s.execute("activity.resume", &json!({"work": REBUILD_PREVIEWS})).unwrap();
    let r = row(&c.s).unwrap();
    assert_eq!((r.done, r.total, held(&c.s)), (0, PHOTOS as u64, None), "those in hand aren't done yet");
    c.s.execute("activity.pause", &json!({"work": REBUILD_PREVIEWS})).unwrap();
    c.server.open.store(true, Ordering::Relaxed);
    c.ended();
    // the first photo is done: it is built again, after the ones that waited, one of which is asked for again too
    let last = *c.ids.last().unwrap();
    assert_eq!(c.rebuild(&[first, last]), (PHOTOS - hand + 1) as u64);
    assert!(held(&c.s).is_none());
    c.ended();
    assert_eq!(c.server.minis(), PHOTOS + 1);
}

#[test]
fn a_stopped_rebuild_is_over() {
    let mut c = case("stop");
    let hand = c.pause_all();
    c.s.execute("activity.stop", &json!({"work": REBUILD_PREVIEWS})).unwrap();
    assert!(held(&c.s).is_none(), "paused, then stopped: forgotten");
    c.server.open.store(true, Ordering::Relaxed);
    c.ended();
    c.s.execute("activity.resume", &json!({"work": REBUILD_PREVIEWS})).unwrap();
    assert!(row(&c.s).is_none());
    // stopped while it runs
    c.server.open.store(false, Ordering::Relaxed);
    let id = c.start_all().0.id;
    c.s.execute("activity.stop", &json!({"id": id})).unwrap();
    assert!(row(&c.s).unwrap().cancelling && held(&c.s).is_none());
    assert!(c.s.execute("activity.pause", &json!({"work": REBUILD_PREVIEWS})).is_err(), "it is ending");
    c.server.open.store(true, Ordering::Relaxed);
    c.ended();
    assert_eq!(c.server.minis(), 2 * hand, "only the photos in hand");
}

/// The photos left out meanwhile (deleted) are skipped, and signing out forgets the rest: they are the account's.
#[test]
fn signing_out_forgets_a_paused_rebuild() {
    let mut c = case("leave");
    c.pause_all();
    c.server.open.store(true, Ordering::Relaxed);
    c.ended();
    c.s.catalog.apply(lightcraft_catalog::Op::RemovePhoto { id: PhotoId(*c.ids.last().unwrap()) }).unwrap();
    c.s.reset_synced_library().unwrap();
    assert!(!c.s.work_held(REBUILD_PREVIEWS));
    let prefs = std::fs::read_to_string(c.dir.join("lib/prefs.json")).unwrap();
    assert!(!prefs.contains(REBUILD_PREVIEWS), "{prefs}");
}
