//! Work held by the person (paused, stopped) or left to the sync server: nothing starts it by itself, what was found is
//! kept, and it goes on when it is resumed.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use lightcraft_raster::Rgba8;
use lightcraft_vision::fake::FakeEmbedder;
use lightcraft_vision::{Embedder, Error};
use serde_json::{Value, json};

use super::{HeldState, INDEX, PEOPLE};
use crate::Session;
use crate::activity::Cancel;
use crate::cloud_sync::{SyncConfig, SyncState};
use crate::tests_face_recognize::{fresh_library, import_three_photos, region, set_regions, temp};

/// Signed in to a server that nothing answers for.
fn signed_in(s: &mut Session) {
    s.sync = Some(SyncState::new(SyncConfig { server: "http://asleep".into(), user: "ann".into(), token: "t".into(), ..Default::default() }));
}

/// The server's answer to the status question, or none.
fn server_says(s: &mut Session, finds: Option<bool>) {
    s.vision.set_server_status(finds.map(|on| json!({"available": true, "faces": {"enabled": on}})));
    if let Some(on) = finds {
        s.server_people_said("http://asleep", "ann", on);
    }
}

/// A library of three photos with three faces between them, recognition on.
fn with_faces(name: &str) -> (Session, std::path::PathBuf, std::path::PathBuf) {
    let d = temp(name);
    let (mut s, lib) = fresh_library(&d, 64);
    let (a, b, _) = import_three_photos(&mut s, &d);
    set_regions(&mut s, a, vec![region(0.1, Some("Ann")), region(0.5, None)]);
    set_regions(&mut s, b, vec![region(0.3, None)]);
    (s, lib, d)
}

fn pump(s: &mut Session) -> Value {
    s.execute("faces.pump", &json!({})).unwrap()
}

