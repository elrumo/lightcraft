//! A library whose photos live in the system photo library (`library.preferences {photoLibrary}`): what is added here
//! goes there, what is said on one side is said on the other, and only edits are kept here.

use std::path::{Path, PathBuf};

use lightcraft_catalog::{ColorLabel, Flag, OriginKind, PhotoId, Source};
use serde_json::{Value, json};

use crate::Session;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lc-photo-home-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn png(p: &Path, seed: u8) {
    let img = lightcraft_raster::Rgba8::from_fn(16, 12, |x, y| [(x * 9) as u8, (y * 11) as u8, seed, 255]);
    let b =
        crate::export::encode_image(&img, &crate::export::ExportOptions { format: crate::export::ExportFormat::Png, ..Default::default() }).unwrap();
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, b).unwrap();
}

fn reopened(root: &Path) -> Session {
    let mut s = Session::new().with_fs();
    s.open_library(root.join("lib"), false).unwrap();
    s.set_photo_library_staging(Some(root.join("staging")));
    s
}

/// A library in `root/lib` whose photos live in the photo library.
fn session(root: &Path) -> Session {
    let mut s = reopened(root);
    run(&mut s, "library.preferences", json!({"photoLibrary": true}));
    s
}

fn run(s: &mut Session, command: &str, params: Value) -> Value {
    s.execute(command, &params).unwrap_or_else(|e| panic!("{command}: {e}"))
}

/// The app fetched an asset's original into the staging folder and opens it, with what the photo library says of it.
fn open(s: &mut Session, root: &Path, asset: &str, seed: u8, details: Value) -> PhotoId {
    let p = root.join("staging").join(format!("{seed}")).join("IMG.png");
    png(&p, seed);
    let r = run(s, "photoLibrary.open", json!({"asset": asset, "path": p.to_string_lossy(), "details": details}));
    PhotoId(r["id"].as_u64().unwrap())
}

/// A file the person adds to the library.
fn import(s: &mut Session, root: &Path, seed: u8) -> Value {
    let p = root.join("card").join(format!("IMG_{seed}.png"));
    png(&p, seed);
    run(s, "library.import", json!({"paths": [p.to_string_lossy()], "mode": "copy"}))
}

fn only_photo(s: &Session) -> PhotoId {
    assert_eq!(s.catalog.photos().count(), 1);
    s.catalog.photos().next().unwrap().id
}

fn file_of(s: &Session, id: PhotoId) -> String {
    match &s.catalog.photo(id).unwrap().source {
        Source::File { path } => path.clone(),
        other => panic!("not a file: {other:?}"),
    }
}

fn bytes_of(path: &str) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

fn edit(s: &mut Session, id: PhotoId, exposure: f64) {
    run(s, "develop.set", json!({"control": "light.exposure", "value": exposure, "ids": [id.0]}));
}

fn state(s: &mut Session) -> Value {
    run(s, "photoLibrary.state", json!({}))
}

fn plain() -> Value {
    json!({"favorite": false, "rating": 0, "caption": "", "keywords": []})
}

