//! Downloads that end: every photo kept offline is here in the end or says why it isn't, and the photo on screen comes
//! before everything else that waits.

use super::*;

/// A second device of the first one's library, with an album of both photos.
fn device_with_album(tag: &str, f: &mut Fake) -> (Session, PathBuf, Vec<PhotoId>, u64) {
    let (a, root, ids) = first_device(tag, f);
    drop(a);
    let mut b = open(&root.join("b"));
    sign_in(&mut b);
    sync(&mut b, f);
    b.selection = crate::Selection { ids: ids.clone(), ..Default::default() };
    let album = b.execute("album.create", &json!({"name": "Trip", "addSelected": true})).unwrap()["id"].as_u64().unwrap();
    b.selection = crate::Selection::default();
    sync(&mut b, f);
    (b, root, ids, album)
}

fn key_of(s: &Session, id: PhotoId) -> String {
    blob_key(s.catalog.photo(id).unwrap()).unwrap()
}

/// What `sync.offline` says of the one album there is.
fn row(s: &mut Session) -> Value {
    s.execute("sync.offline", &json!({})).unwrap()["albums"][0].clone()
}

/// HB-1039: a preview the server was still making when an offline album asked for it was never asked for again: the
/// album said "34 photos left" for ever. It is asked for once the wait is over, without the library changing.
#[test]
fn an_offline_photo_the_server_was_still_making_comes_once_it_is_made() {
    let mut f = Fake::new();
    let (mut b, root, ids, album) = device_with_album("offline-building", &mut f);
    f.building.insert(key_of(&b, ids[0]));
    b.execute("album.makeAvailableOffline", &json!({"id": album, "on": true})).unwrap();
    sync(&mut b, &mut f);
    assert_eq!((row(&mut b)["done"].as_u64(), row(&mut b)["total"].as_u64()), (Some(1), Some(2)));
    // the server makes it; nothing else happens in the library
    f.building.clear();
    b.sync_end_building_waits();
    sync(&mut b, &mut f);
    assert_eq!(row(&mut b)["done"].as_u64(), Some(2), "{:?}", f.requests);
    let _ = std::fs::remove_dir_all(&root);
}

/// HB-1039: an offline album holding only a virtual copy counted the copy and never fetched its file (the plan walked the
/// originals alone), so it stayed one photo short for ever.
#[test]
fn an_offline_albums_virtual_copy_gets_its_file_too() {
    let mut f = Fake::new();
    let (mut b, root, ids, _) = device_with_album("offline-copy", &mut f);
    b.selection = crate::Selection::single(ids[0]);
    b.execute("photo.virtualCopy", &json!({"ids": [ids[0].0]})).unwrap();
    let copy = b.catalog.photos().find(|p| p.copy_of.is_some()).map(|p| p.id).unwrap();
    let album = b.execute("album.create", &json!({"name": "Copies"})).unwrap()["id"].as_u64().unwrap();
    b.execute("album.addPhotos", &json!({"id": album, "ids": [copy.0]})).unwrap();
    b.selection = crate::Selection::default();
    sync(&mut b, &mut f);
    b.execute("album.makeAvailableOffline", &json!({"id": album, "on": true})).unwrap();
    sync(&mut b, &mut f);
    let r = row(&mut b);
    assert_eq!((r["done"].as_u64(), r["total"].as_u64()), (Some(1), Some(1)), "{r} {:?}", f.requests);
    let _ = std::fs::remove_dir_all(&root);
}

/// A server that sends the start of a file and then nothing more, with the connection left open: what a phone sees
/// when it leaves the Wi-Fi a download was running over.
fn silent_server(body: &'static [u8], says: usize) -> String {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let at = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut open = Vec::new();
        for mut c in l.incoming().flatten() {
            let mut asked = [0u8; 4096];
            let _ = c.read(&mut asked);
            let _ = c.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {says}\r\n\r\n").as_bytes());
            let _ = c.write_all(body);
            open.push(c);
        }
    });
    at
}

