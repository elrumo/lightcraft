//! Film rolls through `Session::execute` (`roll.*`), the library's `rolls.json` and the shared document `rolls`.

use std::path::{Path, PathBuf};

use lightcraft_catalog::{Op, Photo, PhotoId, Source};
use serde_json::{Value, json};

use crate::Session;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lc-rolls-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn open(dir: &Path) -> Session {
    let mut s = Session::new().with_fs();
    s.open_library(dir, false).unwrap();
    s
}

/// A scan with content hash `n`, as a phone made it.
fn scan(s: &mut Session, n: u64) -> PhotoId {
    let id = s.catalog.alloc_photo_id();
    let mut p = Photo::new(id, Source::Demo { scene: 0 }, &format!("scan{n}.heic"), "HEIF", 10, 10, "2026-12-09");
    p.captured = Some(format!("2026-12-09T10:00:{n:02}"));
    p.content_hash = Some(format!("{n:032x}"));
    p.meta.camera = "Apple iPhone 17 Pro".into();
    p.meta.edit_details(|d| {
        d.make = "Apple".into();
        d.serial_number = "X1".into();
        d.flash = Some(false);
    });
    p.meta.lens = "iPhone 17 Pro back camera".into();
    p.meta.iso = Some(50);
    s.apply_system(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    id
}

fn run(s: &mut Session, id: &str, p: Value) -> Value {
    s.execute(id, &p).unwrap_or_else(|e| panic!("{id}: {e}"))
}

fn err(s: &mut Session, id: &str, p: Value) -> String {
    s.execute(id, &p).unwrap_err().to_string()
}

#[test]
fn a_roll_is_loaded_shot_and_followed_through_its_life() {
    let root = temp_dir("life");
    let mut s = open(&root);
    let r =
        run(&mut s, "roll.create", json!({"stock": "Portra 400", "iso": 400, "shotAt": 800, "camera": "Nikon FM2", "lenses": ["50mm f/1.8", " "]}));
    let id = r["id"].as_str().unwrap().to_string();
    assert!(id.starts_with('r'));
    assert_eq!(
        (r["name"].as_str(), r["status"].as_str(), r["frames"].as_u64(), r["format"].as_str()),
        (Some("Portra 400"), Some("loaded"), Some(36), Some("35mm"))
    );
    assert_eq!(r["lenses"], json!(["50mm f/1.8"]));
    assert_eq!((r["logged"].as_u64(), r["scanned"].as_u64(), r["album"].clone()), (Some(0), Some(0), Value::Null));
    // a box speed alone is also the speed it is shot at
    let other = run(&mut s, "roll.create", json!({"stock": "HP5", "iso": 400, "format": "120", "frames": 12}));
    assert_eq!(other["shotAt"], json!(400));

    frames_are_logged(&mut s, &id);
    its_life(&mut s, &id);

    // the list: the latest loaded first, without the frames
    let list = run(&mut s, "roll.list", json!({}));
    let rows = list["rolls"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.get("framesLog").is_none()));
    let row = rows.iter().find(|r| r["id"] == json!(id)).unwrap();
    for k in ["id", "name", "stock", "iso", "shotAt", "format", "camera", "status", "frames", "logged", "scanned"] {
        assert!(row.get(k).is_some(), "the contract's {k}");
    }
    assert_eq!(row["logged"], json!(2));

    // kept in the library: open it again
    drop(s);
    let mut s = open(&root);
    assert_eq!(run(&mut s, "roll.get", json!({"roll": id}))["framesLog"].as_array().unwrap().len(), 2);
    assert_eq!(run(&mut s, "roll.delete", json!({"roll": other["id"]})), json!({"removed": true}));
    assert_eq!(run(&mut s, "roll.list", json!({}))["rolls"].as_array().unwrap().len(), 1);
}