#[test]
fn an_import_waits_for_the_photo_library_and_leaves_no_copy_behind() {
    let root = temp_dir("outbox");
    let mut s = session(&root);
    import(&mut s, &root, 1);
    let id = only_photo(&s);
    let file = file_of(&s, id);
    assert_eq!(s.catalog.photo(id).unwrap().origin.as_ref().map(|o| o.kind), Some(OriginKind::Photos), "never uploaded anywhere else");
    run(&mut s, "photo.flag", json!({"ids": [id.0], "flag": "pick"}));
    run(&mut s, "photo.setMeta", json!({"ids": [id.0], "caption": "On the beach", "keywords": ["Places|Spain", "sea"]}));
    run(&mut s, "album.create", json!({"name": "Summer", "ids": [id.0]}));

    let out = run(&mut s, "photoLibrary.outbox", json!({}));
    let item = &out["photos"][0];
    assert_eq!((out["total"].as_u64(), item["id"].as_u64(), item["path"].as_str()), (Some(1), Some(id.0), Some(file.as_str())), "{out}");
    assert_eq!((item["favorite"].as_bool(), item["caption"].as_str()), (Some(true), Some("On the beach")));
    assert_eq!((&item["keywords"], &item["albums"]), (&json!(["sea", "Spain"]), &json!(["Summer"])), "a keyword inside another goes by its own name");

    let size = bytes_of(&file);
    let details = json!({"favorite": true, "rating": 0, "caption": "On the beach", "keywords": ["sea", "Spain"]});
    run(&mut s, "photoLibrary.filed", json!({"id": id.0, "asset": "A1", "cloud": "C1", "bytes": size, "details": details}));
    assert!(!Path::new(&file).exists(), "the photo library has it: no second copy");
    let st = state(&mut s);
    assert_eq!((st["adding"]["total"].as_u64(), st["details"]["total"].as_u64(), st["edits"]["total"].as_u64()), (Some(0), Some(0), Some(0)), "{st}");
    // opening it asks the photo library for the original
    assert_eq!(run(&mut s, "photoLibrary.open", json!({"asset": "A1"})), json!({"needsFile": true}));

    // the card comes in again: known, in the library and after the app was closed
    s.persist().unwrap();
    drop(s);
    let mut s = reopened(&root);
    let again = import(&mut s, &root, 1);
    assert_eq!((again["imported"].as_u64().unwrap_or(0), s.catalog.photos().count()), (0, 1), "{again}");
    // said twice: nothing happens twice
    run(&mut s, "photoLibrary.filed", json!({"id": id.0, "asset": "A1"}));
    assert!(s.execute("photoLibrary.filed", &json!({"id": id.0, "asset": "A2"})).is_err(), "one photo is one asset");
}

#[test]
fn a_copy_the_photo_library_did_not_take_whole_is_kept() {
    let root = temp_dir("short");
    let mut s = session(&root);
    import(&mut s, &root, 1);
    let id = only_photo(&s);
    let size = bytes_of(&file_of(&s, id));
    run(&mut s, "photoLibrary.filed", json!({"id": id.0, "asset": "A1", "bytes": size - 1}));
    let file = file_of(&s, id);
    assert!(file.contains(super::photo_library::CACHE_DIR) && Path::new(&file).is_file(), "{file}");
    assert_eq!(state(&mut s)["adding"]["total"], 0, "it isn't added twice");
}

#[test]
fn an_edit_is_written_once_and_taken_back_after_a_reset() {
    let root = temp_dir("edits");
    let mut s = session(&root);
    let id = open(&mut s, &root, "A1", 1, plain());
    assert_eq!(state(&mut s)["edits"]["total"], 0);
    edit(&mut s, id, 0.5);
    let st = state(&mut s);
    let due = st["edits"]["photos"][0].clone();
    assert_eq!((due["asset"].as_str(), due["revert"].as_bool(), st["edited"].as_u64()), (Some("A1"), Some(false), Some(1)), "{st}");
    // edited again while the first was being rendered: what was written isn't the edit any more
    edit(&mut s, id, 0.8);
    run(&mut s, "photoLibrary.wrote", json!({"id": id.0, "look": due["look"]}));
    let due = state(&mut s)["edits"]["photos"][0].clone();
    assert_eq!(due["revert"].as_bool(), Some(false));
    run(&mut s, "photoLibrary.wrote", json!({"id": id.0, "look": due["look"]}));
    assert_eq!(state(&mut s)["edits"]["total"], 0);
    // reset: the photo library still shows the edit, so the record waits until the original is back there
    run(&mut s, "develop.reset", json!({}));
    assert_eq!(state(&mut s)["edits"]["photos"][0]["revert"], true);
    run(&mut s, "photoLibrary.close", json!({"id": id.0}));
    s.persist().unwrap();
    drop(s);
    let mut s = reopened(&root);
    assert_eq!(state(&mut s)["edits"]["photos"][0]["revert"], true, "still to do after a restart");
    run(&mut s, "photoLibrary.wrote", json!({"id": id.0}));
    assert!(s.catalog.photo(id).is_none(), "nothing is left to keep a record for");
}

