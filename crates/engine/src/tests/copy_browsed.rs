//! `library.import {copyBrowsed: true}`: photos looked through and marked where they are (a card, a drive) come into the
//! library with a copy of their file, or the file itself moved, and keep everything that was done to them. A copy never
//! touches the file it copies.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use lightcraft_catalog::{Flag, PhotoId, Source};
use serde_json::{Value, json};

use super::import_move::write_png;
use crate::Session;
use crate::import::{ImportJob, ImportMode, ImportOptions, commit_prepared};
use crate::import_move::{Fault, inject};

struct Card {
    base: PathBuf,
    card: PathBuf,
    dest: PathBuf,
    s: Session,
}

impl Drop for Card {
    fn drop(&mut self) {
        inject(Fault::None);
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

impl Card {
    /// A card of three photos, `a.png` to `c.png`, looked through in Local.
    fn browsed(tag: &str) -> Card {
        let base = std::env::temp_dir().join(format!("lc-copy-browsed-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (card, dest) = (base.join("card"), base.join("Photos"));
        for (i, n) in ["a.png", "b.png", "c.png"].iter().enumerate() {
            write_png(&card.join(n), i as u8 + 1);
        }
        let mut s = Session::new().with_fs();
        s.clock = Box::new(|| "2026-01-14T05:58:48".to_string());
        let mut c = Card { base, card, dest, s };
        c.browse();
        c
    }

    fn browse(&mut self) {
        let path = self.card.to_string_lossy().to_string();
        self.run("library.browse", json!({ "path": path }));
    }

    fn run(&mut self, cmd: &str, p: Value) -> Value {
        self.s.execute(cmd, &p).unwrap_or_else(|e| panic!("{cmd}: {e}"))
    }

    fn at(&self, name: &str) -> String {
        self.card.join(name).to_string_lossy().to_string()
    }

    fn id(&self, name: &str) -> PhotoId {
        self.s.catalog.photos().find(|p| p.file_name == name && p.copy_of.is_none()).unwrap().id
    }

    /// Rate, pick, label and edit the photo.
    fn mark(&mut self, id: PhotoId) {
        self.run("photo.rate", json!({"ids": [id.0], "rating": 4}));
        self.run("photo.flag", json!({"ids": [id.0], "flag": "pick"}));
        self.run("photo.label", json!({"ids": [id.0], "label": "green"}));
        self.run("library.select", json!({"ids": [id.0]}));
        self.run("develop.set", json!({"control": "light.exposure", "value": 1.5}));
    }

    #[track_caller]
    fn assert_marked(&self, id: PhotoId) {
        let p = self.s.catalog.photo(id).unwrap();
        assert_eq!((p.rating, p.flag, p.label), (4, Flag::Pick, Some(lightcraft_catalog::ColorLabel::Green)));
        assert_eq!(p.develop.light.exposure, 1.5);
        assert!(!p.history.is_empty());
    }

    fn import(&mut self, names: &[&str], mode: &str, extra: Value) -> Value {
        let p = self.params(names, mode, extra);
        self.run("library.import", p)
    }

    fn params(&self, names: &[&str], mode: &str, extra: Value) -> Value {
        let paths: Vec<String> = names.iter().map(|n| self.at(n)).collect();
        let mut p = json!({"paths": paths, "mode": mode, "destination": self.dest.to_string_lossy(), "organize": "flat", "copyBrowsed": true});
        p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        p
    }

    /// The photo's file, and whether it is only browsed.
    fn place(&self, id: PhotoId) -> (PathBuf, bool) {
        let p = self.s.catalog.photo(id).unwrap();
        let Source::File { path } = &p.source else { panic!("not a file") };
        (PathBuf::from(path), p.local)
    }

    /// The photos on the card with their bytes and times (sidecars are the person's marks, written beside them).
    fn originals(&self) -> Vec<(String, Vec<u8>, std::time::SystemTime)> {
        let mut v: Vec<_> = std::fs::read_dir(&self.card)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "png"))
            .map(|e| (e.file_name().to_string_lossy().to_string(), std::fs::read(e.path()).unwrap(), e.metadata().unwrap().modified().unwrap()))
            .collect();
        v.sort();
        v
    }
}

fn photos_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".png"))
        .collect();
    v.sort();
    v
}

