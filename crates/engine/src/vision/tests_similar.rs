//! Find Similar from the description vectors, with the deterministic stand-in model (a photo's vector is its average
//! colour): which photos it finds, when it reads the photos instead, and what it leaves alone.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use lightcraft_catalog::{Op, Photo, PhotoId, Source};
use lightcraft_raster::Rgb32f;
use lightcraft_vision::fake::FakeEmbedder;
use serde_json::{Value, json};

use crate::Session;

const C: &str = "library.findSimilar";

/// Photos `/p/<name>.jpg` of one colour each, by the first letter of their name (reddish, orange, green, blue), and how
/// many times one was read. The model is in place; nothing is described yet.
fn colours(names: &[&str]) -> (Session, Arc<AtomicUsize>) {
    let mut s = Session::new();
    s.vision.set_embedder(Arc::new(FakeEmbedder));
    for (i, name) in names.iter().enumerate() {
        let source = Source::File { path: format!("/p/{name}.jpg") };
        let p = Photo::new(PhotoId(i as u64 + 1), source, &format!("{name}.jpg"), "JPEG", 64, 64, &format!("2026-01-{:02}T00:00:00", i + 1));
        s.catalog.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    }
    let reads = Arc::new(AtomicUsize::new(0));
    let seen = reads.clone();
    s.media.file_loader = Some(Arc::new(move |path: &str, _, _| {
        seen.fetch_add(1, Ordering::SeqCst);
        let colour = match path.as_bytes().get(3) {
            Some(b'r') => [0.8f32, 0.05, 0.05],
            Some(b'o') => [0.8, 0.15, 0.05],
            Some(b'g') => [0.05, 0.6, 0.05],
            _ => [0.05, 0.05, 0.8],
        };
        // (brighter to the right, so that their looks are alike too)
        Ok((Rgb32f::from_fn(64, 64, |x, _| colour.map(|c| c * (0.5 + x as f32 / 128.0))), Default::default()))
    }));
    (s, reads)
}

fn describe(s: &mut Session, ids: Option<&[u64]>) {
    let p = ids.map_or_else(|| json!({"wait": true}), |ids| json!({"wait": true, "ids": ids}));
    s.execute("vision.index", &p).unwrap();
}

fn ids(r: &Value) -> Vec<u64> {
    r["photos"].as_array().unwrap().iter().map(|h| h["id"].as_u64().unwrap()).collect()
}

fn shown(s: &mut Session) -> Vec<u64> {
    s.visible_cloned().iter().map(|i| i.0).collect()
}

#[test]
fn a_described_library_is_compared_by_what_it_shows_and_no_photo_is_read() {
    let (mut s, reads) = colours(&["blue", "orange", "red", "green", "red2"]);
    describe(&mut s, None);
    let described = reads.load(Ordering::SeqCst);
    let r = s.execute(C, &json!({"id": 3})).unwrap();
    assert_eq!((r["by"].as_str(), r["source"].as_str()), (Some("content"), Some("local")), "{r}");
    assert_eq!((r["compared"].as_u64(), r["libraryPhotos"].as_u64()), (Some(5), Some(5)), "{r}");
    assert_eq!(ids(&r), [3, 5, 2], "itself, the other red one, the orange one, and not the blue or the green one: {r}");
    assert_eq!(reads.load(Ordering::SeqCst), described, "nothing is read");
    assert!(s.signatures.is_empty());
    // the view shows them in that order, whatever its sort, and goes on doing so when it is narrowed
    assert_eq!(shown(&mut s), [3, 5, 2]);
    s.execute("photo.rate", &json!({"ids": [2, 3], "rating": 4})).unwrap();
    s.execute("library.filter", &json!({"rating": 3})).unwrap();
    assert_eq!(shown(&mut s), [3, 2]);
    // another set of photos is not a ranking
    s.execute("library.filter", &json!({"rating": 0, "only": [5, 2, 3]})).unwrap();
    let plain = shown(&mut s);
    s.execute("library.clearFilter", &json!({})).unwrap();
    let all = shown(&mut s);
    assert_eq!(plain, all.iter().copied().filter(|i| [2, 3, 5].contains(i)).collect::<Vec<_>>(), "in the view's own order");
}