/// HB-1039, the root of "34 photos left" for hours: a phone that changes networks keeps a connection open that never says
/// another byte, and the transfer waited for it for ever, in one of the four places there are. It gives up once the
/// connection has been quiet for a while, and an original goes on from what had come.
#[test]
fn a_download_whose_connection_goes_quiet_gives_up_and_keeps_what_came() {
    let root = temp_dir("quiet");
    let url = format!("{}/api/blobs/original/{}", silent_server(b"start", 5000), "0".repeat(32));
    let dest = root.join("o/a.cr3").to_string_lossy().to_string();
    let t = Task::Http { id: u64::MAX, method: "GET", url, token: "t".into(), body: Body::Empty, save_to: Some(dest.clone()) };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(crate::cloud_sync::run_quiet(&t, Duration::from_millis(300))));
    let d = rx.recv_timeout(Duration::from_secs(20)).expect("still waiting: the transfer never ends");
    assert_eq!(d.status, 0);
    assert!(d.body.contains("timeout"), "{}", d.body);
    assert_eq!(std::fs::read(format!("{dest}.part")).unwrap(), b"start");
    let _ = std::fs::remove_dir_all(&root);
}

/// A second device of a library of `n` photos, which has none of their files.
fn device_of(tag: &str, n: u8, f: &mut Fake) -> (Session, PathBuf, Vec<PhotoId>) {
    let root = temp_dir(tag);
    for i in 0..n {
        write_png(&root.join(format!("in/p{i:02}.png")), i + 1);
    }
    let mut a = open(&root.join("a"));
    a.execute("library.import", &json!({"paths": [root.join("in").to_string_lossy()]})).unwrap();
    sign_in(&mut a);
    assert_eq!(sync(&mut a, f)["state"], "idle");
    drop(a);
    let mut b = open(&root.join("b"));
    sign_in(&mut b);
    sync(&mut b, f);
    let mut ids: Vec<PhotoId> = b.catalog.photos().map(|p| p.id).collect();
    ids.sort_by_key(|id| b.catalog.photo(*id).unwrap().file_name.clone());
    assert_eq!(ids.len(), usize::from(n));
    (b, root, ids)
}

/// The photo files `tasks` ask for: `smart 3` for the smart preview of `ids[3]`.
fn asked(s: &Session, ids: &[PhotoId], tasks: &[Task]) -> Vec<String> {
    let at = |key: &str| ids.iter().position(|id| key_of(s, *id) == key).unwrap();
    tasks
        .iter()
        .filter_map(|t| match t {
            Task::Http { url, .. } => url.split_once("/api/blobs/").and_then(|(_, rest)| rest.split_once('/')),
            Task::Proxies { .. } => None,
        })
        .map(|(kind, key)| format!("{kind} {}", at(key)))
        .collect()
}

fn blobs(tasks: Vec<Task>) -> Vec<Task> {
    tasks.into_iter().filter(|t| matches!(t, Task::Http { url, .. } if url.contains("/api/blobs/"))).collect()
}

fn offline_all(s: &mut Session, ids: &[PhotoId], originals: bool) {
    let ids: Vec<u64> = ids.iter().map(|id| id.0).collect();
    s.execute("photo.makeAvailableOffline", &json!({"ids": ids, "on": true, "originals": originals})).unwrap();
}

/// HB-1027: with a long line waiting and every place taken by transfers that don't end, the photo just opened is asked for
/// at once: something to show first, then its smart preview, then its original. The photos beside it come next, then the
/// line; closing it gives its place back.
#[test]
fn the_opened_photo_is_fetched_before_everything_that_waits() {
    let mut f = Fake::new();
    let (mut b, root, ids) = device_of("open-first", 12, &mut f);
    offline_all(&mut b, &ids, false);
    let mut held = blobs(b.sync_tasks());
    assert_eq!(held.len(), 4, "four places: {:?}", asked(&b, &ids, &held));
    assert!(blobs(b.sync_tasks()).is_empty(), "the rest waits");

    b.selection = crate::Selection::single(ids[9]);
    b.execute("sync.opened", &json!({"id": ids[9].0, "near": [ids[10].0, ids[8].0]})).unwrap();
    assert_eq!(b.sync_preview_status(ids[9]), Some(json!({"state": "coming"})));
    let now = blobs(b.sync_tasks());
    assert_eq!(asked(&b, &ids, &now), ["mini 9", "smart 9"], "at once, though no other transfer has ended");
    // a place comes free while its preview is on its way: the line waits for it
    let d = f.handle(&held.remove(0));
    b.sync_done(d);
    assert!(blobs(b.sync_tasks()).is_empty(), "nothing starts beside the preview being waited for");
    for t in now {
        let d = f.handle(&t);
        b.sync_done(d);
    }
    assert_eq!(b.sync_preview_status(ids[9]), None, "there is something to show");
    let next = blobs(b.sync_tasks());
    assert_eq!(asked(&b, &ids, &next), ["original 9"], "then what it is edited from, in the place that was its own");
    // the photos beside it, the next page first, before the line
    held.extend(next);
    assert!(blobs(b.sync_tasks()).is_empty(), "every place is taken again");
    let d = f.handle(&held.remove(0));
    b.sync_done(d);
    let near = blobs(b.sync_tasks());
    assert_eq!(asked(&b, &ids, &near), ["smart 10"]);
    held.extend(near);
    let d = f.handle(&held.remove(0));
    b.sync_done(d);
    let near = blobs(b.sync_tasks());
    assert_eq!(asked(&b, &ids, &near), ["smart 8"]);
    held.extend(near);
    // closed: the next free place goes to the line
    b.execute("sync.opened", &json!({"id": null})).unwrap();
    let place = held.iter().position(|t| asked(&b, &ids, std::slice::from_ref(t)) == ["original 9"]).unwrap();
    let d = f.handle(&held.remove(place));
    b.sync_done(d);
    let line = blobs(b.sync_tasks());
    assert_eq!(asked(&b, &ids, &line), ["smart 4"], "the line goes on where it was");
    let _ = std::fs::remove_dir_all(&root);
}