fn len(r: &Value, key: &str) -> usize {
    r[key].as_array().map_or(0, Vec::len)
}

#[test]
fn a_copy_takes_the_photo_as_it_was_marked_and_leaves_the_card_alone() {
    let mut c = Card::browsed("copy");
    let (a, b) = (c.id("a.png"), c.id("b.png"));
    c.mark(a);
    let made = c.run("photo.virtualCopy", json!({"ids": [a.0]}));
    let copy = c.s.catalog.photos().find(|p| p.copy_of == Some(a)).unwrap_or_else(|| panic!("{made}")).id;
    c.run("photo.rate", json!({"ids": [copy.0], "rating": 1}));
    let (before, photos) = (c.originals(), c.s.catalog.len());

    let r = c.import(&["a.png"], "copy", json!({"keywords": ["Trip"]}));
    assert_eq!(r["imported"], json!([a.0]), "the photo keeps its record: {r}");
    assert_eq!(c.s.catalog.len(), photos, "no second record");
    let new = c.dest.join("a.png");
    assert_eq!(c.place(a), (new.clone(), false));
    assert_eq!(c.place(copy), (new.clone(), false), "its virtual copy goes with it");
    c.assert_marked(a);
    assert_eq!(c.s.catalog.photo(copy).unwrap().rating, 1);
    assert!(c.s.catalog.photo(a).unwrap().meta.keywords.is_empty(), "the import's keywords are for new photos, as when it is added where it is");
    assert_eq!(c.place(b), (c.card.join("b.png"), true), "the others are only browsed still");
    assert_eq!(std::fs::read(&new).unwrap(), before[0].1);
    assert_eq!(c.originals(), before, "the card's photos are as they were");

    // undo: the photo is the browsed one on the card again, marks and all; the copied file stays, as after any import
    c.run("edit.undo", json!({}));
    assert_eq!(c.place(a), (c.card.join("a.png"), true));
    assert_eq!(c.place(copy), (c.card.join("a.png"), true));
    c.assert_marked(a);
    c.run("edit.redo", json!({}));
    assert_eq!((c.place(a), c.place(copy)), ((new.clone(), false), (new, false)));
    assert_eq!(c.originals(), before);

    // the card looked at again: the copied photo is on it as any other file
    c.browse();
    assert_eq!(c.s.catalog.len(), photos + 1);
    c.assert_marked(a);
}

/// Without the option a browsed photo is added where it is, whatever the mode.
#[test]
fn without_the_option_a_browsed_photo_is_added_where_it_is() {
    let mut c = Card::browsed("off");
    let a = c.id("a.png");
    c.mark(a);
    let r = c.import(&["a.png"], "copy", json!({"copyBrowsed": false}));
    assert_eq!(r["imported"], json!([a.0]), "{r}");
    assert_eq!(c.place(a), (c.card.join("a.png"), false));
    assert!(photos_in(&c.dest).is_empty());
}