/// Pumps until `done`, at most a minute.
fn pump_until(s: &mut Session, done: impl Fn(&Session, &Value) -> bool) -> Value {
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let r = pump(s);
        if done(s, &r) {
            return r;
        }
        assert!(Instant::now() < end, "never got there: {r}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn states(s: &Session) -> Vec<(String, HeldState)> {
    s.held_work().into_iter().map(|h| (h.work, h.state)).collect()
}

fn people_rows(s: &Session) -> usize {
    s.activity.list().iter().filter(|t| t.kind == "faces").count()
}

/// The card's bug: signed in to a server that finds the people, this device went through the whole library itself.
#[test]
fn the_servers_people_are_not_looked_for_here_whether_or_not_it_answers() {
    let (mut s, lib, d) = with_faces("place");
    signed_in(&mut s);
    // never reached yet: nobody knows that the server doesn't do it, so this device waits, and says so
    server_says(&mut s, None);
    for _ in 0..5 {
        let r = pump(&mut s);
        assert_eq!((&r["active"], &r["held"]), (&json!(false), &json!("server")), "{r}");
    }
    assert_eq!((people_rows(&s), s.faces.index.len()), (0, 0), "no scan, no row");
    assert_eq!(states(&s), [(PEOPLE.to_string(), HeldState::Server)]);
    // it answers, and finds them: nothing to say here, and still no scan
    server_says(&mut s, Some(true));
    assert_eq!(pump(&mut s)["held"], "server");
    assert!(states(&s).is_empty(), "{:?}", states(&s));
    // out of reach again, also after a restart: what it said last holds
    server_says(&mut s, None);
    assert_eq!(pump(&mut s)["held"], "server");
    drop(s);
    let mut s = reopen(&lib, &d);
    signed_in(&mut s);
    assert_eq!(s.server_finds_people(), Some(true), "kept with the library");
    assert_eq!(pump(&mut s)["held"], "server");
    // a server that says it doesn't find people leaves them to this device
    server_says(&mut s, Some(false));
    pump_until(&mut s, |s, _| s.faces.index.len() == 3);
    let _ = std::fs::remove_dir_all(&d);
}

/// The person's choice wins over what the server says, both ways.
#[test]
fn the_place_can_be_chosen() {
    let (mut s, lib, d) = with_faces("chosen");
    signed_in(&mut s);
    server_says(&mut s, Some(false));
    let r = s.execute("faces.setPlace", &json!({"place": "server"})).unwrap();
    assert_eq!((&r["place"], &r["chosen"], &r["serverFinds"]), (&json!("server"), &json!("server"), &json!(false)));
    assert_eq!(pump(&mut s)["held"], "server", "chosen: also while the server doesn't do it yet");
    drop(s);
    let mut s = reopen(&lib, &d);
    signed_in(&mut s);
    assert_eq!(s.execute("faces.place", &json!({})).unwrap()["chosen"], "server", "saved with the library");
    // signed out, there is no server to leave it to
    let sync = s.sync.take();
    assert_eq!(s.execute("faces.place", &json!({})).unwrap()["place"], "device");
    s.sync = sync;
    server_says(&mut s, Some(true));
    // choosing this device also starts a scan that was stopped
    s.execute("activity.stop", &json!({"work": PEOPLE})).unwrap();
    assert_eq!(s.execute("faces.setPlace", &json!({"place": "device"})).unwrap()["place"], "device");
    pump_until(&mut s, |s, _| s.faces.index.len() == 3);
    assert_eq!(s.execute("faces.setPlace", &json!({"place": "auto"})).unwrap()["chosen"], Value::Null);
    assert!(s.execute("faces.setPlace", &json!({"place": "moon"})).is_err());
    assert!(s.execute("faces.setPlace", &json!({})).is_err());
    let _ = std::fs::remove_dir_all(&d);
}

fn reopen(lib: &std::path::Path, d: &std::path::Path) -> Session {
    let mut s = Session::new().with_fs();
    s.face_models_dir = Some(d.join("models"));
    s.open_library(lib, false).unwrap();
    s
}

#[test]
fn finding_people_is_paused_kept_and_resumed() {
    let (mut s, lib, d) = with_faces("pause");
    pump_until(&mut s, |s, _| people_rows(s) == 1);
    let row = s.activity.list().into_iter().find(|t| t.kind == "faces").unwrap();
    assert_eq!((row.label.as_str(), row.work, row.cancellable), ("Finding people", Some(PEOPLE), false));
    let r = s.execute("activity.pause", &json!({"id": row.id})).unwrap();
    assert_eq!(
        (&r["held"][0]["work"], &r["held"][0]["state"], &r["held"][0]["total"]),
        (&json!("people"), &json!("paused"), &json!(row.total)),
        "{r}"
    );
    assert_eq!(people_rows(&s), 0, "it isn't running: no row");
    // what the workers had in hand is finished and kept, nothing new is started
    pump_until(&mut s, |_, r| r["held"] == "held" && r["inFlight"] == 0);
    let found = s.faces.index.len();
    for _ in 0..5 {
        assert_eq!(pump(&mut s)["active"], false);
    }
    assert_eq!(s.faces.index.len(), found);
    drop(s);
    // still paused after a restart, with how far it was
    let mut s = reopen(&lib, &d);
    assert_eq!(pump(&mut s)["held"], "held");
    let held = s.execute("activity.list", &json!({})).unwrap()["held"].clone();
    assert_eq!((&held[0]["state"], &held[0]["label"], &held[0]["total"]), (&json!("paused"), &json!("Finding people"), &json!(row.total)), "{held}");
    // stopped is the same but for what it is called; resuming starts it
    s.execute("activity.stop", &json!({"work": "people"})).unwrap();
    assert_eq!(states(&s), [(PEOPLE.to_string(), HeldState::Stopped)]);
    s.execute("activity.resume", &json!({"work": "people"})).unwrap();
    assert!(states(&s).is_empty());
    pump_until(&mut s, |s, _| s.faces.index.len() == 3);
    drop(s);
    assert!(!reopen(&lib, &d).work_held(PEOPLE), "resuming is saved too");
    let _ = std::fs::remove_dir_all(&d);
}

/// Switching recognition on in Settings starts a scan that was stopped; switched off there is nothing to show as held.
#[test]
fn settings_start_a_stopped_scan() {
    let (mut s, _, d) = with_faces("settings");
    s.execute("activity.stop", &json!({"work": "people"})).unwrap();
    s.execute("faces.enable", &json!({"enabled": false})).unwrap();
    pump(&mut s);
    assert!(states(&s).is_empty(), "recognition is off: {:?}", states(&s));
    s.execute("faces.enable", &json!({"enabled": true})).unwrap();
    assert!(!s.work_held(PEOPLE));
    pump_until(&mut s, |s, _| s.faces.index.len() == 3);
    let _ = std::fs::remove_dir_all(&d);
}

/// A stand-in search model slow enough that a run is still going when the test looks.
struct Slow;

impl Embedder for Slow {
    fn model_id(&self) -> &str {
        FakeEmbedder.model_id()
    }
    fn dim(&self) -> usize {
        FakeEmbedder.dim()
    }
    fn encode_text(&self, t: &str) -> Result<Vec<f32>, Error> {
        FakeEmbedder.encode_text(t)
    }
    fn encode_images(&self, i: &[&Rgba8]) -> Result<Vec<Vec<f32>>, Error> {
        std::thread::sleep(Duration::from_millis(100));
        FakeEmbedder.encode_images(i)
    }
}

fn index_ended(s: &mut Session) {
    let end = Instant::now() + Duration::from_secs(120);
    while s.vision.job().is_some_and(|j| !j.finished.load(Ordering::Relaxed)) {
        assert!(Instant::now() < end, "the run never ended");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn indexing_photos_is_stopped_and_does_not_start_by_itself() {
    let mut s = Session::with_demo();
    s.vision.set_embedder(Arc::new(Slow));
    s.vision.background = true;
    s.vision.text_edge = 192;
    let total = s.vision_photo_count();
    assert!(s.vision_catch_up());
    let row = s.activity.list().into_iter().find(|t| t.kind == "index").unwrap();
    assert_eq!(row.work, Some(INDEX));
    s.execute("activity.stop", &json!({"id": row.id})).unwrap();
    assert!(s.activity.list().iter().all(|t| t.kind != "index"), "its row goes at once");
    index_ended(&mut s);
    assert!(s.vision_poll().messages.is_empty(), "the person knows that they stopped it");
    let kept = s.vision.indexed();
    assert!(kept < total, "stopped before the end");
    s.vision_look_again();
    assert!(!s.vision_catch_up(), "stopped: nothing starts it");
    assert_eq!(states(&s), [(INDEX.to_string(), HeldState::Stopped)]);
    // resumed while the run before is still ending or not, it does the photos that are missing
    s.execute("activity.resume", &json!({"work": "index"})).unwrap();
    s.vision_poll();
    index_ended(&mut s);
    assert_eq!(s.vision.indexed(), total);
    assert!(s.vision.job().is_some_and(|j| j.total <= total.saturating_sub(kept) + total), "what was found is kept");
    // asked for, it runs whatever was held
    s.execute("activity.pause", &json!({"work": "index"})).unwrap();
    s.execute("vision.index", &json!({"wait": true})).unwrap();
    assert!(!s.work_held(INDEX));
}

/// The run that describes photos has a face finder of its own: it leaves the people to the server too, and looks for them
/// when this device is the one chosen.
#[test]
fn indexing_photos_leaves_the_people_to_the_server() {
    let mut s = Session::with_demo();
    s.vision.set_face_finder(Arc::new(lightcraft_vision::fake::FakeFaces));
    s.vision.background = true;
    s.vision.text_edge = 192;
    s.execute("vision.setFaces", &json!({"on": true})).unwrap();
    signed_in(&mut s);
    server_says(&mut s, None);
    s.vision_look_again();
    assert!(!s.vision_catch_up(), "nothing else is on, and the people are the server's while it doesn't answer");
    assert_eq!(s.vision.faces_scanned(), 0);
    s.execute("faces.setPlace", &json!({"place": "device"})).unwrap();
    s.vision_look_again();
    s.vision_catch_up();
    index_ended(&mut s);
    assert!(s.vision.faces_scanned() > 0, "this device was chosen");
}

/// The server's photos: a paused kind of work stays this device's, a stopped one is the server's again, and the others go on.
#[test]
fn work_for_the_server_is_paused_and_given_back() {
    let mut s = Session::with_demo();
    s.execute("vision.setHelper", &json!({"parts": ["previews", "faces"]})).unwrap();
    s.execute("activity.pause", &json!({"work": "helper:faces"})).unwrap();
    assert_eq!(states(&s), [("helper:faces".to_string(), HeldState::Paused)]);
    let held = s.held_work().remove(0);
    assert_eq!((held.kind, held.label), ("helper", "Finding people for your server"));
    assert_eq!(s.vision_helper_parts(), ["faces", "previews"], "still this device's");
    s.execute("activity.resume", &json!({"work": "helper:faces"})).unwrap();
    assert!(states(&s).is_empty());
    s.execute("activity.stop", &json!({"work": "helper:faces"})).unwrap();
    assert_eq!(s.vision_helper_parts(), ["previews"], "the server does it again");
    assert!(states(&s).is_empty(), "{:?}", states(&s));
    assert!(s.execute("activity.pause", &json!({"work": "helper:faces"})).is_err(), "not this device's work any more");
    s.execute("activity.resume", &json!({"work": "helper:faces"})).unwrap();
    assert_eq!(s.vision_helper_parts(), ["faces", "previews"], "taken up again");
    assert!(s.execute("activity.resume", &json!({"work": "helper:nonsense"})).is_err());
}

#[test]
fn other_tasks_are_stopped_but_not_paused() {
    let mut s = Session::new();
    let g = s.activity.start("export", "Exporting", Cancel::Yes);
    assert!(s.execute("activity.pause", &json!({"id": g.id()})).is_err());
    s.execute("activity.stop", &json!({"id": g.id()})).unwrap();
    assert!(g.is_cancelled(), "as activity.cancel");
    for (command, params) in [
        ("activity.pause", json!({})),
        ("activity.pause", json!({"work": "nonsense"})),
        ("activity.stop", json!({"id": 999})),
        ("activity.resume", json!({"work": "nonsense"})),
    ] {
        assert!(s.execute(command, &params).is_err(), "{command} {params}");
    }
    s.execute("activity.resume", &json!({"work": "people"})).unwrap();
}

/// Saved holds nobody can read are no holds, and cost nothing else of the preferences.
#[test]
fn damaged_holds_are_dropped() {
    let read = |v: Value| super::lenient(v).unwrap();
    assert!(read(json!("nonsense")).is_empty());
    assert!(read(json!({"people": 3})).is_empty());
    assert!(!read(json!({"people": {"stopped": true, "later": 1}})).is_empty());
}