/// Paging through photos while big originals fill every place: each photo opened is asked for at once, a big download
/// stopping for it (and going on later: it didn't fail).
#[test]
fn a_big_download_makes_room_for_the_opened_photo_and_goes_on_later() {
    let mut f = Fake::new();
    let (mut b, root, ids) = device_of("open-room", 9, &mut f);
    // the smart previews are here, their originals are on their way and don't end
    offline_all(&mut b, &ids[..6], false);
    sync(&mut b, &mut f);
    offline_all(&mut b, &ids[..6], true);
    let mut held = blobs(b.sync_tasks());
    assert_eq!(asked(&b, &ids, &held).iter().filter(|a| a.starts_with("original")).count(), 4);
    for (page, photo) in [(0, 6), (1, 7), (2, 8)] {
        b.execute("sync.opened", &json!({"id": ids[photo].0})).unwrap();
        let now = blobs(b.sync_tasks());
        assert_eq!(asked(&b, &ids, &now), [format!("mini {photo}"), format!("smart {photo}")], "page {page}");
        held.extend(now);
    }
    // the ones stopped end as a transfer that is stopped does; the others arrive
    let stopped: Vec<u64> = held.iter().map(Task::id).filter(|id| b.sync_state().unwrap().stopping.contains(id)).collect();
    assert_eq!(stopped.len(), 4, "two places for the open photo, then one stopped for each file");
    for t in held {
        let d = if stopped.contains(&t.id()) { Done::failed(t.id(), "stopped") } else { f.handle(&t) };
        b.sync_done(d);
    }
    let t = b.sync_transfers();
    assert_eq!((t.failing, t.error), (0, None), "stopping is no failure");
    sync(&mut b, &mut f);
    assert!(ids[..6].iter().all(|id| here(&b, *id)), "the originals all came in the end");
    let _ = std::fs::remove_dir_all(&root);
}

/// A photo opened that can't come says why instead of "on its way", and opening it asks again at once.
#[test]
fn the_opened_photos_screen_says_why_nothing_comes() {
    let mut f = Fake::new();
    let (mut b, root, ids) = device_of("open-why", 4, &mut f);
    let state = |b: &Session, i: usize| b.sync_preview_status(ids[i]).map(|v| v["state"].as_str().unwrap().to_string());
    // the server is making the first one's, and the device that has the third never sent it
    f.building.insert(key_of(&b, ids[0]));
    f.unmakeable.insert(key_of(&b, ids[1]));
    for kind in ["original", "smart", "mini"] {
        f.blobs.remove(&(kind.to_string(), key_of(&b, ids[2])));
    }
    for (i, says) in [(0, "building"), (2, "notUploaded")] {
        b.selection = crate::Selection::single(ids[i]);
        sync(&mut b, &mut f);
        assert_eq!(state(&b, i).as_deref(), Some(says));
    }
    // it can't make the second's: the photo's original comes instead, and this device draws it
    b.selection = crate::Selection::single(ids[1]);
    sync(&mut b, &mut f);
    assert!(here(&b, ids[1]) && state(&b, 1).is_none());
    // it is there now: opened again, it is asked for without waiting its minute out
    f.building.clear();
    b.selection = crate::Selection::single(ids[0]);
    for t in b.sync_tasks() {
        let d = f.handle(&t);
        b.sync_done(d);
    }
    assert_eq!(state(&b, 0), None);
    // no network: the photo says so, and the next one opened tries at once
    f.down = true;
    b.selection = crate::Selection::single(ids[3]);
    sync(&mut b, &mut f);
    assert_eq!(state(&b, 3).as_deref(), Some("offline"));
    b.execute("sync.pause", &json!({"on": true})).unwrap();
    assert_eq!(state(&b, 3).as_deref(), Some("paused"));
    b.execute("sync.pause", &json!({"on": false})).unwrap();
    f.down = false;
    sync(&mut b, &mut f);
    assert_eq!(state(&b, 3), None);
    let _ = std::fs::remove_dir_all(&root);
}