#[test]
fn undoing_a_move_leaves_the_photo_on_the_moved_file() {
    let mut c = Card::browsed("move");
    let (a, b) = (c.id("a.png"), c.id("b.png"));
    c.mark(a);
    let r = c.import(&["a.png", "b.png"], "move", json!({}));
    assert_eq!((r["imported"].clone(), len(&r, "moved"), len(&r, "kept")), (json!([a.0, b.0]), 2, 0), "{r}");
    assert_eq!((photos_in(&c.card), photos_in(&c.dest)), (vec!["c.png".to_string()], vec!["a.png".to_string(), "b.png".to_string()]));
    let new = c.dest.join("a.png");
    assert_eq!(c.place(a), (new.clone(), false));
    c.assert_marked(a);

    c.run("edit.undo", json!({}));
    assert_eq!(c.place(a), (new.clone(), true), "out of the library, on the file that is there");
    assert_eq!(c.place(b), (c.dest.join("b.png"), true));
    c.assert_marked(a);
    c.run("edit.redo", json!({}));
    assert_eq!(c.place(a), (new, false));
    assert_eq!(c.place(b), (c.dest.join("b.png"), false));
    // the steps before the import still undo
    c.run("edit.undo", json!({}));
    c.run("edit.undo", json!({}));
    assert_eq!(c.s.catalog.photo(a).unwrap().develop.light.exposure, 0.0);
}

/// `tracks` places a browsed photo that comes into the library with its file, as any photo an import adds, in the import's
/// undo step: undone, it is on its card again and without the position.
#[test]
fn a_browsed_photo_is_placed_from_the_recorded_tracks_as_it_comes_in() {
    for mode in ["copy", "move"] {
        let mut c = Card::browsed(&format!("tracks-{mode}"));
        crate::smart_import::tests::dated_png(&c.card, "dated", 9, "2026-05-01T12:00:30");
        c.browse();
        let id = c.id("dated.png");
        c.mark(id);
        let t0 = 1_777_629_600_000i64; // 2026-05-01T10:00:00Z, noon on the camera's clock
        c.run("track.create", json!({"tz": 120, "points": [[t0, 40.4168, -3.7038], [t0 + 60_000, 40.4188, -3.7038]]}));
        let gps = |c: &Card| c.s.catalog.photo(id).unwrap().meta.gps;
        let undo = c.s.undo.len();
        let r = c.import(&["dated.png"], mode, json!({"tracks": {"offset": "track"}}));
        assert_eq!((&r["imported"], &r["tracks"]), (&json!([id.0]), &json!({"tagged": 1, "named": 0})), "{mode}: {r}");
        let new = c.dest.join("dated.png");
        assert_eq!((c.place(id), gps(&c)), ((new.clone(), false), Some((40.4178, -3.7038))), "{mode}");
        c.assert_marked(id);
        assert_eq!(c.s.undo.len(), undo + 1, "{mode}: one step");
        c.run("edit.undo", json!({}));
        let back = if mode == "move" { new.clone() } else { c.card.join("dated.png") };
        assert_eq!((c.place(id), gps(&c)), ((back, true), None), "{mode}: undone");
        c.assert_marked(id);
        c.run("edit.redo", json!({}));
        assert_eq!((c.place(id), gps(&c)), ((new, false), Some((40.4178, -3.7038))), "{mode}: redone");
    }
}

/// A card nothing can be written to, as a locked one: the photos are copied and nothing on it changes.
#[cfg(unix)]
#[test]
fn a_read_only_card_is_copied_from() {
    use std::os::unix::fs::PermissionsExt;
    let mut c = Card::browsed("readonly");
    let a = c.id("a.png");
    let set = |c: &Card, file: u32, dir: u32| {
        for n in ["a.png", "b.png", "c.png"] {
            std::fs::set_permissions(c.at(n), std::fs::Permissions::from_mode(file)).unwrap();
        }
        std::fs::set_permissions(&c.card, std::fs::Permissions::from_mode(dir)).unwrap();
    };
    set(&c, 0o444, 0o555);
    c.mark(a);
    let before = c.originals();
    let r = c.import(&["a.png"], "copy", json!({}));
    let after = c.originals();
    set(&c, 0o644, 0o755);
    assert_eq!(r["imported"], json!([a.0]), "{r}");
    assert_eq!(c.place(a), (c.dest.join("a.png"), false));
    c.assert_marked(a);
    assert_eq!(after, before);
}

