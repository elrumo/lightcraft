//! Disk Space: the library's import copies, which of them the server has, and making a photo the server's again so its
//! file can be removed.

use super::*;

/// A device that copied two photos into its library and uploaded them.
fn device_with_import_copies(tag: &str) -> (Fake, Session, PathBuf, Vec<PhotoId>) {
    let mut f = Fake::new();
    let root = temp_dir(tag);
    write_png(&root.join("in/a.png"), 1);
    write_png(&root.join("in/b.png"), 2);
    let mut a = open(&root.join("a"));
    a.execute("library.import", &json!({"paths": [root.join("in").to_string_lossy()], "mode": "copy"})).unwrap();
    let mut ids: Vec<PhotoId> = a.catalog.photos().map(|p| p.id).collect();
    ids.sort();
    assert_eq!(ids.len(), 2);
    sign_in(&mut a);
    let st = sync(&mut a, &mut f);
    assert_eq!(st["state"], "idle", "{st}");
    (f, a, root, ids)
}

fn category(report: &Value, id: &str) -> Value {
    report["categories"].as_array().unwrap().iter().find(|c| c["id"] == id).cloned().unwrap_or(Value::Null)
}

fn path_of(s: &Session, id: PhotoId) -> String {
    let Source::File { path } = &s.catalog.photo(id).unwrap().source else { panic!("a file") };
    path.clone()
}

#[test]
fn copies_the_server_has_are_listed_and_a_released_photo_is_read_from_the_server() {
    let (_f, mut a, root, ids) = device_with_import_copies("release");
    let report = a.execute("library.diskReport", &json!({})).unwrap();
    assert_eq!(category(&report, "originalsOnServer")["files"], json!(2), "{report}");
    assert_eq!(category(&report, "originalsUnsent")["files"], json!(0));
    assert_eq!(report["signedIn"], json!(true));
    let list = a.execute("library.releasable", &json!({})).unwrap();
    assert_eq!(list["total"]["count"], json!(2));
    assert_eq!(list["photos"].as_array().unwrap().len(), 2);

    let file = path_of(&a, ids[0]);
    let r = a.execute("library.release", &json!({"ids": [ids[0].0, ids[0].0]})).unwrap();
    assert_eq!(r["released"].as_array().unwrap().len(), 1, "a photo named twice is released once: {r}");
    assert_eq!(r["released"][0]["path"], json!(file));
    assert!(Path::new(&file).exists(), "the caller removes the file, after the photo is relinked");
    // it is the server's now: a remote photo, not a missing one
    assert!(is_remote(a.catalog.photo(ids[0]).unwrap()));
    std::fs::remove_file(&file).unwrap();
    assert!(crate::cmd::missing::missing(&a).is_empty());
    let list = a.execute("library.releasable", &json!({})).unwrap();
    assert_eq!(list["total"]["count"], json!(1), "the other one is still listed");
    // (asked for again, it has no file in the Originals folder any more)
    let again = a.execute("library.release", &json!({"ids": [ids[0].0]})).unwrap();
    assert_eq!(again["released"], json!([]));
    assert_eq!(again["skipped"][0]["reason"], json!("its file is not in the library's Originals folder"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_file_the_server_may_not_have_is_never_named_for_removal() {
    let (_f, mut a, root, ids) = device_with_import_copies("release-safe");
    // the server's record of the first is gone: its file is the only copy as far as this device knows
    let key = blob_key(a.catalog.photo(ids[0]).unwrap()).unwrap();
    a.sync.as_mut().unwrap().uploaded.remove(&key);
    // the second changed since the library read it
    let second = path_of(&a, ids[1]);
    std::fs::OpenOptions::new().write(true).open(&second).unwrap().set_len(3).unwrap();
    let r = a.execute("library.release", &json!({"ids": [ids[0].0, ids[1].0, 999_999]})).unwrap();
    assert_eq!(r["released"], json!([]), "{r}");
    let reasons: Vec<&str> = r["skipped"].as_array().unwrap().iter().filter_map(|v| v["reason"].as_str()).collect();
    assert_eq!(reasons, ["the server does not have its original yet", "its file changed since it was added", "no such photo"]);
    assert!(Path::new(&path_of(&a, ids[0])).exists() && !is_remote(a.catalog.photo(ids[0]).unwrap()));
    let report = a.execute("library.diskReport", &json!({})).unwrap();
    assert_eq!(category(&report, "originalsUnsent")["files"], json!(1), "the first counts as not sent: {report}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_library_that_is_signed_out_releases_nothing() {
    let (_f, mut a, root, ids) = device_with_import_copies("release-signed-out");
    a.sync.as_mut().unwrap().config.token.clear();
    let e = a.execute("library.release", &json!({"ids": [ids[0].0]})).unwrap_err();
    assert!(e.to_string().contains("sign in"), "{e}");
    assert!(Path::new(&path_of(&a, ids[0])).exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn thumbnails_and_previews_are_cleared_and_other_files_stay() {
    let (_f, mut a, root, _ids) = device_with_import_copies("clear-space");
    let thumbs = a.thumb_cache_dir().unwrap();
    std::fs::create_dir_all(thumbs.join("ab")).unwrap();
    std::fs::write(thumbs.join("ab").join("t.jpg"), [0u8; 40]).unwrap();
    let r = a.execute("library.clearSpace", &json!({"what": "thumbnails"})).unwrap();
    assert_eq!(r, json!({"removed": 1, "bytes": 40, "failed": 0}));
    let previews = a.local_dirs().unwrap().previews;
    std::fs::create_dir_all(&previews).unwrap();
    std::fs::write(previews.join("x.lcsp"), [0u8; 7]).unwrap();
    std::fs::write(previews.join("keep.txt"), [0u8; 9]).unwrap();
    let r = a.execute("library.clearSpace", &json!({"what": "previews"})).unwrap();
    // (the synced photos' own previews are in that folder too)
    assert!(r["removed"].as_u64() >= Some(1) && r["failed"] == json!(0), "{r}");
    assert!(!previews.join("x.lcsp").exists());
    assert!(previews.join("keep.txt").exists());
    let _ = std::fs::remove_dir_all(&root);
}
