//! The server's work on photos always ends (HB-1040): every kind of work accounts for every photo of the library once (done,
//! left, waiting for something it names, couldn't be done with the reason, or skipped), a photo that can't be done never
//! holds up the others or the count, and an admin can pause, retry, skip, start over and take work back from a device.
//! Over real HTTP; the models are stand-ins and every picture is made here.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use lightcraft_engine::catalog::{Catalog, Op, Photo, PhotoId, Source};
use lightcraft_server::{Config, Server, accounts};
use lightcraft_vision::fake::{FAKE_DIM, FAKE_ID, FakeEmbedder};
use lightcraft_vision::{Embedder, Error as VisionError};
use serde_json::{Value, json};

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lc-server-processing-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A small flat photo, its colour made from `n`.
fn picture(n: usize) -> Vec<u8> {
    let rgb = [(n * 37 % 200) as u8, (n * 91 % 230) as u8, (n * 53 % 240) as u8, 255];
    let img = lightcraft_raster::Rgba8 { width: 64, height: 48, data: vec![rgb; 64 * 48] };
    lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&img), &lightcraft_codecs::EncodeMeta::default()).unwrap()
}

/// Make the file unreadable as a photo, the way a disk does it: the same size and the same time.
fn spoil(path: &Path) {
    let m = std::fs::metadata(path).unwrap();
    std::fs::write(path, vec![0x5a; m.len() as usize]).unwrap();
    std::fs::File::options().write(true).open(path).unwrap().set_modified(m.modified().unwrap()).unwrap();
}

/// The stand-in model, which can be broken (every photo fails) and counts what it is asked.
#[derive(Default)]
struct Model {
    broken: AtomicBool,
    asked: AtomicUsize,
}

impl Embedder for Model {
    fn model_id(&self) -> &str {
        FAKE_ID
    }
    fn dim(&self) -> usize {
        FAKE_DIM
    }
    fn encode_text(&self, t: &str) -> Result<Vec<f32>, VisionError> {
        FakeEmbedder.encode_text(t)
    }
    fn encode_images(&self, imgs: &[&lightcraft_raster::Rgba8]) -> Result<Vec<Vec<f32>>, VisionError> {
        self.asked.fetch_add(imgs.len(), Ordering::SeqCst);
        if self.broken.load(Ordering::SeqCst) {
            return Err(VisionError::Invalid("the graphics card is gone"));
        }
        FakeEmbedder.encode_images(imgs)
    }
}

/// A server with one user, `ann` (an admin), whose library folder is `nas`.
struct Lab {
    root: PathBuf,
    data: PathBuf,
    nas: PathBuf,
    server: Option<Server>,
    model: Arc<Model>,
    base: String,
    admin: String,
    token: String,
    /// How long after its first and its second failure a photo is tried again.
    waits: [Duration; 2],
}

impl Lab {
    /// `n` photos in the library folder; `moved`: the work ann's devices have taken over before the server starts.
    fn new(tag: &str, n: usize, moved: &[&str]) -> Lab {
        Lab::with(tag, n, moved, Duration::from_millis(100))
    }

    fn with(tag: &str, n: usize, moved: &[&str], wait: Duration) -> Lab {
        let root = temp(tag);
        let (nas, data) = (root.join("nas"), root.join("data"));
        std::fs::create_dir_all(&nas).unwrap();
        for i in 0..n {
            std::fs::write(nas.join(format!("p{i:03}.png")), picture(i)).unwrap();
        }
        accounts::set_user(&data, "ann", "correct horse", false).unwrap();
        accounts::set_admin(&data, "ann", true).unwrap();
        accounts::add_folder(&data, "ann", &nas.to_string_lossy(), Some("Photos")).unwrap();
        let mine = accounts::user_dir(&data, "ann");
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::write(mine.join("offload.json"), json!({"moved": moved}).to_string()).unwrap();
        let mut lab = Lab {
            root,
            data,
            nas,
            server: None,
            model: Arc::new(Model::default()),
            base: String::new(),
            admin: String::new(),
            token: String::new(),
            waits: [wait; 2],
        };
        lab.start();
        lab
    }