#[test]
fn how_alike_and_how_many_are_the_callers_to_say() {
    let (mut s, _) = colours(&["red", "red2", "orange", "green", "blue"]);
    describe(&mut s, None);
    assert_eq!(ids(&s.execute(C, &json!({"id": 1, "similarity": 0.999})).unwrap()), [1, 2]);
    assert_eq!(ids(&s.execute(C, &json!({"id": 1, "similarity": -1.0})).unwrap()).len(), 5);
    assert_eq!(ids(&s.execute(C, &json!({"id": 2, "similarity": -1.0, "limit": 2})).unwrap()), [2, 1], "itself leads, also among equals");
    // the view left alone
    s.execute("library.clearFilter", &json!({})).unwrap();
    s.execute(C, &json!({"id": 1, "filter": false})).unwrap();
    assert_eq!(s.filter, Default::default());
    assert!(s.execute(C, &json!({"id": 1, "by": "smell"})).is_err());
}

#[test]
fn a_library_that_is_not_described_is_compared_by_its_looks() {
    let (mut s, reads) = colours(&["red", "green", "blue", "orange", "red2"]);
    let r = s.execute(C, &json!({"id": 1})).unwrap();
    assert_eq!((r["by"].as_str(), r["compared"].as_u64(), r.get("source")), (Some("looks"), Some(5), None), "{r}");
    assert_eq!(reads.load(Ordering::SeqCst), 5);
    // what they show can't be compared: said, not guessed
    let e = s.execute(C, &json!({"id": 1, "by": "content"})).unwrap_err().to_string();
    assert!(e.contains("described"), "{e}");

    // two of five described, the searched one among them: most of the library would be left out, unless asked for
    describe(&mut s, Some(&[1, 5]));
    assert_eq!(s.execute(C, &json!({"id": 1})).unwrap()["by"], "looks");
    let r = s.execute(C, &json!({"id": 1, "by": "content"})).unwrap();
    assert_eq!((ids(&r), r["compared"].as_u64(), r["libraryPhotos"].as_u64()), (vec![1, 5], Some(2), Some(5)), "{r}");
    // three of five: by what they show; a photo that isn't described yet still by its looks
    describe(&mut s, Some(&[3]));
    assert_eq!(s.execute(C, &json!({"id": 1})).unwrap()["by"], "content");
    assert_eq!(s.execute(C, &json!({"id": 2})).unwrap()["by"], "looks");
    assert_eq!(s.execute(C, &json!({"id": 1, "by": "looks"})).unwrap()["by"], "looks");
}

/// The view showed the best matches of a description, and another one is on its way: the photos like this one
/// replace them, under their own name.
#[test]
fn it_takes_the_place_of_a_description_search() {
    let (mut s, _) = colours(&["red", "green", "blue", "red2"]);
    describe(&mut s, None);
    s.execute("library.search", &json!({"q": "blue", "wait": true})).unwrap();
    s.vision.background = true;
    s.execute("library.search", &json!({"q": "green"})).unwrap();
    s.execute(C, &json!({"id": 1})).unwrap();
    for _ in 0..200 {
        s.vision_poll();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(s.filter.semantic, None);
    assert_eq!(shown(&mut s), [1, 4]);
}

#[test]
fn a_hidden_photo_is_found_only_while_hidden_photos_show() {
    let (mut s, _) = colours(&["red", "red2", "green"]);
    describe(&mut s, None);
    s.execute("library.select", &json!({"ids": [2]})).unwrap();
    s.execute("photo.hide", &json!({"ids": [2]})).unwrap();
    for by in ["content", "looks"] {
        let r = s.execute(C, &json!({"id": 1, "by": by, "similarity": 0.9})).unwrap();
        assert!(!ids(&r).contains(&2), "{by}: {r}");
    }
}

#[test]
fn everywhere_looks_past_the_view_and_leaves_it_when_there_is_nothing_else() {
    let (mut s, _) = colours(&["red", "red2", "green"]);
    describe(&mut s, None);
    s.execute("photo.rate", &json!({"ids": [1, 3], "rating": 5})).unwrap();
    s.execute("library.source", &json!({"kind": "recentlyAdded"})).unwrap();
    s.execute("library.filter", &json!({"rating": 5})).unwrap();
    let r = s.execute(C, &json!({"id": 3, "everywhere": true, "similarity": 0.99})).unwrap();
    assert_eq!(ids(&r), [3], "nothing else is like it");
    assert_eq!((s.source, s.filter.rating, s.filter.only.len()), (crate::LibrarySource::RecentlyAdded, 5, 0), "the view stays");
    s.execute(C, &json!({"id": 1, "everywhere": true})).unwrap();
    assert_eq!((s.source, s.filter.rating), (crate::LibrarySource::All, 0));
    assert_eq!(shown(&mut s), [1, 2], "one of them has no stars");
}