/// The file was replaced since it was browsed: the photo takes what it holds now, and undo what it had.
#[test]
fn a_file_changed_since_it_was_browsed_is_taken_as_it_is_now() {
    let mut c = Card::browsed("changed");
    let a = c.id("a.png");
    c.mark(a);
    let had = c.s.catalog.photo(a).unwrap().clone();
    let img = lightcraft_raster::Rgba8::from_fn(64, 48, |x, y| [x as u8, y as u8, 99, 255]);
    let bytes = lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&img), &lightcraft_codecs::EncodeMeta::default()).unwrap();
    std::fs::write(c.at("a.png"), &bytes).unwrap();
    let r = c.import(&["a.png"], "copy", json!({}));
    assert_eq!(r["imported"], json!([a.0]), "{r}");
    let p = c.s.catalog.photo(a).unwrap();
    assert_eq!((p.width, p.height, p.file_size), (64, 48, bytes.len() as u64));
    assert_ne!(p.content_hash, had.content_hash);
    c.assert_marked(a);
    c.run("edit.undo", json!({}));
    let p = c.s.catalog.photo(a).unwrap();
    assert_eq!((p.width, &p.content_hash, p.local), (had.width, &had.content_hash, true));
}

/// What the library has already isn't copied again, and stays on the card as it was marked.
#[test]
fn a_photo_the_library_has_is_a_duplicate_and_stays_browsed() {
    let mut c = Card::browsed("duplicate");
    let a = c.id("a.png");
    c.mark(a);
    let other = c.base.join("elsewhere").join("same.png");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::copy(c.at("a.png"), &other).unwrap();
    let r = c.run("library.import", json!({"paths": [other.to_string_lossy()], "mode": "add"}));
    let have = r["imported"][0].as_u64().unwrap();
    for mode in ["copy", "move"] {
        let r = c.import(&["a.png"], mode, json!({}));
        assert_eq!((len(&r, "imported"), len(&r, "duplicates")), (0, 1), "{mode}: {r}");
        assert_eq!(r["duplicates"][0]["existing"], have, "{mode}: {r}");
        assert_eq!(c.place(a), (c.card.join("a.png"), true));
        c.assert_marked(a);
        assert!(photos_in(&c.dest).is_empty(), "{mode}");
        assert!(Path::new(&c.at("a.png")).is_file(), "{mode}");
    }
}

/// Two files of the card with the same bytes: the second is the first one's duplicate.
#[test]
fn a_card_with_the_same_photo_twice_brings_it_in_once() {
    let mut c = Card::browsed("twice");
    std::fs::copy(c.at("a.png"), c.at("d.png")).unwrap();
    c.browse();
    let (a, d) = (c.id("a.png"), c.id("d.png"));
    let r = c.import(&["a.png", "d.png"], "copy", json!({}));
    assert_eq!((r["imported"].clone(), len(&r, "duplicates")), (json!([a.0]), 1), "{r}");
    assert_eq!((c.place(a).1, c.place(d)), (false, (c.card.join("d.png"), true)));
    assert_eq!(photos_in(&c.dest), ["a.png"]);
}

#[test]
fn a_failed_or_stopped_copy_leaves_the_photo_as_it_was() {
    let mut c = Card::browsed("fails");
    let a = c.id("a.png");
    c.mark(a);
    for mode in ["copy", "move"] {
        let before = c.originals();
        inject(Fault::Corrupt);
        let r = c.import(&["a.png"], mode, json!({}));
        inject(Fault::None);
        assert_eq!((len(&r, "imported"), len(&r, "failed")), (0, 1), "{mode}: {r}");
        assert_eq!(c.place(a), (c.card.join("a.png"), true), "{mode}");
        assert_eq!((c.originals(), photos_in(&c.dest).len()), (before, 0), "{mode}");
    }
    // stopped before its file was read
    let opts =
        ImportOptions { mode: ImportMode::Copy, destination: Some(c.dest.to_string_lossy().to_string()), copy_browsed: true, ..Default::default() };
    let mut job = ImportJob::new(&mut c.s, opts).unwrap();
    let prepared = job.prepare(&[c.at("a.png")], &AtomicBool::new(true));
    let r = commit_prepared(&mut c.s, &job.opts, "", prepared).unwrap();
    assert!(r.imported.is_empty(), "{r:?}");
    assert_eq!(c.place(a), (c.card.join("a.png"), true));
    c.assert_marked(a);
}