#[test]
fn what_changes_on_one_side_changes_on_the_other() {
    let root = temp_dir("mirror");
    let mut s = session(&root);
    let id = open(&mut s, &root, "A1", 1, json!({"favorite": true, "rating": 2, "caption": "Old", "keywords": ["sea", "sun"]}));
    edit(&mut s, id, 0.5);
    assert_eq!(run(&mut s, "photoLibrary.added", json!({"known": true})), json!({"A1": id.0}));
    let steps = s.undo.len();
    let p = s.catalog.photo(id).unwrap();
    assert_eq!((p.flag, p.rating, p.meta.caption.as_str()), (Flag::Pick, 2, "Old"), "opened as the photo library has it");

    // there: not a favourite any more, and a keyword less
    let r =
        run(&mut s, "photoLibrary.pull", json!({"photos": [{"asset": "A1", "favorite": false, "rating": 2, "caption": "Old", "keywords": ["sun"]}]}));
    assert_eq!((&r["changed"], &r["push"]), (&json!([id.0]), &json!([])), "{r}");
    let p = s.catalog.photo(id).unwrap();
    assert_eq!((p.flag, p.meta.keywords.clone()), (Flag::None, vec!["sun".to_string()]));
    assert_eq!(s.undo.len(), steps, "nothing to undo: it was done there");

    // here: a rating and a keyword; there, meanwhile, another keyword
    run(&mut s, "photo.rate", json!({"rating": 5}));
    run(&mut s, "photo.setMeta", json!({"addKeywords": ["wind"]}));
    let said = json!({"asset": "A1", "favorite": false, "rating": 2, "caption": "Old", "keywords": ["sun", "salt"]});
    let r = run(&mut s, "photoLibrary.pull", json!({"photos": [said]}));
    assert_eq!(r["push"], json!([{"id": id.0, "asset": "A1", "rating": 5, "keywords": ["salt", "sun", "wind"]}]), "{r}");
    assert_eq!(state(&mut s)["details"]["total"], 1, "until it is written there");
    run(&mut s, "photoLibrary.pushed", json!({"photos": [{"asset": "A1", "rating": 5, "keywords": ["salt", "sun", "wind"]}]}));
    assert_eq!(state(&mut s)["details"]["total"], 0);

    // both changed the rating: the photo library's stands
    run(&mut s, "photo.rate", json!({"rating": 1}));
    let said = json!({"asset": "A1", "favorite": false, "rating": 3, "caption": "Old", "keywords": ["salt", "sun", "wind"]});
    run(&mut s, "photoLibrary.pull", json!({"photos": [said]}));
    assert_eq!(s.catalog.photo(id).unwrap().rating, 3);
}

#[test]
fn a_system_that_cannot_say_leaves_the_rating_to_the_library() {
    let root = temp_dir("older");
    let mut s = session(&root);
    let id = open(&mut s, &root, "A1", 1, json!({"favorite": false}));
    run(&mut s, "photo.rate", json!({"rating": 4}));
    let r = run(&mut s, "photoLibrary.pull", json!({"photos": [{"asset": "A1", "favorite": true}]}));
    assert_eq!(r["push"], json!([]), "{r}");
    let p = s.catalog.photo(id).unwrap();
    assert_eq!((p.rating, p.flag), (4, Flag::Pick));
    run(&mut s, "photoLibrary.close", json!({"id": id.0}));
    assert!(s.catalog.photo(id).is_some_and(|p| !p.local), "the rating has no other place to be");
}

#[test]
fn a_rated_photo_is_forgotten_once_the_photo_library_knows() {
    let root = temp_dir("settle");
    let mut s = session(&root);
    let id = open(&mut s, &root, "A1", 1, plain());
    run(&mut s, "photo.rate", json!({"rating": 4}));
    run(&mut s, "photoLibrary.close", json!({"id": id.0}));
    s.persist().unwrap();
    drop(s);
    let mut s = reopened(&root);
    assert!(s.catalog.photo(id).is_some(), "closed before it was written there: still to do");
    assert_eq!(state(&mut s)["details"]["photos"], json!([{"id": id.0, "asset": "A1", "rating": 4}]));
    run(&mut s, "photoLibrary.pushed", json!({"photos": [{"asset": "A1", "rating": 4}]}));
    assert!(s.catalog.photo(id).is_none());
}