/// (a part of the test above, kept apart for clippy's complexity limit)
fn frames_are_logged(s: &mut Session, id: &str) {
    // frames: a time with its zone, then carried settings, then one with nothing
    let f1 = run(
        s,
        "roll.frame.add",
        json!({"roll": id, "aperture": 8, "shutter": 0.004, "lens": "50mm f/1.8", "focal": 50, "lat": 46.0, "lon": 7.5, "time": "2026-12-08T14:05:00+01:00", "note": "Lake"}),
    );
    assert_eq!(f1, json!({"frame": 1, "logged": 1}));
    let f2 = run(s, "roll.frame.add", json!({"roll": id, "carry": true, "shutter": 0.008}));
    assert_eq!(f2["frame"], json!(2));
    run(s, "roll.frame.add", json!({"roll": id}));
    let g = run(s, "roll.get", json!({"roll": id}));
    let log = g["framesLog"].as_array().unwrap();
    assert_eq!(log.len(), 3);
    assert_eq!((log[0]["tz"].as_i64(), log[0]["tMs"].as_i64()), (Some(60), Some(1_796_735_100_000)));
    assert_eq!((log[1]["aperture"].as_f64(), log[1]["shutter"].as_f64(), log[1]["lens"].as_str()), (Some(8.0), Some(0.008), Some("50mm f/1.8")));
    assert!(log[1].get("lat").is_none() && log[1].get("note").is_none(), "a place and a note are not carried");
    assert!(log[2].get("aperture").is_none(), "nothing carried without carry");
    // the last frame was a mistake: the next one takes its number again; another keeps its own
    run(s, "roll.frame.delete", json!({"roll": id, "frame": 3}));
    run(s, "roll.frame.delete", json!({"roll": id, "frame": 1}));
    assert_eq!(run(s, "roll.frame.add", json!({"roll": id}))["frame"], json!(3));
    let upd = run(s, "roll.frame.update", json!({"roll": id, "frame": 2, "note": "Dog", "aperture": null}));
    assert_eq!((upd["frame"]["note"].as_str(), upd["frame"].get("aperture")), (Some("Dog"), None));
    assert!(err(s, "roll.frame.update", json!({"roll": id, "frame": 9})).contains("no frame 9"));
    assert!(err(s, "roll.frame.add", json!({"roll": id, "aperture": 0})).contains("aperture"));
    assert!(err(s, "roll.frame.add", json!({"roll": id, "lat": 1.0})).contains("together"));
    assert!(err(s, "roll.frame.add", json!({"roll": id, "time": "yesterday"})).contains("RFC 3339"));
    assert!(err(s, "roll.frame.add", json!({"roll": "rNope"})).contains("no such roll"));
}

/// (a part of the test above)
fn its_life(s: &mut Session, id: &str) {
    // its life: finished, developing (with notes), back to finished forgets developing
    let r = run(s, "roll.update", json!({"roll": id, "status": "finished"}));
    assert!(r["finishedMs"].as_i64().is_some());
    let r = run(s, "roll.update", json!({"roll": id, "status": "developing", "dev": {"developer": "HC-110", "minutes": 7.5, "tempC": 20}}));
    assert_eq!((r["status"].as_str(), r["dev"]["developer"].as_str()), (Some("developing"), Some("HC-110")));
    let r = run(s, "roll.update", json!({"roll": id, "status": "finished"}));
    assert!(r.get("developingMs").is_none() && r["finishedMs"].as_i64().is_some());
    // straight to developed (a lab): the developing step it skipped takes the same moment (HB-801)
    let r = run(s, "roll.update", json!({"roll": id, "status": "developed"}));
    assert_eq!((r["status"].as_str(), r["developingMs"].as_i64()), (Some("developed"), r["developedMs"].as_i64()));
    assert!(r["developedMs"].as_i64().is_some());
    let r = run(s, "roll.update", json!({"roll": id, "status": "finished"}));
    assert!(r.get("developingMs").is_none() && r.get("developedMs").is_none());
    assert!(err(s, "roll.update", json!({"roll": id, "status": "lost"})).contains("status"));
    assert!(err(s, "roll.update", json!({"roll": id, "name": " "})).contains("empty"));
    assert!(err(s, "roll.update", json!({"roll": id, "iso": 0})).contains("film speed"));
    assert!(err(s, "roll.update", json!({"roll": id, "dev": {"minutes": [1]}})).contains("dev"));
}