/// HB-1039: every photo of an offline album ends as here or with a reason; the reasons are counted and listed, asked for
/// again less and less often, and at once with Retry.
#[test]
fn every_offline_photo_is_here_or_says_why_not() {
    let mut f = Fake::new();
    let (mut b, root, ids) = device_of("offline-why", 5, &mut f);
    let album = b.execute("album.create", &json!({"name": "Trip"})).unwrap()["id"].as_u64().unwrap();
    b.execute("album.addPhotos", &json!({"id": album, "ids": ids.iter().map(|i| i.0).collect::<Vec<_>>()})).unwrap();
    sync(&mut b, &mut f);
    f.building.insert(key_of(&b, ids[1]));
    f.unmakeable.insert(key_of(&b, ids[2]));
    for kind in ["original", "smart", "mini"] {
        f.blobs.remove(&(kind.to_string(), key_of(&b, ids[3])));
    }
    b.execute("album.makeAvailableOffline", &json!({"id": album, "on": true})).unwrap();
    sync(&mut b, &mut f);
    let r = row(&mut b);
    assert_eq!((r["total"].as_u64(), r["done"].as_u64()), (Some(5), Some(2)), "{r}");
    assert_eq!((&r["building"], &r["cantPreview"], &r["notUploaded"]), (&json!(1), &json!(1), &json!(1)), "{r}");
    assert_eq!((&r["downloading"], &r["queued"], &r["failed"]), (&json!(0), &json!(0), &json!(0)), "{r}");
    let list = b.execute("sync.offlineItems", &json!({"album": album})).unwrap();
    assert_eq!(list["total"], 3, "{list}");
    let said = |id: PhotoId| list["items"].as_array().unwrap().iter().find(|i| i["id"] == id.0).unwrap().clone();
    let stages: Vec<&str> = list["items"].as_array().unwrap().iter().map(|i| i["stage"].as_str().unwrap()).collect();
    assert_eq!(stages, ["cantPreview", "notUploaded", "building"], "those that need someone first");
    assert_eq!(said(ids[3])["stage"], "notUploaded");
    assert!(said(ids[3])["error"].as_str().unwrap().contains("not here"), "{list}");
    // the device that has it sends it: Retry asks now, not in a minute
    f.unmakeable.clear();
    f.building.clear();
    let (smart, mini) = (root.join("s").to_string_lossy().to_string(), root.join("m").to_string_lossy().to_string());
    crate::cloud_sync::build_proxies(&root.join("in/p03.png").to_string_lossy(), &smart, &mini, None).unwrap();
    f.blobs.insert(("smart".into(), key_of(&b, ids[3])), std::fs::read(&smart).unwrap());
    let before = f.requests.len();
    for t in b.sync_tasks() {
        let d = f.handle(&t);
        b.sync_done(d);
    }
    assert!(!f.requests[before..].iter().any(|r| r.contains(&key_of(&b, ids[3]))), "it waits its minute");
    assert!(b.execute("sync.offlineRetry", &json!({"album": album})).unwrap()["left"].as_u64().unwrap() >= 1);
    for _ in 0..20 {
        for t in b.sync_tasks() {
            let d = f.handle(&t);
            b.sync_done(d);
        }
    }
    let r = row(&mut b);
    assert_eq!((r["done"].as_u64(), r["notUploaded"].as_u64()), (Some(5), Some(0)), "{r}");
    assert_eq!(b.execute("sync.offlineItems", &json!({"album": album})).unwrap()["total"], 0);
    let _ = std::fs::remove_dir_all(&root);
}

