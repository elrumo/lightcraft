//! Things in photos: the background pass looks for them, and the filter keeps the photos that show what is asked.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use lightcraft_catalog::PhotoId;
use lightcraft_raster::Rgba8;
use lightcraft_vision::Error;
use lightcraft_vision::objects::{Detection, ObjectEngine};
use serde_json::{Value, json};

use super::objects::class_of;
use crate::Session;

/// Finds in the photos, in the order it is shown them, what it was told (then nothing).
struct Told {
    photos: Mutex<Vec<Vec<(&'static str, f32)>>>,
    seen: AtomicUsize,
}

impl Told {
    fn new(photos: &[&[(&'static str, f32)]]) -> Arc<Told> {
        Arc::new(Told { photos: Mutex::new(photos.iter().rev().map(|p| p.to_vec()).collect()), seen: AtomicUsize::new(0) })
    }
}

impl ObjectEngine for Told {
    fn engine(&self) -> &str {
        "test-told"
    }
    fn objects(&self, img: &Rgba8) -> Result<Vec<Detection>, Error> {
        assert!(img.width.max(img.height) <= 640, "the size the model reads");
        self.seen.fetch_add(1, Ordering::Relaxed);
        let found = self.photos.lock().unwrap().pop().unwrap_or_default();
        Ok(found.iter().map(|(name, score)| Detection { class: class_of(name).unwrap(), score: *score, rect: [0.0, 0.0, 1.0, 1.0] }).collect())
    }
}

fn session(engine: Arc<Told>) -> Session {
    let mut s = Session::with_demo();
    s.vision.set_object_engine(engine);
    s.vision.objects = true;
    s
}

/// The photos the view shows with `objects` as the filter.
fn showing(s: &mut Session, objects: Value) -> Vec<PhotoId> {
    s.execute("library.filter", &json!({"objects": objects})).unwrap();
    let mut ids = s.visible().to_vec();
    ids.sort();
    ids
}

/// A dog, two people with a car behind them, a car that may be one, and nothing; the rest not looked at.
fn four() -> (Session, [PhotoId; 4], Arc<Told>) {
    let told = Told::new(&[&[("dog", 0.9)], &[("person", 0.8), ("person", 0.6), ("car", 0.5)], &[("car", 0.2)], &[]]);
    let mut s = session(told.clone());
    let mut keys = HashMap::new();
    for p in s.catalog.photos() {
        keys.entry(crate::media::content_key(p)).or_insert(p.id);
    }
    let mut ids: Vec<PhotoId> = keys.into_values().collect();
    ids.sort();
    let ids: [PhotoId; 4] = ids[..4].try_into().unwrap();
    let r = s.execute("vision.index", &json!({"ids": ids.map(|i| i.0), "wait": true})).unwrap();
    assert_eq!((told.seen.load(Ordering::Relaxed), r["failed"].as_u64()), (4, Some(0)), "{r}");
    (s, ids, told)
}

#[test]
fn nothing_is_looked_for_until_it_is_turned_on() {
    let told = Told::new(&[]);
    let mut s = session(told.clone());
    s.vision.objects = false;
    let _ = s.vision_index(None, true);
    assert_eq!(told.seen.load(Ordering::Relaxed), 0);
    assert!(showing(&mut s, json!([{"thing": "dog"}])).is_empty(), "nobody knows: none rather than all");
}

#[test]
fn photos_are_kept_by_what_they_show_how_many_and_what_they_dont() {
    let (mut s, [dog, street, maybe, empty], _) = four();
    let all = s.visible().len();
    assert_eq!(showing(&mut s, json!([{"thing": "dog"}])), [dog]);
    assert_eq!(showing(&mut s, json!([{"thing": "Person", "min": 2}])), [street], "any case");
    assert!(showing(&mut s, json!([{"thing": "person", "min": 3}])).is_empty());
    assert!(showing(&mut s, json!([{"thing": "person", "min": 1, "max": 1}])).is_empty(), "exactly one");
    // (a photo that may show a car is in neither; the photos nobody looked at aren't either)
    assert_eq!(showing(&mut s, json!([{"thing": "car"}])), [street]);
    assert_eq!(showing(&mut s, json!([{"thing": "car", "max": 0}])), [dog, empty]);
    assert!(!showing(&mut s, json!([{"thing": "person", "max": 0}])).contains(&street));
    assert!(showing(&mut s, json!([{"thing": "person", "max": 0}])).contains(&maybe));
    // every rule must hold, and the rest of the filter too
    assert_eq!(showing(&mut s, json!([{"thing": "person"}, {"thing": "car"}])), [street]);
    assert!(showing(&mut s, json!([{"thing": "person"}, {"thing": "car", "max": 0}])).is_empty());
    assert_eq!(showing(&mut s, json!([{"thing": "car", "max": 0}])).len(), 2);
    s.execute("photo.rate", &json!({"ids": [dog.0], "rating": 5})).unwrap();
    s.execute("photo.rate", &json!({"ids": [empty.0], "rating": 1})).unwrap();
    s.execute("library.filter", &json!({"rating": 5, "ratingOp": "exactly"})).unwrap();
    assert_eq!(s.visible(), [dog]);
    s.execute("library.clearFilter", &json!({})).unwrap();
    assert_eq!(s.visible().len(), all);
}

#[test]
fn the_filters_chips_say_and_clear_one_rule_each() {
    let (mut s, [dog, ..], _) = four();
    showing(&mut s, json!([{"thing": "dog"}, {"thing": "person", "min": 2}, {"thing": "car", "max": 0}]));
    assert!(s.visible().is_empty());
    let chips = crate::filter_chips(&s.filter, &s.catalog);
    let labels: Vec<&str> = chips.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels, ["Shows: dog", "Shows: 2+ person", "Without: car"]);
    s.execute("library.filter", &chips[1].clear).unwrap();
    assert_eq!(s.visible(), [dog], "the two people are no longer asked for");
}

#[test]
fn a_rule_that_cant_be_answered_is_refused_and_changes_nothing() {
    let (mut s, [dog, ..], _) = four();
    let all = s.visible().len() as u64;
    showing(&mut s, json!([{"thing": "dog"}]));
    for (objects, why) in [
        (json!([{"thing": "unicorn"}]), "unicorn"),
        (json!([{"thing": "dog", "min": 3, "max": 2}]), "at least 3"),
        (json!([{"thing": "dog", "atLeast": 2}]), "atLeast"),
        (json!([{"thing": "dog", "min": -1}]), ""),
        (json!([{"thing": "dog", "min": 1000}]), ""),
        (json!("dog"), ""),
    ] {
        let e = s.execute("library.filter", &json!({"objects": objects})).unwrap_err().to_string();
        assert!(e.contains(why), "{objects}: {e}");
    }
    assert_eq!(s.visible(), [dog]);
    assert_eq!(s.execute("library.filter", &json!({"objects": null})).unwrap()["count"].as_u64(), Some(all), "null clears it");
}

#[test]
fn what_the_library_shows_is_counted_by_photos_and_not_for_hidden_ones() {
    let (mut s, [dog, street, ..], _) = four();
    let r = s.execute("vision.objects", &json!({})).unwrap();
    assert_eq!(r["looked"].as_u64(), Some(4), "{r}");
    let things: Vec<(&str, u64, u64)> = r["things"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["name"].as_str().unwrap(), t["photos"].as_u64().unwrap(), t["most"].as_u64().unwrap()))
        .collect();
    assert_eq!(things, [("car", 1, 1), ("dog", 1, 1), ("person", 1, 2)], "only what it is sure of");
    assert_eq!(r["kinds"].as_array().unwrap().len(), 80);
    assert_eq!((r["model"]["enabled"].as_bool(), r["model"]["installed"].as_bool()), (Some(true), Some(true)), "{r}");
    s.execute("library.select", &json!({"ids": [dog.0]})).unwrap();
    s.execute("photo.hide", &json!({"ids": [dog.0]})).unwrap();
    let r = s.execute("vision.objects", &json!({})).unwrap();
    assert!(r["things"].as_array().unwrap().iter().all(|t| t["name"] != "dog"), "{r}");
    assert!(showing(&mut s, json!([{"thing": "dog"}])).is_empty());
    assert_eq!(showing(&mut s, json!([{"thing": "person"}])), [street]);
}

#[test]
fn new_findings_reach_an_open_view_and_a_photo_is_looked_at_once() {
    let (mut s, [dog, street, maybe, empty], told) = four();
    assert_eq!(showing(&mut s, json!([{"thing": "dog"}])), [dog]);
    // one more photo, the others with it (all of the demo library would take a minute to render here)
    let known: Vec<_> = [dog, street, maybe, empty].iter().filter_map(|id| s.catalog.photo(*id)).map(|p| crate::media::content_key(&p)).collect();
    let more = s.catalog.photos().find(|p| !known.contains(&crate::media::content_key(p))).map(|p| p.id).unwrap();
    let ids = json!({"ids": [dog.0, street.0, maybe.0, empty.0, more.0], "wait": true});
    told.photos.lock().unwrap().push(vec![("dog", 0.7)]);
    s.execute("vision.index", &ids).unwrap();
    assert!(s.visible().contains(&dog) && s.visible().contains(&more), "the view follows what was found meanwhile");
    let seen = told.seen.load(Ordering::Relaxed);
    assert_eq!(seen, 5, "only the new one was looked at");
    s.execute("vision.index", &ids).unwrap();
    assert_eq!(told.seen.load(Ordering::Relaxed), seen);
    // forgotten: looked at again
    let e = s.execute("vision.reprocess", &json!({"part": "objects", "scope": "server"})).unwrap_err().to_string();
    assert!(e.contains("doesn't look for things"), "{e}");
    s.execute("vision.reprocess", &json!({"part": "objects", "scope": "device"})).unwrap();
    for _ in 0..3000 {
        if told.seen.load(Ordering::Relaxed) > seen || s.vision.job.as_ref().is_none_or(|j| j.finished.load(Ordering::Relaxed)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(told.seen.load(Ordering::Relaxed) > seen);
    s.execute("vision.indexCancel", &json!({})).unwrap();
    assert!(s.visible().is_empty(), "no dog was found this time");
}

/// Everything that lists photos by a filter goes by what they show too, not only the grid.
#[test]
fn a_query_an_album_and_a_saved_filter_go_by_what_photos_show() {
    let (mut s, [dog, street, _, empty], _) = four();
    let r = s.execute("catalog.query", &json!({"filter": {"objects": [{"thing": "person"}]}})).unwrap();
    let ids: Vec<u64> = r["photos"].as_array().unwrap().iter().filter_map(|p| p["id"].as_u64()).collect();
    assert_eq!(ids, [street.0], "{r}");
    assert!(s.execute("catalog.query", &json!({"filter": {"objects": [{"thing": "unicorn"}]}})).is_err());
    // the photos asked for and the ones it shows narrow each other, and keep the best match first
    s.execute("library.filter", &json!({"only": [empty.0, street.0, dog.0], "objects": [{"thing": "car", "max": 0}]})).unwrap();
    assert!(!s.visible().contains(&street) && s.visible().len() == 2);
    assert!(s.filter_matches(dog) && !s.filter_matches(street));
    s.execute("library.filter", &json!({"only": [street.0]})).unwrap();
    assert!(s.visible().is_empty(), "none of them, not all of them");
    s.execute("library.clearFilter", &json!({})).unwrap();
    // an album
    let a = s.execute("album.create", &json!({"name": "Walk", "ids": [dog.0, empty.0]})).unwrap()["id"].clone();
    s.execute("library.source", &json!({"kind": "album", "id": a})).unwrap();
    assert_eq!(showing(&mut s, json!([{"thing": "dog"}])), [dog]);
    assert!(showing(&mut s, json!([{"thing": "person"}])).is_empty());
    s.execute("library.source", &json!({"kind": "all"})).unwrap();
    // a smart album can't ask it (its rules are answered where nobody knows what photos show); a filter preset can
    showing(&mut s, json!([{"thing": "dog"}]));
    let e = s.execute("album.createSmart", &json!({"name": "Dogs"})).unwrap_err().to_string();
    assert!(e.contains("what photos show"), "{e}");
    s.execute("library.clearFilter", &json!({})).unwrap();
    let smart = s.execute("album.createSmart", &json!({"name": "All"})).unwrap()["id"].clone();
    showing(&mut s, json!([{"thing": "dog"}]));
    for rules in [json!({"id": smart, "fromView": true}), json!({"id": smart, "rules": {"objects": [{"thing": "dog"}]}})] {
        let e = s.execute("album.setRules", &rules).unwrap_err().to_string();
        assert!(e.contains("what photos show"), "{e}");
    }
    s.execute("filter.savePreset", &json!({"name": "Dogs"})).unwrap();
    s.execute("library.clearFilter", &json!({})).unwrap();
    s.execute("filter.applyPreset", &json!({"name": "Dogs"})).unwrap();
    assert_eq!(s.visible(), [dog]);
}

#[test]
fn what_was_found_is_kept_with_the_library_and_works_with_the_model_gone() {
    /// Sees a boat everywhere.
    struct Boats;
    impl ObjectEngine for Boats {
        fn engine(&self) -> &str {
            lightcraft_vision::objects::ENGINE
        }
        fn objects(&self, _: &Rgba8) -> Result<Vec<Detection>, Error> {
            Ok(vec![Detection { class: class_of("boat").unwrap(), score: 0.9, rect: [0.0, 0.0, 1.0, 1.0] }])
        }
    }
    let dir = std::env::temp_dir().join(format!("lc-objects-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let file = dir.join("search").join(format!("objects-{}.bin", lightcraft_vision::objects::ENGINE));
    let mut s = Session::new().with_fs();
    s.open_library(&dir, true).unwrap();
    let all = s.visible().len();
    assert!(showing(&mut s, json!([{"thing": "boat"}])).is_empty());
    assert!(!file.exists(), "asking makes no file");
    s.vision.set_object_engine(Arc::new(Boats));
    s.execute("vision.setObjects", &json!({"on": true})).unwrap();
    s.execute("vision.index", &json!({"wait": true})).unwrap();
    assert_eq!(showing(&mut s, json!([{"thing": "boat"}])).len(), all);
    assert!(file.is_file());
    drop(s);

    let mut s = Session::new().with_fs();
    s.open_library(&dir, true).unwrap();
    assert!(s.vision.objects, "the choice is saved with the library");
    assert!(!s.vision.objects_installed());
    assert_eq!(showing(&mut s, json!([{"thing": "boat"}])).len(), all);
    // another library knows nothing of it
    s.open_library(dir.join("other"), true).unwrap();
    assert!(showing(&mut s, json!([{"thing": "boat"}])).is_empty());
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}
