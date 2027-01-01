//! The files of a raw a host's decoder developed (`photo.attachDecoded`): the raw follows a library that moved (card #1135), the DNG
//! goes once no photo needs it (card #1131).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use lightcraft_catalog::{Op, Photo, PhotoId, Source};
use serde_json::{Value, json};

use crate::Session;
use crate::cmd::stand_in::tests::{develop, forget_note, raw_bytes, walk};
use crate::tests_xmp::temp_dir;

fn open(lib: &Path) -> Session {
    let mut s = Session::new().with_fs();
    s.open_library(lib, false).unwrap();
    s
}

/// The library saved, closed and opened again from `lib`.
fn reopen(mut s: Session, lib: &Path) -> Session {
    s.persist().unwrap();
    drop(s);
    open(lib)
}

/// A raw this build shows from its JPEG in `folder`.
fn raw_in(folder: &Path, name: &str) -> PathBuf {
    std::fs::create_dir_all(folder).unwrap();
    let path = folder.join(name);
    std::fs::write(&path, raw_bytes(name)).unwrap();
    path
}

/// `raw` imported (`mode`: `copy` puts it into the library's Originals) and developed by the host.
fn developed(s: &mut Session, dir: &Path, raw: &Path, mode: &str) -> PhotoId {
    let r = s.execute("library.import", &json!({"paths": [raw.to_string_lossy()], "mode": mode})).unwrap();
    let id = PhotoId(r["imported"][0].as_u64().unwrap_or_else(|| panic!("{r}")));
    develop(s, dir, id);
    id
}

fn photo(s: &Session, id: PhotoId) -> &Photo {
    s.catalog.photo(id).unwrap()
}

/// Where photo `id`'s raw is.
fn raw_of(s: &Session, id: PhotoId) -> PathBuf {
    photo(s, id).stand_in_for.as_deref().map(PathBuf::from).unwrap()
}

/// The DNG photo `id` is shown from.
fn dng_of(s: &Session, id: PhotoId) -> PathBuf {
    match &photo(s, id).source {
        Source::File { path } => PathBuf::from(path),
        Source::Demo { .. } => panic!("a demo photo"),
    }
}

fn say_raw_is_at(s: &mut Session, id: PhotoId, path: &Path) {
    s.apply_quiet(Op::SetStandIn { id, path: Some(path.to_string_lossy().to_string()) }).unwrap();
}

fn delete_for_good(s: &mut Session, id: PhotoId) {
    s.execute("photo.deletePermanently", &json!({"ids": [id.0]})).unwrap();
}

fn undo(s: &mut Session) {
    s.execute("edit.undo", &json!({})).unwrap();
}