/// The photo joined the library where it is (another window, a script) while its file was being copied or moved.
#[test]
fn a_photo_added_in_the_meantime_stays_where_it_was_added() {
    for mode in [ImportMode::Copy, ImportMode::Move] {
        let mut c = Card::browsed("meantime");
        let a = c.id("a.png");
        let before = c.originals();
        let opts = ImportOptions { mode, destination: Some(c.dest.to_string_lossy().to_string()), copy_browsed: true, ..Default::default() };
        let mut job = ImportJob::new(&mut c.s, opts).unwrap();
        let prepared = job.prepare(&[c.at("a.png")], &AtomicBool::new(false));
        c.run("photo.addToLibrary", json!({"ids": [a.0]}));
        let r = commit_prepared(&mut c.s, &job.opts, "", prepared).unwrap();
        assert_eq!((r.imported.len(), r.duplicates.len()), (0, 1), "{mode:?}: {r:?}");
        assert_eq!(c.place(a), (c.card.join("a.png"), false), "{mode:?}");
        assert_eq!(c.originals(), before, "{mode:?}");
    }
}

/// The record was forgotten while its file was copied: the photo comes in as a new one.
#[test]
fn a_photo_forgotten_in_the_meantime_comes_in_as_a_new_one() {
    let mut c = Card::browsed("forgotten");
    let a = c.id("a.png");
    let opts =
        ImportOptions { mode: ImportMode::Copy, destination: Some(c.dest.to_string_lossy().to_string()), copy_browsed: true, ..Default::default() };
    let mut job = ImportJob::new(&mut c.s, opts).unwrap();
    let prepared = job.prepare(&[c.at("a.png")], &AtomicBool::new(false));
    c.s.catalog.apply(lightcraft_catalog::Op::RemovePhoto { id: a }).unwrap();
    let r = commit_prepared(&mut c.s, &job.opts, "", prepared).unwrap();
    assert_eq!(r.imported.len(), 1, "{r:?}");
    assert!(!c.place(PhotoId(r.imported[0])).1);
}

/// Keep Originals Where They Are marks a browsed photo as one whose original never goes to a sync server. The copy in the
/// library is an original like any other.
#[test]
fn a_photo_kept_where_it_is_gets_an_original_in_the_library() {
    let mut c = Card::browsed("origin");
    c.run("library.preferences", json!({"keepInPlace": true}));
    write_png(&c.card.join("e.png"), 9);
    c.browse();
    let e = c.id("e.png");
    assert!(c.s.catalog.photo(e).unwrap().origin.is_some(), "browsed with the preference on");
    c.mark(e);
    let album = c.run("album.create", json!({"name": "Trip"}))["id"].as_u64().unwrap();
    // (albums take library photos only; a catalog can hold one from before that)
    let in_album = lightcraft_catalog::Op::SetAlbumPhotos { id: lightcraft_catalog::AlbumId(album), photos: vec![e] };
    c.s.commit("Add to Album", in_album).unwrap();
    let r = c.import(&["e.png"], "copy", json!({}));
    assert_eq!(r["imported"], json!([e.0]), "{r}");
    assert!(c.s.catalog.photo(e).unwrap().origin.is_none());
    assert_eq!(c.place(e), (c.dest.join("e.png"), false));
    c.assert_marked(e);
    let holds = |c: &Card| c.s.catalog.album(lightcraft_catalog::AlbumId(album)).unwrap().photos.contains(&e);
    assert!(holds(&c));
    c.run("edit.undo", json!({}));
    assert!(c.s.catalog.photo(e).unwrap().origin.is_some());
    assert_eq!(c.place(e), (c.card.join("e.png"), true));
    assert!(holds(&c));
}