#[test]
fn what_the_photo_library_has_no_place_for_keeps_the_record() {
    let root = temp_dir("words");
    let mut s = session(&root);
    let id = open(&mut s, &root, "A1", 1, plain());
    run(&mut s, "photo.label", json!({"label": "red"}));
    assert!(s.catalog.photo(id).is_some_and(|p| !p.local));
    run(&mut s, "photoLibrary.close", json!({"id": id.0}));
    assert_eq!(s.catalog.photo(id).and_then(|p| p.label), Some(ColorLabel::Red));
    // a caption has a place there: it alone keeps nothing
    let other = open(&mut s, &root, "A2", 2, plain());
    run(&mut s, "photo.setMeta", json!({"caption": "Hi"}));
    assert!(s.catalog.photo(other).is_some_and(|p| p.local));
    run(&mut s, "photo.setMeta", json!({"title": "Mine"}));
    assert!(s.catalog.photo(other).is_some_and(|p| !p.local), "a title has none");
}

#[test]
fn a_photo_deleted_there_goes_and_comes_back_with_its_edit() {
    let root = temp_dir("gone");
    let mut s = session(&root);
    import(&mut s, &root, 1);
    let plain_one = only_photo(&s);
    let size = bytes_of(&file_of(&s, plain_one));
    run(&mut s, "photoLibrary.filed", json!({"id": plain_one.0, "asset": "A1", "bytes": size, "details": plain()}));
    let edited = open(&mut s, &root, "A2", 2, plain());
    edit(&mut s, edited, 0.5);
    run(&mut s, "photoLibrary.close", json!({"id": edited.0}));
    s.undo.clear();
    let r = run(&mut s, "photoLibrary.pull", json!({"gone": ["A1", "A2", "never seen"], "token": "t1"}));
    assert_eq!(r["gone"], 2, "{r}");
    assert!(s.catalog.photo(plain_one).is_none(), "nothing of the person's in its record");
    assert!(s.catalog.photo(edited).is_some_and(|p| p.deleted));
    assert_eq!((state(&mut s)["token"].as_str(), state(&mut s)["edits"]["total"].as_u64()), (Some("t1"), Some(0)));
    s.persist().unwrap();
    drop(s);

    // taken back out of Recently Deleted there, after a restart
    let mut s = reopened(&root);
    assert!(s.catalog.photo(edited).is_some_and(|p| p.deleted));
    run(&mut s, "photoLibrary.pull", json!({"photos": [{"asset": "A2", "favorite": false}]}));
    assert!(s.catalog.photo(edited).is_some_and(|p| !p.deleted && p.is_edited()), "back, edit and all");

    // deleted again, and for good
    run(&mut s, "photoLibrary.pull", json!({"gone": ["A2"]}));
    s.persist().unwrap();
    drop(s);
    let mut s = Session::new().with_fs();
    let now = (s.clock)();
    let later = lightcraft_catalog::dates::shift_iso(&now, 31 * 86_400).unwrap();
    s.clock = Box::new(move || later.clone());
    s.open_library(root.join("lib"), false).unwrap();
    assert!(s.catalog.photo(edited).is_none(), "the photo library has dropped it by now");
}

#[test]
fn importing_a_photo_deleted_there_adds_it_as_new() {
    let root = temp_dir("fresh");
    let mut s = session(&root);
    import(&mut s, &root, 1);
    let id = only_photo(&s);
    edit(&mut s, id, 0.5);
    let size = bytes_of(&file_of(&s, id));
    run(&mut s, "photoLibrary.filed", json!({"id": id.0, "asset": "A1", "bytes": size}));
    run(&mut s, "photoLibrary.pull", json!({"gone": ["A1"]}));
    assert!(s.catalog.photo(id).is_some_and(|p| p.deleted));
    import(&mut s, &root, 1);
    let out = run(&mut s, "photoLibrary.outbox", json!({}));
    assert_eq!(out["total"], 1, "the new photo is on its way there: {out}");
}