    fn start(&mut self) {
        let mut cfg = Config::new(&self.data, "127.0.0.1:0");
        cfg.scan_interval = None;
        cfg.preview_threads = Some(1);
        cfg.embedder = Some(self.model.clone());
        cfg.vision_dir = Some(self.data.join("no-model-here"));
        cfg.retry_after = self.waits;
        cfg.device_away = Some(Duration::from_millis(300));
        let server = Server::start(cfg).unwrap();
        self.base = format!("http://{}", server.addr());
        self.server = Some(server);
        let sign_in = json!({"user": "ann", "password": "correct horse", "device": "t"}).to_string();
        self.admin = String::new();
        self.admin = self.call("POST", "/api/admin/login", Some(sign_in.as_bytes())).1["token"].as_str().unwrap().to_string();
        self.token = String::new();
        self.token = self.call("POST", "/api/login", Some(sign_in.as_bytes())).1["token"].as_str().unwrap().to_string();
        self.scanned(0);
    }

    fn stop(&mut self) {
        drop(self.server.take());
    }

    fn server(&self) -> &Server {
        self.server.as_ref().unwrap()
    }

    fn call(&self, method: &str, path: &str, body: Option<&[u8]>) -> (u16, Value) {
        let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
        let token = if path.starts_with("/api/admin/") { &self.admin } else { &self.token };
        let (url, auth) = (format!("{}{path}", self.base), format!("Bearer {token}"));
        let r = match method {
            "GET" => agent.get(url).header("Authorization", auth).call(),
            "PUT" => agent.put(url).header("Authorization", auth).send(body.unwrap_or(&[])),
            _ => agent.post(url).header("Authorization", auth).send(body.unwrap_or(&[])),
        };
        let mut r = r.unwrap();
        (r.status().as_u16(), serde_json::from_slice(&r.body_mut().read_to_vec().unwrap_or_default()).unwrap_or(Value::Null))
    }