#[test]
fn scans_join_the_rolls_album_and_take_its_notes_in_one_undo_step() {
    let root = temp_dir("apply");
    let mut s = open(&root);
    let scans: Vec<PhotoId> = (1..=4).map(|n| scan(&mut s, n)).collect();
    let r = run(
        &mut s,
        "roll.create",
        json!({"name": "Alps", "stock": "Portra 400", "iso": 400, "shotAt": 800, "camera": "Nikon FM2", "lenses": ["Nikkor 50mm f/1.8"]}),
    );
    let id = r["id"].as_str().unwrap().to_string();
    // frames 1..3; the first scan is a blank frame, so the frames start at the second scan
    run(
        &mut s,
        "roll.frame.add",
        json!({"roll": id, "aperture": 8, "shutter": 0.004, "focal": 50, "lat": 46.0, "lon": 7.5, "time": "2026-12-08T14:05:00+01:00", "note": "Lake"}),
    );
    run(
        &mut s,
        "roll.frame.add",
        json!({"roll": id, "aperture": 2.8, "shutter": 0.5, "lens": "Nikkor 28mm f/2.8", "iso": 1600, "time": "2026-12-08T15:00:00+01:00"}),
    );
    run(&mut s, "roll.frame.add", json!({"roll": id, "time": "2026-12-08T16:00:00Z"}));

    let ids: Vec<u64> = scans.iter().map(|p| p.0).collect();
    let a = run(&mut s, "roll.addPhotos", json!({"roll": id, "ids": &ids[..2]}));
    let album = a["album"].as_u64().unwrap();
    assert_eq!((a["added"].as_u64(), a["roll"]["status"].as_str(), a["roll"]["scanned"].as_u64()), (Some(2), Some("scanned"), Some(2)));
    let al = s.catalog.album(lightcraft_catalog::AlbumId(album)).unwrap().clone();
    let folder = s.catalog.album(al.parent.unwrap()).unwrap();
    assert_eq!((al.name.as_str(), folder.name.as_str(), folder.folder), ("Alps", "Film rolls", true));
    // the rest join the same album; a second roll's album goes in the same folder
    let a = run(&mut s, "roll.addPhotos", json!({"roll": id, "ids": &ids[1..]}));
    assert_eq!((a["added"].as_u64(), a["album"].as_u64()), (Some(2), Some(album)));
    let r2 = run(&mut s, "roll.create", json!({"stock": "HP5"}));
    let a2 = run(&mut s, "roll.addPhotos", json!({"roll": r2["id"], "ids": [ids[0]]}));
    assert_eq!(s.catalog.album(lightcraft_catalog::AlbumId(a2["album"].as_u64().unwrap())).unwrap().parent, al.parent);
    assert!(err(&mut s, "roll.addPhotos", json!({"roll": id, "ids": [999]})).contains("no photos"));

    // the match, slid by one frame
    let m = run(&mut s, "roll.match", json!({"roll": id}));
    assert_eq!(m["rows"][0], json!({"photo": ids[0], "frame": 1}));
    let m = run(&mut s, "roll.match", json!({"roll": id, "offset": -1}));
    let frames: Vec<Value> = m["rows"].as_array().unwrap().iter().map(|r| r["frame"].clone()).collect();
    assert_eq!(frames, vec![Value::Null, json!(1), json!(2), json!(3)]);
    assert_eq!(m["unmatchedFrames"], json!([]));

    let before: Vec<Photo> = scans.iter().map(|p| Photo::clone(s.catalog.photo(*p).unwrap())).collect();
    let out = run(&mut s, "roll.apply", json!({"roll": id, "offset": -1}));
    assert_eq!((out["changed"].as_u64(), out["matched"].as_u64()), (Some(4), Some(3)));
    let p = |s: &Session, i: usize| s.catalog.photo(scans[i]).unwrap().clone();
    // the blank frame: only the roll's own (camera, lens, speed, stock)
    let blank = p(&s, 0);
    assert_eq!((blank.meta.camera.as_str(), blank.meta.lens.as_str(), blank.meta.iso), ("Nikon FM2", "Nikkor 50mm f/1.8", Some(800)));
    assert_eq!(blank.captured, before[0].captured, "no frame, no time");
    assert_eq!((blank.meta.film_stock(), blank.meta.keywords.len()), ("Portra 400", 0), "the stock is the film stock field, not a keyword");
    // frame 1
    let one = p(&s, 1);
    assert_eq!(one.captured.as_deref(), Some("2026-12-08T14:05:00+01:00"));
    assert_eq!(
        (one.meta.aperture, one.meta.focal_mm, one.meta.shutter.as_str(), one.meta.shutter_seconds()),
        (Some(8.0), Some(50.0), "1/250", Some(0.004))
    );
    assert_eq!((one.meta.gps, one.meta.caption.as_str()), (Some((46.0, 7.5)), "Lake"));
    assert_eq!(
        (one.meta.details().make.as_str(), one.meta.details().serial_number.as_str(), one.meta.details().flash),
        ("Nikon", "", None),
        "the phone's details are gone"
    );
    assert_eq!(crate::trips::capture_ms(&one), Some(1_796_735_100_000));
    // frame 2: its own lens and speed
    let two = p(&s, 2);
    assert_eq!((two.meta.lens.as_str(), two.meta.iso, two.meta.shutter.as_str(), two.meta.gps), ("Nikkor 28mm f/2.8", Some(1600), "1/2", None));
    assert_eq!(p(&s, 3).captured.as_deref(), Some("2026-12-08T16:00:00+00:00"));
    assert!(run(&mut s, "roll.get", json!({"roll": id}))["appliedMs"].as_i64().is_some());

    // one undo step brings every scan back
    run(&mut s, "edit.undo", json!({}));
    for (i, b) in before.iter().enumerate() {
        let now = p(&s, i);
        assert_eq!((&now.meta, &now.captured), (&b.meta, &b.captured), "scan {i}");
    }
}