/// Card #1135: a library that opens from another folder (on iOS the app's container gets a new path with an update) finds the raws of
/// the photos shown from a DNG as it finds the photos' own files: those in its Originals, and those beside it that moved with it. One
/// that isn't there keeps its path, and none of it is an undo step.
#[test]
fn the_raws_of_developed_photos_follow_a_library_that_moved() {
    let root = temp_dir("stand-in-moved");
    let (old, new) = (root.join("Container-A"), root.join("Container-B"));
    let place = |container: &Path| container.join("Documents").join("Lib");
    let mut s = open(&place(&old));
    let inside = developed(&mut s, &root, &raw_in(&root.join("card"), "DSC_0001.cr3"), "copy");
    let beside = developed(&mut s, &root, &raw_in(&old.join("Photos"), "DSC_0002.cr3"), "add");
    let away = developed(&mut s, &root, &raw_in(&root.join("elsewhere"), "DSC_0003.cr3"), "add");
    let lost = developed(&mut s, &root, &raw_in(&root.join("card"), "DSC_0004.cr3"), "copy");
    let (raw, lost_raw) = (raw_of(&s, inside), raw_of(&s, lost));
    assert!(raw.starts_with(place(&old).join("Originals")), "{}", raw.display());
    std::fs::remove_file(&lost_raw).unwrap();
    s.persist().unwrap();
    drop(s);
    std::fs::rename(&old, &new).unwrap();

    let mut s = open(&place(&new));
    let now = raw_of(&s, inside);
    assert_eq!(now, new.join(raw.strip_prefix(&old).unwrap()));
    assert_eq!(std::fs::read(&now).unwrap(), raw_bytes("DSC_0001.cr3"));
    assert_eq!(raw_of(&s, beside), new.join("Photos").join("DSC_0002.cr3"), "the folder beside the library moved with it");
    assert_eq!(raw_of(&s, away), root.join("elsewhere").join("DSC_0003.cr3"), "a folder that stayed is where it was");
    assert_eq!(raw_of(&s, lost), lost_raw, "a raw that isn't there keeps its path");
    for id in [inside, beside, away, lost] {
        assert!(dng_of(&s, id).starts_with(place(&new).join("Derived")) && dng_of(&s, id).is_file(), "photo {}", id.0);
    }
    assert!(s.undo.is_empty(), "following the library isn't an undo step");
    let info = s.execute("library.info", &json!({})).unwrap();
    assert_eq!(info["relocated"]["photos"], 4, "photos, not paths: {info}");
    // saved: there is nothing left to do the next time
    let s = reopen(s, &place(&new));
    assert_eq!(raw_of(&s, inside), now);
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

/// A library that moved while a build before card #1135 followed the photos' own files alone: its raws are found in its Originals when it
/// opens. Not one that is where the catalog says, nor one that is another file than it was.
#[test]
fn raws_lost_in_an_earlier_move_are_found_in_originals() {
    let root = temp_dir("stand-in-moved-before");
    let lib = root.join("Container-B").join("Lib");
    let mut s = open(&lib);
    let names = ["DSC_0001.cr3", "DSC_0002.cr3", "DSC_0003.cr3", "DSC_0004.cr3", "DSC_0005.cr3"];
    let ids = names.map(|name| developed(&mut s, &root, &raw_in(&root.join("card"), name), "copy"));
    let [noted, unnoted, renamed, changed, there] = ids;
    let raws = ids.map(|id| raw_of(&s, id));
    let at = |library: &Path, i: usize| library.join(raws[i].strip_prefix(&lib).unwrap());
    let before = root.join("Container-A").join("Lib");
    // a photo of a build that didn't note its raw's size: only from a library folder of this name
    for id in [unnoted, renamed] {
        forget_note(&mut s, id);
    }
    let old_name = root.join("Container-A").join("Another Library");
    // the raw in the library is another file now
    std::fs::write(&raws[3], b"something else").unwrap();
    // another library, whose raw is still there
    let theirs = at(&root.join("Theirs").join("Lib"), 4);
    raw_in(theirs.parent().unwrap(), theirs.file_name().unwrap().to_str().unwrap());
    let recorded = [at(&before, 0), at(&before, 1), at(&old_name, 2), at(&before, 3), theirs];
    for (id, path) in ids.iter().zip(&recorded) {
        say_raw_is_at(&mut s, *id, path);
    }

    let s = reopen(s, &lib);
    assert_eq!(raw_of(&s, noted), raws[0]);
    assert_eq!(raw_of(&s, unnoted), raws[1]);
    assert_eq!(raw_of(&s, renamed), recorded[2], "nothing says that it is that raw");
    assert_eq!(raw_of(&s, changed), recorded[3], "another file has its name");
    assert_eq!(raw_of(&s, there), recorded[4], "it is where the catalog says");
    assert!(s.undo.is_empty());
    let s = reopen(s, &lib);
    assert_eq!(raw_of(&s, noted), raws[0]);
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

/// A library with a few developed raws, `n` of them, each referenced where it is.
fn library_with(tag: &str, n: usize) -> (Session, PathBuf, PathBuf, Vec<PhotoId>) {
    let root = temp_dir(tag);
    let lib = root.join("Lib");
    let mut s = open(&lib);
    let ids = (1..=n).map(|i| developed(&mut s, &root, &raw_in(&root.join("raws"), &format!("DSC_{i:04}.cr3")), "add")).collect();
    (s, root, lib, ids)
}

/// Card #1131: the DNG a host's development became goes when the library opens after its photo was deleted for good, with the
/// folder it was in. Not before: undo still brings the photo back. The raw stays, as every original does, and so does whatever else is
/// in the Derived folder.
#[test]
fn the_dng_of_a_photo_deleted_for_good_goes_when_the_library_opens() {
    let (mut s, root, lib, ids) = library_with("stand-in-leftover", 2);
    let derived = lib.join("Derived");
    let [gone, stays] = [dng_of(&s, ids[0]), dng_of(&s, ids[1])];
    let sidecar = gone.with_extension("xmp");
    std::fs::write(&sidecar, "<xmp/>").unwrap();
    // left behind by an earlier build; and what the library didn't put there
    let old = derived.join("00112233aabbccdd").join("DSC_9999.dng");
    let theirs = [
        derived.join("00112233aabbccdd").join("notes.txt"),
        derived.join("loose.dng"),
        derived.join("Mine").join("DSC_1.dng"),
        derived.join("0123").join("deeper").join("DSC_2.dng"),
        lib.join("Originals").join("00112233aabbccdd").join("DSC_3.dng"),
    ];
    for f in theirs.iter().chain([&old]) {
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "x").unwrap();
    }

    s.execute("photo.delete", &json!({"ids": [ids[0].0]})).unwrap();
    delete_for_good(&mut s, ids[0]);
    assert!(gone.is_file(), "undo may bring the photo back");
    undo(&mut s);
    assert!(s.render_now(ids[0], 32, 32).is_ok(), "it does, and the photo is shown from it");
    s.execute("edit.redo", &json!({})).unwrap();

    let s = reopen(s, &lib);
    assert!(s.catalog.photo(ids[0]).is_none());
    assert!(!gone.exists() && !sidecar.exists() && !gone.parent().unwrap().exists(), "{:?}", walk(&derived));
    assert!(!old.exists(), "an older leftover goes too");
    assert!(stays.is_file() && dng_of(&s, ids[1]) == stays);
    for f in &theirs {
        assert!(f.is_file(), "{}", f.display());
    }
    for name in ["DSC_0001.cr3", "DSC_0002.cr3"] {
        assert_eq!(std::fs::read(root.join("raws").join(name)).unwrap(), raw_bytes(name), "the raw stays");
    }
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

/// Whatever photo needs it keeps a DNG: one in Recently Deleted, a virtual copy, one whose path names the library's folder of another
/// device or system.
#[test]
fn a_dng_a_photo_needs_stays() {
    let (mut s, root, lib, ids) = library_with("stand-in-needed", 4);
    let dngs: Vec<PathBuf> = ids.iter().map(|id| dng_of(&s, *id)).collect();
    s.execute("photo.delete", &json!({"ids": [ids[0].0]})).unwrap();
    // the photo goes, its virtual copy stays
    s.execute("photo.virtualCopy", &json!({"ids": [ids[1].0]})).unwrap();
    let copy = s.catalog.photos().find(|p| p.copy_of == Some(ids[1])).unwrap().id;
    s.apply_quiet(Op::RemovePhoto { id: ids[1] }).unwrap();
    assert_eq!(dng_of(&s, copy), dngs[1]);
    // the library's folder has another path in the catalog, and it is not known to have moved
    let rest = |dng: &Path, sep: &str| {
        dng.strip_prefix(&lib).unwrap().components().map(|c| c.as_os_str().to_string_lossy().to_uppercase()).collect::<Vec<_>>().join(sep)
    };
    let elsewhere = [format!("/Volumes/Photos/Lib/{}", rest(&dngs[2], "/")), format!("P:\\Lib\\{}", rest(&dngs[3], "\\"))];
    for (id, path) in ids[2..].iter().zip(elsewhere) {
        let (file_name, format) = (photo(&s, *id).file_name.clone(), Some(photo(&s, *id).format.clone()));
        s.apply_quiet(Op::Relink { id: *id, file_name, source: Source::File { path }, format, kind: None, converted_from: None }).unwrap();
    }
    let s = reopen(s, &lib);
    for (dng, why) in dngs.iter().zip(["in Recently Deleted", "a virtual copy", "another path", "another system's path"]) {
        assert!(dng.is_file(), "{why}");
    }
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

/// A library that can't say for sure which photos it has removes nothing: one found damaged, one another program may have open, an
/// empty one, one just made in a folder that has DNGs.
#[test]
fn nothing_goes_from_a_library_that_can_t_be_sure() {
    let (mut s, root, lib, ids) = library_with("stand-in-unsure", 2);
    let dng = dng_of(&s, ids[0]);
    delete_for_good(&mut s, ids[0]);
    s.persist().unwrap();
    drop(s);

    // open without protection against a second program
    std::fs::remove_file(lib.join("catalog.lock")).unwrap();
    std::fs::create_dir(lib.join("catalog.lock")).unwrap();
    let s = open(&lib);
    assert!(dng.is_file(), "not locked");
    drop(s);
    std::fs::remove_dir_all(lib.join("catalog.lock")).unwrap();

    // a damaged log
    let log = lib.join("catalog.log");
    let more = |id: u64| lightcraft_catalog::journal::encode_record(1_000_000 + id, &Op::SetRating { id: PhotoId(id), rating: 3 });
    let mut lines = std::fs::read_to_string(&log).unwrap_or_default();
    lines.push_str("not a record\n");
    lines.push_str(&more(ids[1].0));
    lines.push('\n');
    std::fs::write(&log, lines).unwrap();
    let s = open(&lib);
    assert!(s.library.as_ref().unwrap().report.damaged.is_some(), "{:?}", s.library.as_ref().unwrap().report);
    assert!(dng.is_file(), "damaged");
    drop(s);

    // the catalog is gone: a new library is made around the DNGs, and it stays empty
    for name in ["catalog.snap", "catalog.log"] {
        std::fs::rename(lib.join(name), root.join(name)).unwrap();
    }
    let s = open(&lib);
    assert!(s.library.as_ref().unwrap().report.created && s.catalog.photos().next().is_none());
    let s = reopen(s, &lib);
    assert!(dng.is_file() && dng_exists_beside(&lib, &dng), "an empty library");
    drop(s);

    // the catalog is back: now it is sure
    for name in ["catalog.snap", "catalog.log"] {
        std::fs::rename(root.join(name), lib.join(name)).unwrap();
    }
    let s = open(&lib);
    assert!(!dng.exists());
    assert!(dng_of(&s, ids[1]).is_file());
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

/// Whether the library in `lib` has another DNG than `dng`.
fn dng_exists_beside(lib: &Path, dng: &Path) -> bool {
    walk(&lib.join("Derived")).iter().any(|f| f != dng)
}

/// The catalog's safety copy (kept when the server's library joins or replaces this one, and on signing out) opens as the library that
/// was: the DNGs it may name stay. One made since can't be in it, and goes.
#[test]
fn a_dng_older_than_a_safety_copy_stays() {
    let (mut s, root, lib, ids) = library_with("stand-in-safety-copy", 3);
    let dngs: Vec<PathBuf> = ids.iter().map(|id| dng_of(&s, *id)).collect();
    let copy = lib.join("catalog-before-sync-2026-12-01T10-00-00.snap");
    std::fs::write(&copy, "a copy").unwrap();
    let hours = |n: u64| SystemTime::now() - Duration::from_secs(n * 3600);
    let made = |f: &Path, at: SystemTime| std::fs::File::options().write(true).open(f).unwrap().set_modified(at).unwrap();
    made(&dngs[0], hours(3));
    made(&copy, hours(2));
    made(&dngs[1], hours(1));
    for id in &ids[..2] {
        delete_for_good(&mut s, *id);
    }
    let s = reopen(s, &lib);
    assert!(dngs[0].is_file(), "the copy may name it");
    assert!(!dngs[1].exists(), "made after the copy");
    drop(s);
    std::fs::remove_file(&copy).unwrap();
    let s = open(&lib);
    assert!(!dngs[0].exists() && dngs[2].is_file(), "without the copy nothing needs it");
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

/// Two photos of one raw have their DNGs in one folder: they stay until both photos are gone.
#[test]
fn the_dngs_of_two_photos_of_one_raw_go_with_the_last() {
    let (mut s, root, lib, ids) = library_with("stand-in-two", 2);
    let first = dng_of(&s, ids[0]);
    let second = first.with_file_name("DSC_0001-2.dng");
    std::fs::copy(&first, &second).unwrap();
    // (a twin, on the second DNG)
    let twin = s.catalog.alloc_photo_id();
    let mut p = photo(&s, ids[0]).clone();
    (p.id, p.source) = (twin, Source::File { path: second.to_string_lossy().to_string() });
    s.apply_quiet(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    delete_for_good(&mut s, ids[0]);
    let mut s = reopen(s, &lib);
    assert!(first.is_file() && second.is_file());
    delete_for_good(&mut s, twin);
    let s = reopen(s, &lib);
    assert!(!first.exists() && !second.exists());
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

/// Empty Recently Deleted lists the files that stay on disk: for a developed raw that is the raw, not the library's DNG, and not one
/// another photo has.
#[test]
fn empty_recently_deleted_names_the_raw() {
    let (mut s, root, _lib, ids) = library_with("stand-in-kept-paths", 3);
    let raw = |i: usize| root.join("raws").join(format!("DSC_{i:04}.cr3")).to_string_lossy().to_string();
    // another photo is the second raw itself
    let other = s.catalog.alloc_photo_id();
    let p = Photo::new(other, Source::File { path: raw(2) }, "DSC_0002.cr3", "CR3", 96, 64, "2026-01-01T10:00:00");
    s.apply_quiet(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    s.execute("photo.delete", &json!({"ids": [ids[0].0, ids[1].0]})).unwrap();
    let r = s.execute("library.emptyRecentlyDeleted", &json!({})).unwrap();
    assert_eq!(r, json!({"deleted": 2, "filesKept": 1, "keptPaths": [raw(1)]}));
    // the other way round: a photo of the raw goes, a developed one keeps it
    let own = s.catalog.alloc_photo_id();
    let p = Photo::new(own, Source::File { path: raw(3) }, "DSC_0003.cr3", "CR3", 96, 64, "2026-01-01T10:00:00");
    s.apply_quiet(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    s.execute("photo.delete", &json!({"ids": [own.0]})).unwrap();
    let r = s.execute("library.emptyRecentlyDeleted", &json!({})).unwrap();
    assert_eq!((&r["deleted"], &r["keptPaths"]), (&json!(1), &Value::Array(vec![])), "{r}");
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}
