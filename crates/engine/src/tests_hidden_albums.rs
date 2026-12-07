//! Hidden albums and albums left out of All Photos, through the commands: a hidden album's photos leave the library
//! until Hidden is unlocked and are in All Hidden, the album can be opened only while Hidden is unlocked (and keeps it
//! unlocked), a left-out album's photos leave All Photos only, and smart albums take neither.

use serde_json::json;

use crate::{ErrorKind, LibrarySource, Session};

/// An album of the first `n` photos of All Photos.
fn album_of(s: &mut Session, name: &str, n: usize) -> (u64, Vec<lightcraft_catalog::PhotoId>) {
    let mut photos: Vec<_> = s.visible().iter().take(n).copied().collect();
    photos.sort();
    let id = s.execute("album.create", &json!({"name": name})).unwrap()["id"].as_u64().unwrap();
    let ids: Vec<u64> = photos.iter().map(|p| p.0).collect();
    s.execute("album.addPhotos", &json!({"id": id, "ids": ids})).unwrap();
    (id, photos)
}

fn stats(s: &mut Session) -> serde_json::Value {
    s.execute("catalog.stats", &json!({"counts": true})).unwrap()
}

#[test]
fn a_hidden_album_s_photos_show_only_under_hidden() {
    let mut s = Session::with_demo();
    let total = s.visible().len();
    let (trip, photos) = album_of(&mut s, "Trip", 2);
    s.execute("hidden.setPassword", &json!({"password": "1234"})).unwrap();
    s.execute("hidden.lock", &json!({})).unwrap();
    s.execute("album.setHidden", &json!({"id": trip, "hidden": true})).unwrap();

    assert_eq!(s.visible().len(), total - 2, "All Photos");
    assert!(photos.iter().all(|p| !s.visible().contains(p)));
    assert_eq!(stats(&mut s)["photos"], total - 2);
    let listed = s.execute("albums.list", &json!({})).unwrap();
    let row = listed.as_array().unwrap().iter().find(|a| a["id"] == trip).unwrap().clone();
    assert_eq!((row["hidden"].clone(), row["inHidden"].clone()), (json!(true), json!(true)), "{row}");

    // locked: the album can't be opened
    let e = s.execute("library.source", &json!({"kind": "album", "id": trip})).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Locked, "{e}");

    // All Hidden lists them; opening the album from Hidden keeps Hidden unlocked
    s.execute("hidden.unlock", &json!({"password": "1234"})).unwrap();
    s.execute("library.source", &json!({"kind": "hidden"})).unwrap();
    let mut all_hidden = s.visible().to_vec();
    all_hidden.sort();
    assert_eq!(all_hidden, photos);
    assert_eq!(s.execute("hidden.status", &json!({})).unwrap()["count"], 2);
    s.execute("library.source", &json!({"kind": "album", "id": trip})).unwrap();
    assert!(s.hidden.unlocked());
    assert_eq!(s.visible().len(), 2, "the album shows its photos");

    // leaving for All Photos locks it; Unhide puts everything back
    s.execute("library.source", &json!({"kind": "all"})).unwrap();
    assert!(!s.hidden.unlocked());
    s.execute("album.setHidden", &json!({"id": trip, "hidden": false})).unwrap();
    assert_eq!(s.visible().len(), total);
    s.execute("library.source", &json!({"kind": "album", "id": trip})).unwrap();
    assert_eq!(s.visible().len(), 2);
}

#[test]
fn hiding_the_album_on_screen_leaves_it_while_hidden_is_locked() {
    let mut s = Session::with_demo();
    let (trip, _) = album_of(&mut s, "Trip", 1);
    s.execute("library.source", &json!({"kind": "album", "id": trip})).unwrap();
    s.execute("album.setHidden", &json!({"id": trip, "hidden": true})).unwrap();
    assert_eq!(s.source, LibrarySource::All);
    // and undo brings it back
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(!s.catalog.album(lightcraft_catalog::AlbumId(trip)).unwrap().hidden);
}

#[test]
fn a_left_out_album_s_photos_leave_all_photos_only() {
    let mut s = Session::with_demo();
    let total = s.visible().len();
    let (receipts, photos) = album_of(&mut s, "Receipts", 3);
    s.execute("album.setLeftOut", &json!({"id": receipts, "leftOut": true})).unwrap();
    assert_eq!(s.visible().len(), total - 3, "All Photos");
    let st = stats(&mut s);
    assert_eq!((st["photos"].clone(), st["allPhotos"].clone()), (json!(total), json!(total - 3)));
    s.execute("library.source", &json!({"kind": "album", "id": receipts})).unwrap();
    assert_eq!(s.visible().len(), 3, "the album keeps them");
    s.execute("library.source", &json!({"kind": "picks"})).unwrap();
    s.execute("library.source", &json!({"kind": "all"})).unwrap();
    assert!(photos.iter().all(|p| !s.visible().contains(p)));
    s.execute("album.setLeftOut", &json!({"id": receipts, "leftOut": false})).unwrap();
    assert_eq!(s.visible().len(), total);
}

#[test]
fn a_smart_album_is_neither_hidden_nor_left_out() {
    let mut s = Session::with_demo();
    let id = s.execute("album.createSmart", &json!({"name": "Fives", "rules": {"rating": 5}})).unwrap()["id"].as_u64().unwrap();
    for (cmd, key) in [("album.setHidden", "hidden"), ("album.setLeftOut", "leftOut")] {
        let e = s.execute(cmd, &json!({"id": id, key: true})).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::BadParams, "{cmd}: {e}");
    }
    assert!(s.execute("album.setHidden", &json!({"id": 999_999, "hidden": true})).is_err(), "no such album");
    assert!(s.execute("album.setHidden", &json!({"id": id})).is_err(), "no value");
}