/// An album that keeps its originals isn't done while they are still to come.
#[test]
fn an_album_with_its_originals_is_done_once_they_are_here() {
    let mut f = Fake::new();
    let (mut b, root, _, album) = device_with_album("offline-originals-count", &mut f);
    b.execute("album.makeAvailableOffline", &json!({"id": album, "on": true})).unwrap();
    sync(&mut b, &mut f);
    assert_eq!(row(&mut b)["done"], 2, "smart previews only: all here");
    b.execute("album.makeAvailableOffline", &json!({"id": album, "on": true, "originals": true})).unwrap();
    let r = row(&mut b);
    assert_eq!((r["done"].as_u64(), r["queued"].as_u64(), r["originals"].as_bool()), (Some(0), Some(2), Some(true)), "{r}");
    assert!(r["leftBytes"].as_u64().unwrap() > 0, "what is still to come weighs something: {r}");
    let _held = b.sync_tasks();
    assert_eq!(row(&mut b)["downloading"], 2);
    b.close_library().unwrap();
    drop(b);
    let mut b = open(&root.join("b"));
    sync(&mut b, &mut f);
    assert_eq!(row(&mut b)["done"], 2);
    let _ = std::fs::remove_dir_all(&root);
}

/// Paused, an album asks for nothing and its transfers under way stop; it stays paused after a restart, and goes on when
/// told to. Another album isn't held up.
#[test]
fn a_paused_album_waits_across_a_restart_and_goes_on() {
    let mut f = Fake::new();
    let (mut b, root, ids) = device_of("offline-pause", 4, &mut f);
    let album = |b: &mut Session, name: &str, ids: &[PhotoId]| {
        let id = b.execute("album.create", &json!({"name": name})).unwrap()["id"].as_u64().unwrap();
        b.execute("album.addPhotos", &json!({"id": id, "ids": ids.iter().map(|i| i.0).collect::<Vec<_>>()})).unwrap();
        id
    };
    let (one, two) = (album(&mut b, "One", &ids[..2]), album(&mut b, "Two", &ids[2..]));
    sync(&mut b, &mut f);
    b.execute("album.makeAvailableOffline", &json!({"id": one, "on": true})).unwrap();
    let held = blobs(b.sync_tasks());
    assert_eq!(held.len(), 2);
    b.execute("sync.offlinePause", &json!({"album": one, "on": true})).unwrap();
    assert_eq!(b.sync_state().unwrap().stopping.len(), 2, "what was on its way stops");
    for t in held {
        b.sync_done(Done::failed(t.id(), "stopped"));
    }
    b.execute("album.makeAvailableOffline", &json!({"id": two, "on": true})).unwrap();
    sync(&mut b, &mut f);
    let rows = |b: &mut Session| b.execute("sync.offline", &json!({})).unwrap()["albums"].clone();
    let r = rows(&mut b);
    assert_eq!((r[0]["done"].as_u64(), r[0]["paused"].as_bool(), r[0]["failed"].as_u64()), (Some(0), Some(true), Some(0)), "{r}");
    assert_eq!((r[1]["done"].as_u64(), r[1]["paused"].as_bool()), (Some(2), Some(false)), "{r}");
    b.close_library().unwrap();
    drop(b);
    let mut b = open(&root.join("b"));
    sync(&mut b, &mut f);
    assert_eq!((rows(&mut b)[0]["done"].as_u64(), rows(&mut b)[0]["paused"].as_bool()), (Some(0), Some(true)));
    // everything at once: resume
    b.execute("sync.offlinePause", &json!({"all": true, "on": false})).unwrap();
    sync(&mut b, &mut f);
    assert_eq!((rows(&mut b)[0]["done"].as_u64(), rows(&mut b)[0]["paused"].as_bool()), (Some(2), Some(false)));
    // (bad parameters are errors)
    assert!(b.execute("sync.offlinePause", &json!({"on": true})).is_err());
    assert!(b.execute("sync.offlinePause", &json!({"album": 999, "on": true})).is_err());
    assert!(b.execute("sync.offlineRemove", &json!({"album": "x"})).is_err());
    assert!(b.execute("sync.offlineRemove", &json!({"album": one, "all": true})).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

/// Remove Offline Copies says what it frees first, then deletes what came from the server: not what another album keeps,
/// not the photo on screen, not an original the server isn't known to have.
#[test]
fn removing_offline_copies_frees_only_what_the_server_has_and_nothing_else_keeps() {
    let mut f = Fake::new();
    let (mut b, root, ids) = device_of("offline-remove", 4, &mut f);
    let a = b.execute("album.create", &json!({"name": "A"})).unwrap()["id"].as_u64().unwrap();
    b.execute("album.addPhotos", &json!({"id": a, "ids": ids.iter().map(|i| i.0).collect::<Vec<_>>()})).unwrap();
    sync(&mut b, &mut f);
    b.execute("album.makeAvailableOffline", &json!({"id": a, "on": true, "originals": true})).unwrap();
    // one is kept by itself as well, one is on screen, and the server isn't known to have the original of another
    offline_all(&mut b, &ids[..1], true);
    sync(&mut b, &mut f);
    assert!(ids.iter().all(|id| here(&b, *id)));
    b.execute("sync.opened", &json!({"id": ids[1].0})).unwrap();
    let key = key_of(&b, ids[2]);
    b.sync.as_mut().unwrap().uploaded.remove(&key);
    let smart = |b: &Session, id: PhotoId| root.join("b/Smart Previews").join(crate::smart::file_name(b.catalog.photo(id).unwrap())).exists();
    let sizes = b.execute("sync.offline", &json!({"sizes": true})).unwrap();
    assert!(sizes["albums"][0]["bytes"].as_u64().unwrap() > sizes["photos"]["bytes"].as_u64().unwrap(), "{sizes}");

    let would = b.execute("sync.offlineRemove", &json!({"album": a, "preview": true})).unwrap();
    assert_eq!((would["photos"].as_u64(), would["files"].as_u64(), would["kept"].as_u64()), (Some(1), Some(2), Some(1)), "{would}");
    assert!(ids.iter().all(|id| here(&b, *id) && smart(&b, *id)), "nothing went yet");
    assert_eq!(row(&mut b)["done"], 4);

    let did = b.execute("sync.offlineRemove", &json!({"album": a})).unwrap();
    assert_eq!(did, would, "as said");
    assert!(did["bytes"].as_u64().unwrap() > 0);
    assert!(is_remote(b.catalog.photo(ids[3]).unwrap()) && !smart(&b, ids[3]), "gone from this device");
    for i in [0, 1, 2] {
        assert!(here(&b, ids[i]) && smart(&b, ids[i]), "photo {i} stays");
    }
    assert!(b.sync_is_offline(ids[0]) && !b.sync_is_offline(ids[3]));
    assert!(b.sync_state().unwrap().outbox.is_empty(), "nothing is said to the server");
    // the rest: the photo kept by itself
    let r = b.execute("sync.offlineRemove", &json!({"photos": true})).unwrap();
    assert_eq!((r["photos"].as_u64(), r["kept"].as_u64()), (Some(1), Some(0)), "{r}");
    assert!(!here(&b, ids[0]) || is_remote(b.catalog.photo(ids[0]).unwrap()));
    let s = b.execute("sync.offline", &json!({})).unwrap();
    assert_eq!((s["albums"].as_array().unwrap().len(), s["photos"].is_null()), (0, true), "{s}");
    let _ = std::fs::remove_dir_all(&root);
}

/// HB-1034: photos kept offline by themselves, with their originals or not; one an offline album holds too stays until both
/// are off. The library's file of a device that keeps none says nothing of it.
#[test]
fn single_photos_are_kept_offline_beside_albums() {
    let mut f = Fake::new();
    let (mut b, root, ids, album) = device_with_album("offline-single", &mut f);
    let file = || std::fs::read_to_string(root.join("b/sync.json")).unwrap();
    assert!(!file().contains("offlinePhotoOriginals") && !file().contains("offlinePaused") && !file().contains("offlinePhotosPaused"));
    let r = b.execute("photo.makeAvailableOffline", &json!({"ids": [ids[0].0], "on": true})).unwrap();
    assert_eq!(r, json!({"photos": 1, "offline": true, "originals": false, "kept": 0, "own": 0}));
    sync(&mut b, &mut f);
    let photos = |b: &mut Session| b.execute("sync.offline", &json!({})).unwrap()["photos"].clone();
    let p = photos(&mut b);
    assert_eq!((p["total"].as_u64(), p["done"].as_u64(), p["originals"].as_bool()), (Some(1), Some(1), Some(false)), "{p}");
    assert!(!here(&b, ids[0]), "the smart preview only");
    offline_all(&mut b, &ids[..1], true);
    sync(&mut b, &mut f);
    assert!(here(&b, ids[0]) && !here(&b, ids[1]));
    assert_eq!(photos(&mut b)["originals"], true);
    assert_eq!(b.execute("sync.offline", &json!({})).unwrap()["originals"], json!([ids[0].0]));
    // (what each device asks for is its own: nothing goes to the server)
    assert!(b.sync_state().unwrap().outbox.is_empty());
    // the album too: off for the photo leaves it the album's, off again takes it out of the album
    b.execute("album.makeAvailableOffline", &json!({"id": album, "on": true})).unwrap();
    let off = |b: &mut Session| b.execute("photo.makeAvailableOffline", &json!({"ids": [ids[0].0], "on": false})).unwrap()["kept"].clone();
    assert_eq!(off(&mut b), 1, "the album still keeps it");
    assert!(b.sync_is_offline(ids[0]) && b.sync_state().unwrap().config.offline_photo_originals.is_empty());
    assert_eq!(off(&mut b), 0);
    assert!(!b.sync_is_offline(ids[0]) && b.sync_is_offline(ids[1]));
    // it outlives a restart, and the other way round: the album goes, the photo stays
    offline_all(&mut b, &ids[..1], true);
    b.execute("album.makeAvailableOffline", &json!({"id": album, "on": false})).unwrap();
    b.close_library().unwrap();
    drop(b);
    let mut b = open(&root.join("b"));
    assert!(b.sync_is_offline(ids[0]) && !b.sync_is_offline(ids[1]));
    assert_eq!(b.sync_state().unwrap().config.offline_photo_originals, [ids[0]]);
    // a file from before all this opens as it was
    b.close_library().unwrap();
    drop(b);
    let mut v: Value = serde_json::from_str(&file()).unwrap();
    v.as_object_mut().unwrap().remove("offlinePhotoOriginals");
    std::fs::write(root.join("b/sync.json"), v.to_string()).unwrap();
    let mut b = open(&root.join("b"));
    assert!(b.sync_is_offline(ids[0]));
    assert_eq!(photos(&mut b)["originals"], false);
    let _ = std::fs::remove_dir_all(&root);
}

// The photo screen says what it shows in every library: one that isn't synced takes it without an error
#[test]
fn a_local_library_has_nothing_to_fetch_for_the_opened_photo() {
    let mut s = Session::with_demo();
    let id = s.catalog.photos().next().unwrap().id;
    s.execute("sync.opened", &json!({"id": id.0, "near": []})).unwrap();
    s.execute("sync.opened", &json!({"id": null})).unwrap();
    assert_eq!(s.sync_preview_status(id), None);
}

/// The file of photo `id`'s smart preview.
fn smart_file(library: &Path, s: &Session, id: PhotoId) -> PathBuf {
    library.join("Smart Previews").join(crate::smart::synced_file_name(s.catalog.photo(id).unwrap()))
}

/// Make `file` 700 KB big and last used `day` days after 1970.
fn grow_and_age(file: &Path, day: u64) {
    let f = std::fs::OpenOptions::new().write(true).open(file).unwrap();
    f.set_len(700 << 10).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(day * 24 * 3600)).unwrap();
}

/// The smart previews of photos not kept offline stay under their limit: the ones used longest ago go, their photos get a
/// small preview for the grid, and nothing fetches them again until they are opened. What is kept offline or on screen
/// stays, and what is kept offline doesn't count.
#[test]
fn smart_previews_of_photos_not_kept_offline_stay_under_their_limit() {
    let mut f = Fake::new();
    let (mut b, root, ids) = device_of("smart-limit", 5, &mut f);
    let status = |b: &mut Session| b.execute("sync.status", &json!({})).unwrap()["smartBudgetMb"].clone();
    assert_eq!(status(&mut b), json!(crate::cloud_sync::SMART_BUDGET_MB), "a limit is on by default");
    offline_all(&mut b, &ids, false);
    sync(&mut b, &mut f);
    let rest: Vec<u64> = ids[1..].iter().map(|id| id.0).collect();
    b.execute("photo.makeAvailableOffline", &json!({"ids": rest, "on": false})).unwrap();
    let files: Vec<PathBuf> = ids.iter().map(|id| smart_file(&root.join("b"), &b, *id)).collect();
    for (day, file) in files.iter().enumerate() {
        grow_and_age(file, day as u64);
    }
    // photo 0 is kept offline and photo 1 is on screen: the two used longest ago
    b.execute("sync.opened", &json!({"id": ids[1].0})).unwrap();
    sync(&mut b, &mut f);
    let there = || files.iter().map(|p| p.exists()).collect::<Vec<_>>();
    assert_eq!(there(), [true; 5], "far under the default limit");

    // no limit, then one under what the four not kept offline take (2.7 MB)
    b.execute("sync.smartBudget", &json!({"mb": null})).unwrap();
    assert_eq!(status(&mut b), Value::Null);
    sync(&mut b, &mut f);
    assert_eq!(there(), [true; 5]);
    f.requests.clear();
    b.execute("sync.smartBudget", &json!({"mb": 2})).unwrap();
    assert_eq!(status(&mut b), json!(2));
    sync(&mut b, &mut f);
    assert_eq!(there(), [true, true, false, false, true], "down to nine tenths of the limit");
    assert!(!f.requests.iter().any(|r| r.contains("/blobs/smart/")), "not fetched again: {:?}", f.requests);
    for id in &ids[2..4] {
        let mini = crate::cloud_sync::mini_file_name(b.catalog.photo(*id).unwrap());
        assert!(root.join("b/Smart Previews").join(mini).exists(), "the grid keeps a small preview");
        assert_eq!(b.synced_tier(b.catalog.photo(*id).unwrap()), Some(1));
    }
    // opened, it comes back
    b.execute("sync.opened", &json!({"id": ids[2].0})).unwrap();
    sync(&mut b, &mut f);
    assert!(files[2].exists());
    // out of offline use, a photo counts, and goes first
    b.execute("sync.smartBudget", &json!({"mb": 1})).unwrap();
    b.execute("photo.makeAvailableOffline", &json!({"ids": [ids[0].0], "on": false})).unwrap();
    sync(&mut b, &mut f);
    assert!(!files[0].exists() && files[2].exists());
    assert!(b.execute("sync.smartBudget", &json!({"mb": 0})).is_err() && b.execute("sync.smartBudget", &json!({})).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

/// The limit is looked at again once as much has come as there was room for, not at every step.
#[test]
fn smart_previews_that_come_later_are_held_to_the_limit_too() {
    let mut f = Fake::new();
    let (mut b, root, ids) = device_of("smart-limit-later", 3, &mut f);
    b.execute("sync.smartBudget", &json!({"mb": 1})).unwrap();
    // (a preview of the server's that weighs 700 KB)
    for ((kind, _), bytes) in &mut f.blobs {
        if kind == "smart" {
            bytes.resize(700 << 10, 0);
        }
    }
    for id in &ids {
        b.execute("sync.opened", &json!({"id": id.0})).unwrap();
        sync(&mut b, &mut f);
        assert!(smart_file(&root.join("b"), &b, *id).exists(), "the one on screen stays");
    }
    let left = ids.iter().filter(|id| smart_file(&root.join("b"), &b, **id).exists()).count();
    assert_eq!(left, 1, "one fits");
    let _ = std::fs::remove_dir_all(&root);
}

/// A photo of this device's own keeps its smart preview when its file is somewhere else (a drive that may be unplugged)
/// or gone; a copy in the library's folder that the server has too doesn't need one.
#[test]
fn a_file_kept_outside_the_library_keeps_its_smart_preview() {
    for (mode, stays) in [("add", true), ("copy", false)] {
        let mut f = Fake::new();
        let root = temp_dir(&format!("smart-limit-own-{mode}"));
        for i in 0..3 {
            write_png(&root.join(format!("in/p{i}.png")), i + 1);
        }
        let mut a = open(&root.join("a"));
        a.execute("library.import", &json!({"paths": [root.join("in").to_string_lossy()], "mode": mode})).unwrap();
        a.selection = crate::Selection::default();
        sign_in(&mut a);
        sync(&mut a, &mut f);
        let ids: Vec<PhotoId> = a.catalog.photos().map(|p| p.id).collect();
        let files: Vec<PathBuf> = ids.iter().map(|id| smart_file(&root.join("a"), &a, *id)).collect();
        for file in &files {
            grow_and_age(file, 1);
        }
        // (its original was deleted by hand: the preview is what is left of it here)
        let Source::File { path } = &a.catalog.photo(ids[0]).unwrap().source else { panic!("a file") };
        std::fs::remove_file(path).unwrap();
        a.execute("sync.smartBudget", &json!({"mb": 1})).unwrap();
        sync(&mut a, &mut f);
        assert!(files[0].exists(), "{mode}");
        assert_eq!((files[1].exists(), files[2].exists()), (stays, stays), "{mode}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
