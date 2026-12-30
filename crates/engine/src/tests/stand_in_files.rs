//! The files of a raw a host's decoder developed (`photo.attachDecoded`): the raw follows a library that moved (card #1135).

use std::path::{Path, PathBuf};

use lightcraft_catalog::{Op, Photo, PhotoId, Source};
use serde_json::json;

use crate::Session;
use crate::cmd::stand_in::tests::{develop, forget_note, raw_bytes};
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