/// With changes written into XMP, the file in the library has a sidecar with what was done on the card.
#[test]
fn what_was_marked_on_the_card_is_in_the_new_files_sidecar() {
    for (mode, write) in [("copy", true), ("move", true), ("copy", false)] {
        let mut c = Card::browsed("sidecar");
        c.run("library.xmpPreferences", json!({"autoWrite": write}));
        let (a, b) = (c.id("a.png"), c.id("b.png"));
        c.mark(a);
        c.import(&["a.png", "b.png"], mode, json!({}));
        let xmp = |id: PhotoId, c: &Card| {
            crate::sidecar::find_sidecar(&c.place(id).0.to_string_lossy(), Default::default()).and_then(|f| std::fs::read_to_string(f).ok())
        };
        assert_eq!(xmp(a, &c).is_some_and(|x| x.contains("<xmp:Rating>4<") && x.contains("<xmpDM:pick>1<")), write, "{mode} {:?}", xmp(a, &c));
        assert!(xmp(b, &c).is_none(), "{mode}: nothing was changed on b");
    }
}

#[test]
fn what_copy_browsed_cannot_be_combined_with_is_refused() {
    let mut c = Card::browsed("refused");
    let a = c.id("a.png");
    for (mode, extra) in
        [("add", json!({})), ("copy", json!({"dng": true})), ("copy", json!({"convert": {"photos": "jpeg"}})), ("copy", json!({"local": true}))]
    {
        let p = c.params(&["a.png"], mode, extra.clone());
        let e = c.s.execute("library.import", &p).expect_err(&extra.to_string()).to_string();
        assert!(e.contains("copyBrowsed"), "{mode} {extra}: {e}");
    }
    assert_eq!(c.place(a), (c.card.join("a.png"), true));
    assert!(photos_in(&c.dest).is_empty());
}

/// Date folders and file names are made from the photo as it is in the catalog, its corrected capture time included.
#[test]
fn folders_and_names_follow_the_photo_as_it_was_marked() {
    let mut c = Card::browsed("names");
    let a = c.id("a.png");
    c.s.commit("Edit capture time", lightcraft_catalog::Op::SetCaptured { id: a, captured: Some("2025-06-07T08:09:10".into()) }).unwrap();
    let r = c.import(&["a.png"], "copy", json!({"organize": "{date:%Y}/{date:%m-%d}", "rename": "{date:%Y%m%d}-{name}"}));
    assert_eq!(r["imported"], json!([a.0]), "{r}");
    assert_eq!(c.place(a).0, c.dest.join("2025").join("06-07").join("20250607-a.png"));
    assert_eq!(c.s.catalog.photo(a).unwrap().file_name, "20250607-a.png");
}

/// A file that is inside the destination already isn't copied beside itself: it joins the library where it is.
#[test]
fn a_file_inside_the_destination_is_added_where_it_is() {
    for mode in ["copy", "move"] {
        let mut c = Card::browsed("inside");
        let a = c.id("a.png");
        c.mark(a);
        let into = c.card.to_string_lossy().to_string();
        let r = c.import(&["a.png"], mode, json!({ "destination": into }));
        assert_eq!((r["imported"].clone(), len(&r, "kept")), (json!([a.0]), usize::from(mode == "move")), "{mode}: {r}");
        assert_eq!(c.place(a), (c.card.join("a.png"), false), "{mode}");
        assert_eq!(photos_in(&c.card).len(), 3, "{mode}");
        c.assert_marked(a);
    }
}