    fn admin(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, v) = self.call(method, &format!("/api/admin/{path}"), Some(body.to_string().as_bytes()));
        assert_eq!(status, 200, "{method} {path}: {v}");
        v
    }

    fn search(&self) -> Value {
        self.admin("GET", "search", Value::Null)
    }

    fn scanned(&self, before: u64) {
        self.until("the scan", || {
            let s = self.server().folder_status("ann");
            (s.scans > before && !s.scanning && (s.previews == 0 || s.previews_paused), format!("{s:?}"))
        });
    }

    /// Wait for `ok` (looking for work all the while), or say what it last saw.
    fn until(&self, what: &str, mut ok: impl FnMut() -> (bool, String)) {
        let mut last = String::new();
        for _ in 0..1200 {
            self.server().index_for_search();
            let (done, seen) = ok();
            if done {
                return;
            }
            last = seen;
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("gave up waiting for {what}: {last}");
    }

    /// Wait until the search work says `ok` of the admin's answer.
    fn until_search(&self, what: &str, mut ok: impl FnMut(&Value) -> bool) -> Value {
        let mut last = Value::Null;
        self.until(what, || {
            last = self.search();
            (ok(&last), last.to_string())
        });
        last
    }

    fn push(&self, ops: &[Op]) {
        let head = self.call("GET", "/api/ops?since=0&limit=1", None).1["head"].as_u64().unwrap();
        let (status, v) = self.call("POST", "/api/ops", Some(json!({"base": head, "ops": ops}).to_string().as_bytes()));
        assert_eq!(status, 200, "{v}");
    }

    /// A photo a device of ann's adds, whose content is `hash` (its files are not here).
    fn add_photo(&self, n: u32, name: &str, hash: &str) {
        let mut c = Catalog::new();
        c.set_id_space(100 + n);
        let mut p = Photo::new(c.alloc_photo_id(), Source::File { path: format!("/phone/{name}") }, name, "PNG", 64, 48, "2026-01-01T00:00:00");
        p.content_hash = Some(hash.to_string());
        self.push(&[Op::AddPhoto { photo: Box::new(p) }]);
    }

    /// The library's photo ids by file name.
    fn id_of(&self, name: &str) -> PhotoId {
        let snap = self.call("GET", "/api/snapshot", None).1;
        let id = snap["catalog"]["photos"].as_object().unwrap().values().find(|p| p["file_name"] == name).unwrap()["id"].as_u64().unwrap();
        PhotoId(id)
    }

    fn finish(mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// ---- what kept the counts from ending ----------------------------------------------------------------------------------

/// A photo in the library whose files never reached the server can't be described: it is not "to go", and the devices'
/// status row ends.
#[test]
fn a_photo_whose_original_never_came_is_not_left_to_do() {
    let lab = Lab::new("no-original", 3, &[]);
    lab.add_photo(1, "phone.png", &format!("{:032x}", 0xabcdef));
    // (the counts may be a moment old: the photo just added is in the next ones)
    let counted = |s: &Value| s["schedule"]["left"] == 0 && s["users"][0]["work"]["search"]["waiting"] == 1;
    lab.until_search("the three photos here", |s| s["users"][0]["indexed"] == 3 && counted(s));
    let a = lab.call("GET", "/api/activity", None).1;
    assert_eq!((&a["search"]["done"], &a["search"]["total"]), (&json!(3), &json!(3)), "{a}");
    lab.finish();
}

/// Previews are counted over the photos of the library, once each, as every other kind of work is: a photo in two folders
/// is one photo.
#[test]
fn previews_are_counted_over_the_same_photos_as_the_rest() {
    let lab = Lab::new("same-set", 3, &[]);
    std::fs::create_dir_all(lab.nas.join("again")).unwrap();
    std::fs::copy(lab.nas.join("p000.png"), lab.nas.join("again/copy.png")).unwrap();
    lab.server().scan("ann");
    lab.scanned(1);
    let s = lab.until_search("the counts", |s| s["previews"]["photos"].is_u64() && s["users"][0]["indexed"] == 3);
    assert_eq!((&s["previews"]["have"], &s["previews"]["photos"], &s["users"][0]["total"]), (&json!(3), &json!(3), &json!(3)), "{s}");
    lab.finish();
}

/// Every photo whose previews couldn't be built is counted (not the first twenty), and the models' work ends without them.
#[test]
fn previews_that_cannot_be_built_are_all_counted_and_the_rest_ends() {
    let lab = Lab::new("spoiled", 30, &["previews"]);
    for i in 0..24 {
        spoil(&lab.nas.join(format!("p{i:03}.png")));
    }
    // (the device gives the previews back: this server builds them now, without anyone asking it to)
    let (status, _) = lab.call("PUT", "/api/work/settings", Some(json!({"moved": []}).to_string().as_bytes()));
    assert_eq!(status, 200);
    let s = lab.until_search("the six good photos", |s| s["previews"]["left"] == 0 && s["users"][0]["indexed"] == 6 && s["schedule"]["left"] == 0);
    assert_eq!(s["previews"]["users"][0]["errors"], 24, "{s}");
    lab.finish();
}

/// What was done for photos since deleted is not counted as done: the numbers are about the photos of the library.
#[test]
fn a_deleted_photo_is_not_counted_as_done() {
    let lab = Lab::new("deleted", 4, &[]);
    lab.until_search("the four photos", |s| s["users"][0]["indexed"] == 4);
    lab.push(&[Op::SetDeleted { id: lab.id_of("p000.png"), deleted: true }]);
    lab.add_photo(1, "phone.png", &format!("{:032x}", 0xabcdef));
    let s = lab.until_search("the new count", |s| s["users"][0]["indexed"] == 3);
    assert_eq!(s["users"][0]["total"], 4, "{s}");
    lab.finish();
}

/// A model that stops working is the model's problem: no photo is given up on, and they are done once it works again.
#[test]
fn a_broken_model_costs_no_photo_its_turn() {
    let mut lab = Lab::new("broken-model", 0, &[]);
    lab.model.broken.store(true, Ordering::SeqCst);
    for i in 0..12 {
        std::fs::write(lab.nas.join(format!("p{i:03}.png")), picture(i)).unwrap();
    }
    lab.server().scan("ann");
    lab.scanned(1);
    let s = lab.until_search("the problem", |s| s["users"][0]["work"]["search"]["problem"].is_string());
    assert_eq!(s["users"][0]["work"]["search"]["failed"], 0, "no photo is to blame: {s}");
    lab.model.broken.store(false, Ordering::SeqCst);
    // (an admin who starts it now need not wait for the next try)
    lab.admin("POST", "search/first/search", Value::Null);
    lab.until_search("all twelve", |s| s["users"][0]["indexed"] == 12 && s["schedule"]["left"] == 0);
    lab.stop();
    lab.finish();
}

// ---- what an admin sees and can do --------------------------------------------------------------------------------------

/// A kind of work, as `GET /api/admin/work` says it is.
fn work(lab: &Lab, kind: &str) -> Value {
    lab.admin("GET", "work", Value::Null)[kind].clone()
}

/// Wait until `kind` is as `ok` says: what the admin is told then.
fn until_work(lab: &Lab, kind: &str, what: &str, mut ok: impl FnMut(&Value) -> bool) -> Value {
    let mut last = Value::Null;
    lab.until(what, || {
        last = work(lab, kind);
        (ok(&last), last.to_string())
    });
    adds_up(&last);
    last
}

/// Every photo is counted once, for everyone and for each user.
fn adds_up(w: &Value) {
    let sum = |v: &Value| ["done", "left", "waiting", "failed", "skipped"].iter().map(|k| v[*k].as_u64().unwrap()).sum::<u64>();
    for v in w["users"].as_array().unwrap().iter().chain([w]) {
        assert_eq!(sum(v), v["total"].as_u64().unwrap(), "{v}");
        let waits: u64 = v["waits"].as_object().unwrap().values().map(|n| n.as_u64().unwrap()).sum();
        assert_eq!(waits, v["waiting"].as_u64().unwrap(), "{v}");
    }
}

fn is(w: &Value, state: &str, waiting_for: Option<&str>) -> bool {
    w["state"] == state && w["waitingFor"].as_str() == waiting_for
}

fn names(list: &Value) -> Vec<&str> {
    list["photos"].as_array().unwrap().iter().map(|p| p["name"].as_str().unwrap()).collect()
}

/// The bytes a request body needs.
fn put(lab: &Lab, path: &str, bytes: &[u8]) {
    let (status, v) = lab.call("PUT", path, Some(bytes));
    assert_eq!(status, 200, "{path}: {v}");
}

/// Files that can't be read: tried three times, listed with the reason a page at a time, tried again or skipped by an
/// admin, one or all of them; and the page's state follows.
#[test]
fn failed_photos_are_listed_tried_again_and_skipped() {
    let lab = Lab::new("lists", 9, &["previews"]);
    let bad: Vec<String> = (0..5).map(|i| format!("p{i:03}.png")).collect();
    bad.iter().for_each(|n| spoil(&lab.nas.join(n)));
    put(&lab, "/api/work/settings", json!({"moved": []}).to_string().as_bytes());
    let w = until_work(&lab, "previews", "the previews", |w| w["left"] == 0 && w["failed"] == 5);
    assert!(is(&w, "problems", None), "{w}");
    assert_eq!((&w["done"], &w["total"], &w["doable"]), (&json!(4), &json!(9), &json!(4)), "the bar measures what can be done: {w}");
    // (the model's work ends too: a photo without previews is one it can't do)
    let s = until_work(&lab, "search", "the descriptions", |w| w["done"] == 4 && w["failed"] == 5);
    assert!(is(&s, "problems", None), "{s}");

    let first = lab.admin("GET", "work/previews/failed?limit=2", Value::Null);
    assert_eq!((&first["total"], first["photos"].as_array().unwrap().len()), (&json!(5), 2), "{first}");
    let one = &first["photos"][0];
    assert_eq!((&one["user"], &one["why"], &one["tries"], &one["retryAt"]), (&json!("ann"), &json!("failed"), &json!(3), &Value::Null), "{one}");
    assert!(one["reason"].as_str().is_some_and(|r| !r.is_empty()), "{one}");
    let rest = lab.admin("GET", "work/previews/failed?offset=2&limit=100", Value::Null);
    let mut all: Vec<&str> = names(&first).into_iter().chain(names(&rest)).collect();
    all.sort_unstable();
    assert_eq!(all, bad, "each photo on one page");
    let why = lab.admin("GET", "work/search/failed?limit=1", Value::Null);
    assert!(why["photos"][0]["reason"].as_str().unwrap().starts_with("it has no preview: "), "{why}");

    // one is good again: tried again it is done, by the model too
    std::fs::write(lab.nas.join("p000.png"), picture(0)).unwrap();
    lab.server().scan("ann");
    lab.scanned(1);
    let key = rest["photos"].as_array().unwrap().iter().chain(first["photos"].as_array().unwrap()).find(|p| p["name"] == "p000.png").unwrap()["key"]
        .clone();
    lab.admin("POST", "work/previews/retry", json!({"user": "ann", "keys": [key]}));
    until_work(&lab, "previews", "the one tried again", |w| w["done"] == 5 && w["failed"] == 4);
    until_work(&lab, "search", "its description", |w| w["done"] == 5 && w["failed"] == 4);

    // skipped, one and then all of them: nothing is wrong any more, and a skip can be undone
    let two = lab.admin("GET", "work/previews/failed?limit=1", Value::Null)["photos"][0]["key"].clone();
    lab.admin("POST", "work/previews/skip", json!({"user": "ann", "keys": [two]}));
    let w = until_work(&lab, "previews", "one skipped", |w| w["skipped"] == 1);
    assert!(is(&w, "problems", None) && w["failed"] == 3, "{w}");
    lab.admin("POST", "work/previews/skip", json!({"list": "failed"}));
    let w = until_work(&lab, "previews", "all skipped", |w| w["skipped"] == 4);
    assert!(is(&w, "finished", None), "{w}");
    assert_eq!(lab.admin("GET", "work/previews/skipped", Value::Null)["total"], 4);
    lab.admin("POST", "work/previews/unskip", Value::Null);
    let w = until_work(&lab, "previews", "tried again and failed", |w| w["skipped"] == 0 && w["failed"] == 4);
    assert!(is(&w, "problems", None), "{w}");

    // what isn't one is refused in words
    for (method, path, body, status) in [
        ("GET", "work/previews/done", Value::Null, 404),
        ("GET", "work/colours/failed", Value::Null, 404),
        ("POST", "work/previews/explode", Value::Null, 404),
        ("POST", "work/previews/retry", json!({"user": "nobody"}), 404),
        ("POST", "work/previews/retry", json!({"keys": ["../../etc"]}), 400),
        ("POST", "work/previews/restart", json!({"keys": [key]}), 400),
        ("POST", "work/previews/first", Value::Null, 400),
    ] {
        let (got, v) = lab.call(method, &format!("/api/admin/{path}"), Some(body.to_string().as_bytes()));
        assert_eq!(got, status, "{method} {path}: {v}");
        assert!(v["error"].as_str().is_some_and(|e| !e.is_empty()), "{v}");
    }
    let url = format!("{}/api/admin/work", lab.base);
    let device = ureq::get(url).config().http_status_as_error(false).build().header("Authorization", format!("Bearer {}", lab.token)).call().unwrap();
    assert_eq!(device.status().as_u16(), 401, "a device's sign-in is not an admin's");
    lab.finish();
}

/// A photo without an original waits for one, and can be skipped; one that comes later is done without anyone asking.
#[test]
fn an_original_that_comes_late_is_done_and_one_that_never_comes_can_be_skipped() {
    let mut lab = Lab::new("late", 1, &[]);
    let (late, never) = (picture(77), format!("{:032x}", 0xabcdef));
    let hash = lightcraft_preview::content_hash(&late).to_string();
    lab.add_photo(1, "late.png", &hash);
    lab.add_photo(2, "never.png", &never);
    let w = until_work(&lab, "search", "the photo here", |w| w["done"] == 1 && w["left"] == 0 && w["total"] == 3);
    assert!(is(&w, "waiting", Some("originals")) && w["waits"]["original"] == 2, "{w}");
    let l = lab.admin("GET", "work/search/waiting", Value::Null);
    assert_eq!((names(&l), &l["photos"][0]["why"]), (vec!["late.png", "never.png"], &json!("original")), "{l}");

    // (its device sent the original and never the previews: this server makes them, after a while or a restart)
    put(&lab, &format!("/api/blobs/original/{hash}"), &late);
    std::thread::sleep(Duration::from_millis(150));
    lab.stop();
    lab.start();
    let w = until_work(&lab, "search", "the late one", |w| w["done"] == 2);
    assert!(is(&w, "waiting", Some("originals")) && w["waits"]["original"] == 1, "{w}");

    for kind in ["previews", "search"] {
        lab.admin("POST", &format!("work/{kind}/skip"), json!({"list": "waiting"}));
        let w = until_work(&lab, kind, "the skip", |w| w["skipped"] == 1);
        assert!(is(&w, "finished", None), "{w}");
    }
    lab.finish();
}

/// Work a user's device took over and left: it waits for the device, says so, and an admin takes it back.
#[test]
fn work_a_vanished_device_holds_waits_for_it_and_can_be_taken_back() {
    let lab = Lab::new("vanished", 6, &["previews", "search"]);
    let claim = |parts: Value| lab.call("POST", "/api/work/claim", Some(json!({"parts": parts, "max": 4}).to_string().as_bytes())).1;
    let got = claim(json!({"previews": "", "search": FAKE_ID}));
    let held = got["items"].as_array().unwrap().len();
    assert!(held > 0, "{got}");
    let w = work(&lab, "previews");
    assert!(is(&w, "working", None) && w["devices"].as_u64() == Some(held as u64), "a device has them: {w}");
    // the device lets them go and is never seen again
    let items: Vec<Value> = got["items"].as_array().unwrap().iter().map(|i| json!({"part": i["part"], "key": i["key"]})).collect();
    lab.call("POST", "/api/work/release", Some(json!({"items": items}).to_string().as_bytes()));
    let w = until_work(&lab, "previews", "the device to be missed", |w| w["waits"]["device"] == 6 && w["users"][0]["away"] == true);
    assert!(is(&w, "waiting", Some("device")), "{w}");
    assert_eq!((&w["users"][0]["moved"], &w["users"][0]["away"]), (&json!(true), &json!(true)), "{w}");
    assert!(w["actions"].as_array().unwrap().contains(&json!("here")), "{w}");
    // (the user's other devices are told as well: HB-1024)
    let told = lab.call("GET", "/api/activity", None).1;
    assert_eq!((&told["previews"]["done"], &told["previews"]["total"]), (&json!(0), &json!(6)), "{told}");

    lab.admin("POST", "work/previews/here", json!({"user": "ann"}));
    let w = until_work(&lab, "previews", "this server's own previews", |w| w["done"] == 6);
    assert!(is(&w, "finished", None) && w["users"][0]["moved"] == false, "{w}");
    let w = until_work(&lab, "search", "the descriptions to wait", |w| w["waits"]["device"] == 6);
    assert!(is(&w, "waiting", Some("device")), "{w}");
    lab.admin("POST", "work/search/here", Value::Null);
    until_work(&lab, "search", "this server's own descriptions", |w| w["done"] == 6 && is(w, "finished", None));
    let refused = claim(json!({"previews": "", "search": FAKE_ID}));
    assert_eq!(refused["takenBack"], json!(["search", "previews"]), "the device hears of it: {refused}");
    lab.finish();
}

/// A device that couldn't do a photo says why; one it only let go is anyone's again, with nothing held against it.
#[test]
fn a_photo_a_device_gives_back_is_done_again_unless_it_is_at_fault() {
    let lab = Lab::with("given-back", 0, &["search"], Duration::from_secs(600));
    for i in 0..3 {
        std::fs::write(lab.nas.join(format!("p{i:03}.png")), picture(i)).unwrap();
    }
    lab.server().scan("ann");
    lab.scanned(1);
    let claim = || lab.call("POST", "/api/work/claim", Some(json!({"parts": {"search": FAKE_ID}, "max": 8}).to_string().as_bytes())).1;
    let mut got = Value::Null;
    lab.until("photos for the device", || {
        got = claim();
        (got["items"].as_array().is_some_and(|i| i.len() == 3), got.to_string())
    });
    let keys: Vec<Value> = got["items"].as_array().unwrap().iter().map(|i| i["key"].clone()).collect();
    let release = json!({"items": [
        {"part": "search", "key": keys[0]},
        {"part": "search", "key": keys[1], "failed": true, "reason": "it can't be shown"},
        {"part": "search", "key": keys[2], "failed": true},
    ]});
    assert_eq!(lab.call("POST", "/api/work/release", Some(release.to_string().as_bytes())).1["released"], 3);
    // (listed at once, not at the next count)
    let l = lab.admin("GET", "work/search/failed", Value::Null);
    let reasons: Vec<&str> = l["photos"].as_array().unwrap().iter().filter(|p| p["tries"] == 1).filter_map(|p| p["reason"].as_str()).collect();
    assert_eq!(reasons.len(), 2, "{l}");
    assert!(reasons.contains(&"it can't be shown") && reasons.contains(&"a device couldn't do it"), "{l}");
    let again = claim();
    assert!(again["items"].as_array().unwrap().iter().any(|i| i["key"] == keys[0]), "the one let go is offered again: {again}");
    lab.finish();
}

/// Pauses, what failed and what was skipped are still known after a restart.
#[test]
fn a_restart_keeps_the_pauses_the_failures_and_the_skips() {
    let mut lab = Lab::new("restart", 5, &["previews"]);
    (0..2).for_each(|i| spoil(&lab.nas.join(format!("p{i:03}.png"))));
    put(&lab, "/api/work/settings", json!({"moved": []}).to_string().as_bytes());
    until_work(&lab, "previews", "the failures", |w| w["failed"] == 2 && w["left"] == 0);
    until_work(&lab, "search", "the descriptions", |w| w["done"] == 3);
    let l = lab.admin("GET", "work/previews/failed?limit=1", Value::Null);
    lab.admin("POST", "work/previews/skip", json!({"keys": [l["photos"][0]["key"]]}));
    for kind in ["previews", "search", "video"] {
        lab.admin("POST", &format!("work/{kind}/pause"), Value::Null);
    }
    lab.stop();
    lab.start();
    let w = until_work(&lab, "previews", "the count", |w| w["counting"] == false);
    assert!(is(&w, "paused", None), "{w}");
    // (a failure gets one more try after a restart: what was wrong may be mended)
    assert_eq!((&w["left"], &w["skipped"], &w["done"]), (&json!(1), &json!(1), &json!(3)), "{w}");
    assert!(is(&work(&lab, "search"), "paused", None));
    assert_eq!(lab.admin("GET", "video", Value::Null)["paused"], true);
    let old = lab.search();
    assert_eq!(old["previews"]["paused"], true, "older pages and apps are told too: {old}");

    // a paused kind does nothing, resumed it goes on
    std::fs::write(lab.nas.join("new.png"), picture(50)).unwrap();
    lab.server().scan("ann");
    lab.until("the new file", || {
        let s = lab.server().folder_status("ann");
        (s.scans > 1 && !s.scanning, format!("{s:?}"))
    });
    std::thread::sleep(Duration::from_millis(300));
    let w = work(&lab, "previews");
    assert!(is(&w, "paused", None) && w["left"] == 2, "{w}");
    lab.admin("POST", "work/previews/resume", Value::Null);
    until_work(&lab, "previews", "the new preview", |w| w["done"] == 4 && is(w, "problems", None));
    let l = lab.admin("GET", "work/previews/failed", Value::Null);
    assert_eq!((&l["total"], &l["photos"][0]["tries"]), (&json!(1), &json!(4)), "the tries before the restart count: {l}");
    lab.admin("POST", "work/search/resume", Value::Null);
    until_work(&lab, "search", "the new description", |w| w["done"] == 4);
    lab.finish();
}

/// A photo the server went down on is tried after the others, and given up on when it keeps happening.
#[test]
fn a_photo_the_server_keeps_going_down_on_is_given_up_on() {
    let mut lab = Lab::new("fatal", 3, &["search"]);
    let key = lab.admin("GET", "work/search/waiting", Value::Null);
    assert!(key["photos"].is_array(), "{key}");
    lab.stop();
    let fatal = lightcraft_preview::content_hash(&picture(0)).to_string();
    // (the marker a run leaves when it doesn't end)
    let marks = lab.data.join("processing");
    let kept: Vec<PathBuf> = std::fs::read_dir(&marks).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    assert!(kept.is_empty(), "a server that stopped well leaves none: {kept:?}");
    for _ in 0..3 {
        std::fs::create_dir_all(&marks).unwrap();
        std::fs::write(marks.join("search-1.json"), json!({"user": "ann", "kind": "search", "photos": [[fatal, "p000.png"]]}).to_string()).unwrap();
        lab.start();
        lab.stop();
    }
    lab.start();
    put(&lab, "/api/work/settings", json!({"moved": []}).to_string().as_bytes());
    let w = until_work(&lab, "search", "the others", |w| w["done"] == 2 && w["failed"] == 1);
    assert!(is(&w, "problems", None), "{w}");
    let l = lab.admin("GET", "work/search/failed", Value::Null);
    assert_eq!((names(&l), &l["photos"][0]["tries"]), (vec!["p000.png"], &json!(3)), "{l}");
    lab.finish();
}

/// Building every preview again is shown as that: the photos keep their previews meanwhile, and a restart goes on with the
/// same total instead of calling what is left "missing".
#[test]
fn a_rebuild_that_goes_on_after_a_restart_keeps_its_total() {
    let mut lab = Lab::new("rebuild", 6, &[]);
    until_work(&lab, "previews", "the first previews", |w| w["done"] == 6);
    // (file times have a resolution: let the new ones be later)
    std::thread::sleep(Duration::from_millis(1100));
    lab.admin("POST", "work/previews/pause", Value::Null);
    lab.admin("POST", "work/previews/restart", Value::Null);
    let w = until_work(&lab, "previews", "the rebuild", |w| w["again"].is_object());
    assert_eq!((&w["again"], &w["done"], &w["left"]), (&json!({"done": 0, "total": 6}), &json!(6), &json!(0)), "{w}");
    lab.stop();
    // two were built again before the server stopped
    let blobs = accounts::user_dir(&lab.data, "ann").join("blobs/mini");
    let minis: Vec<PathBuf> = walk(&blobs);
    assert_eq!(minis.len(), 6);
    let later = std::time::SystemTime::now() + Duration::from_secs(5);
    minis.iter().take(2).for_each(|p| std::fs::File::options().write(true).open(p).unwrap().set_modified(later).unwrap());
    lab.start();
    let w = until_work(&lab, "previews", "the rebuild to go on", |w| w["again"].is_object());
    assert_eq!((&w["again"], &w["done"]), (&json!({"done": 2, "total": 6}), &json!(6)), "{w}");
    assert_eq!(lab.search()["users"][0]["total"], 6);
    lab.admin("POST", "work/previews/resume", Value::Null);
    let w = until_work(&lab, "previews", "the end of it", |w| w["again"].is_null());
    assert!(is(&w, "finished", None) && w["done"] == 6, "{w}");
    lab.finish();
}

/// Starting over does every photo again, also those that failed.
#[test]
fn a_kind_of_work_can_be_started_over() {
    let lab = Lab::new("over", 4, &[]);
    until_work(&lab, "search", "the descriptions", |w| w["done"] == 4 && is(w, "finished", None));
    let before = lab.model.asked.load(Ordering::SeqCst);
    lab.admin("POST", "work/search/restart", json!({"user": "ann"}));
    lab.until("all four again", || {
        let asked = lab.model.asked.load(Ordering::SeqCst) - before;
        (asked >= 4, asked.to_string())
    });
    until_work(&lab, "search", "the descriptions again", |w| w["done"] == 4 && is(w, "finished", None));
    lab.finish();
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() { out.extend(walk(&e.path())) } else { out.push(e.path()) }
    }
    out.sort();
    out
}