#[test]
fn an_edit_found_in_the_photo_library_is_taken_but_never_over_ones_own() {
    let root = temp_dir("adopt");
    let mut s = session(&root);
    let id = open(&mut s, &root, "A1", 1, plain());
    edit(&mut s, id, 0.7);
    let settings = serde_json::to_value(&*s.catalog.photo(id).unwrap().develop).unwrap();
    let other = open(&mut s, &root, "A2", 2, plain());
    assert_eq!(run(&mut s, "photoLibrary.adopt", json!({"id": other.0, "settings": settings})), json!({"adopted": true}));
    let p = s.catalog.photo(other).unwrap();
    assert!(!p.local && (p.develop.light.exposure - 0.7).abs() < 1e-6);
    let edits = state(&mut s)["edits"]["photos"].clone();
    assert_eq!((edits.as_array().unwrap().len(), edits[0]["asset"].as_str()), (1, Some("A1")), "it is there already: {edits}");
    assert_eq!(run(&mut s, "photoLibrary.adopt", json!({"id": id.0, "settings": {"light": {"exposure": 2.0}}})), json!({"adopted": false}));
    // (written there, and changed there since: what was set here and isn't any more is gone too)
    let look = run(&mut s, "photoLibrary.state", json!({}))["edits"]["photos"][0]["look"].clone();
    run(&mut s, "photoLibrary.wrote", json!({"id": id.0, "look": look}));
    assert_eq!(run(&mut s, "photoLibrary.adopt", json!({"id": id.0, "settings": {"light": {"contrast": 9.0}}})), json!({"adopted": true}));
    let now = s.catalog.photo(id).unwrap().develop.light;
    assert_eq!((now.exposure, now.contrast), (0.0, 9.0));
    assert_eq!(run(&mut s, "photoLibrary.state", json!({}))["edits"]["total"], json!(0));
    // (another device's newer edit came first: what is still found there is the one before it)
    s.photo_library_edit_came(id);
    assert_eq!(run(&mut s, "photoLibrary.adopt", json!({"id": id.0, "settings": {"light": {"exposure": 1.0}}})), json!({"adopted": false}));
    assert!(s.execute("photoLibrary.adopt", &json!({"id": other.0})).is_err());
}

#[test]
fn a_library_has_one_place_for_its_photos() {
    let root = temp_dir("one-place");
    let mut s = reopened(&root);
    for command in ["photoLibrary.state", "photoLibrary.outbox", "photoLibrary.pull"] {
        assert!(s.execute(command, &json!({})).is_err(), "{command} is for a library whose photos live there");
    }
    run(&mut s, "icloud.enable", json!({"on": true}));
    std::fs::create_dir_all(root.join("drive")).unwrap();
    run(&mut s, "icloud.folder", json!({"path": root.join("drive").to_string_lossy()}));
    run(&mut s, "icloud.photos", json!({"on": true}));
    assert!(s.execute("library.preferences", &json!({"photoLibrary": true})).is_err(), "they are in iCloud Drive");
    run(&mut s, "icloud.photos", json!({"on": false}));
    assert_eq!(run(&mut s, "library.preferences", json!({"photoLibrary": true}))["photoLibrary"], true);
    assert!(s.execute("icloud.photos", &json!({"on": true})).is_err(), "and now they are in the photo library");
    assert!(s.execute("library.preferences", &json!({"photoLibrary": 3})).is_err());
    s.persist().unwrap();
    drop(s);
    assert!(reopened(&root).photo_library_home, "saved with the library");
}

#[test]
fn bad_params_are_errors() {
    let root = temp_dir("bad");
    let mut s = session(&root);
    for (command, params) in [
        ("photoLibrary.pull", json!({"photos": 3})),
        ("photoLibrary.pull", json!({"photos": [{"favorite": true}]})),
        ("photoLibrary.pull", json!({"gone": [1]})),
        ("photoLibrary.pull", json!({"photos": [{"asset": "A", "rating": -1}]})),
        ("photoLibrary.filed", json!({"id": 99, "asset": "A"})),
        ("photoLibrary.filed", json!({"id": 1})),
        ("photoLibrary.wrote", json!({"id": 99})),
        ("photoLibrary.pushed", json!({"photos": [{}]})),
    ] {
        assert!(s.execute(command, &params).is_err(), "{command} {params}");
    }
    // out of range from there: brought into range
    let id = open(&mut s, &root, "A1", 1, json!({"favorite": false, "rating": 200, "caption": " x ", "keywords": ["a|b", "", "  "]}));
    let p = s.catalog.photo(id).unwrap();
    assert_eq!((p.rating, p.meta.caption.as_str(), p.meta.keywords.clone()), (5, "x", vec!["ab".to_string()]));
}