#[test]
fn photo_set_meta_edits_the_camera_fields() {
    let root = temp_dir("meta");
    let mut s = open(&root);
    let id = scan(&mut s, 1);
    s.selection = crate::Selection::single(id); // Edit Info wants a selection, whatever `ids` names
    run(
        &mut s,
        "photo.setMeta",
        json!({"ids": [id.0], "camera": "Leica M6", "lens": "Summicron 35", "aperture": 2.0, "shutter": 0.125, "iso": 400, "focal": 35}),
    );
    let m = s.catalog.photo(id).unwrap().meta.clone();
    assert_eq!(
        (m.camera.as_str(), m.details().make.as_str(), m.lens.as_str(), m.aperture, m.shutter.as_str(), m.iso, m.focal_mm),
        ("Leica M6", "Leica", "Summicron 35", Some(2.0), "1/8", Some(400), Some(35.0))
    );
    run(&mut s, "photo.setMeta", json!({"ids": [id.0], "aperture": null, "shutter": null, "iso": null}));
    let m = s.catalog.photo(id).unwrap().meta.clone();
    assert_eq!((m.aperture, m.shutter.as_str(), m.shutter_seconds(), m.iso, m.camera.as_str()), (None, "", None, None, "Leica M6"));
    assert!(err(&mut s, "photo.setMeta", json!({"ids": [id.0], "iso": -5})).contains("film speed"));
}

#[test]
fn rolls_from_elsewhere_are_taken_item_by_item() {
    let root = temp_dir("sync");
    let mut s = open(&root);
    let good = json!({"id": "rFromPhone", "name": "Phone roll", "createdMs": 5, "stock": "Gold 200", "iso": 200,
                      "framesLog": [{"n": 1, "tMs": 7}]});
    s.set_doc_items("rolls", &[good.clone(), json!({"id": "x"}), json!({"id": "rBad", "name": "B", "createdMs": 1, "iso": "200"})]).unwrap();
    assert_eq!(s.doc_items("rolls"), vec![good]);
    let r = run(&mut s, "roll.get", json!({"roll": "rFromPhone"}));
    assert_eq!((r["logged"].as_u64(), r["status"].as_str()), (Some(1), Some("loaded")));
    // a newer version's roll is listed, not changed
    s.set_doc_items("rolls", &[json!({"id": "rNew", "fmt": 9, "name": "Later"})]).unwrap();
    assert_eq!(run(&mut s, "roll.list", json!({}))["rolls"][0]["unreadable"], json!(true));
    assert!(err(&mut s, "roll.frame.add", json!({"roll": "rNew"})).contains("newer version"));
    // kept in its own file
    drop(s);
    let s = open(&root);
    assert_eq!(s.doc_items("rolls").len(), 1);
}
