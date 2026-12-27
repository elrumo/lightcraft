//! Changes a server can't take, or a device can't read, because one of them is older: they wait, and the rest syncs (HB-1084).

use lightcraft_develop::{DevelopSettings, GrainStyle};

use super::*;

/// An edit made on the device, as a tool makes it.
fn edit(s: &mut Session, id: PhotoId, f: impl FnOnce(&mut DevelopSettings)) {
    let op = edited(s, id, f);
    s.commit("Edit", op).unwrap();
}

fn edited(s: &Session, id: PhotoId, f: impl FnOnce(&mut DevelopSettings)) -> Op {
    let mut settings = (*s.catalog.photo(id).unwrap().develop).clone();
    f(&mut settings);
    Op::SetDevelop { id, settings: std::sync::Arc::new(settings), label: "Edit".into(), edited: None }
}

fn rate(s: &mut Session, id: PhotoId, rating: u8) {
    s.selection = crate::Selection::single(id);
    s.execute("photo.rate", &json!({"rating": rating})).unwrap();
}

/// The Realistic grain with a server of format 23, which refuses a push with it whole: it waits, everything else goes, and
/// it goes once the server is updated.
#[test]
fn realistic_grain_waits_for_an_older_server_and_the_rest_goes() {
    let mut f = Fake::new();
    let (mut a, root, ids) = first_device("realistic", &mut f);
    f.format = Some(23);
    f.refuses = Some((400, "\"realistic\""));
    edit(&mut a, ids[0], |s| s.grain.style = GrainStyle::Realistic);
    rate(&mut a, ids[0], 4);
    edit(&mut a, ids[1], |s| s.light.exposure = 1.0);
    let st = sync(&mut a, &mut f);
    let there = f.core.catalog();
    assert_eq!((there.photo(ids[0]).unwrap().rating, there.photo(ids[1]).unwrap().develop.light.exposure), (4, 1.0), "the rest went");
    assert_eq!(there.photo(ids[0]).unwrap().develop.grain.style, GrainStyle::Film);
    assert_eq!(a.catalog.photo(ids[0]).unwrap().develop.grain.style, GrainStyle::Realistic, "kept here");
    let state = a.sync_state().unwrap();
    assert_eq!((state.outbox.len(), state.outbox.refused()), (1, 0), "held back, not sent and refused");
    assert_eq!((&st["state"], &st["waiting"]), (&json!("error"), &json!(true)), "{st}");
    let why = st["error"].as_str().unwrap().to_string();
    assert!(why.contains("once the server is updated") && !why.contains("variant"), "{why}");
    // paused or signing out, it says that first (and signing out, why it can't finish)
    let st = a.execute("sync.pause", &json!({"on": true})).unwrap();
    assert_eq!((&st["state"], &st["waiting"]), (&json!("paused"), &json!(false)), "{st}");
    a.execute("sync.pause", &json!({"on": false})).unwrap();
    a.execute("sync.signOut", &json!({"confirm": true})).unwrap();
    let st = sync(&mut a, &mut f);
    assert_eq!((&st["state"], &st["waiting"], &st["error"]), (&json!("signingOut"), &json!(false), &json!(why)), "{st}");
    a.execute("sync.cancelSignOut", &json!({})).unwrap();
    let st = sync(&mut a, &mut f);
    assert_eq!((&st["state"], &st["waiting"]), (&json!("error"), &json!(true)), "{st}");

    (f.format, f.refuses) = (None, None);
    let st = sync(&mut a, &mut f);
    assert_eq!((&st["state"], &st["waiting"], &st["error"]), (&json!("idle"), &json!(false), &Value::Null), "{st}");
    assert_eq!(f.core.catalog().photo(ids[0]).unwrap().develop.grain.style, GrainStyle::Realistic);
    let _ = std::fs::remove_dir_all(&root);
}

/// The devices are updated before the server: a queue an older build could not send, each push refused whole for the
/// Realistic grains in it, goes to the same server without them (and without the borders it would drop), and they go once
/// it is updated.
#[test]
fn a_queue_an_older_build_could_not_send_goes_to_the_same_server() {
    let mut f = Fake::new();
    let (mut a, root, _) = first_device("stuck-queue", &mut f);
    for n in 0..54 {
        write_png(&root.join(format!("in/more/{n}.png")), 10 + n);
    }
    a.execute("library.import", &json!({"paths": [root.join("in/more").to_string_lossy()]})).unwrap();
    assert_eq!(sync(&mut a, &mut f)["state"], "idle");
    let ids: Vec<PhotoId> = a.catalog.photos().map(|p| p.id).collect();
    assert_eq!(ids.len(), 56);
    let rating = |n: usize| (n % 5 + 1) as u8;
    let light = |n: usize| 0.01 * (n + 1) as f64;
    for (n, id) in ids.iter().enumerate() {
        rate(&mut a, *id, rating(n));
        edit(&mut a, *id, |s| {
            s.light.exposure = light(n);
            match n % 10 {
                0 => s.grain.style = GrainStyle::Realistic,
                5 => s.border.style = "mat".into(),
                _ => {}
            }
        });
    }
    f.refuses = Some((400, "\"ops\""));
    sync(&mut a, &mut f);
    assert!(f.core.catalog().photos().all(|p| p.rating == 0), "nothing went");
    assert_eq!(a.sync_state().unwrap().outbox.len(), 112);
    a.close_library().unwrap();
    drop(a);
    // (the older build wrote neither of these)
    let path = root.join("a/sync.json");
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for key in ["readAs", "droppedSent"] {
        config.as_object_mut().unwrap().remove(key).unwrap();
    }
    std::fs::write(&path, config.to_string()).unwrap();

    // the updated app, with the server as it was
    let mut a = open(&root.join("a"));
    (f.format, f.refuses) = (Some(23), Some((400, "\"realistic\"")));
    let st = sync(&mut a, &mut f);
    for (n, id) in ids.iter().enumerate() {
        let p = f.core.catalog().photo(*id).unwrap();
        let exposure = if n % 5 == 0 { 0.0 } else { light(n) };
        assert_eq!((p.rating, p.develop.light.exposure), (rating(n), exposure), "photo {n}");
    }
    let state = a.sync_state().unwrap();
    assert_eq!((state.outbox.len(), state.outbox.refused()), (12, 0), "the 6 grains and 6 borders wait, and none was tried: {st}");
    assert_eq!((&st["state"], &st["waiting"]), (&json!("error"), &json!(true)), "{st}");
    // the wait outlasts a restart, and what is done meanwhile goes
    a.close_library().unwrap();
    drop(a);
    let mut a = open(&root.join("a"));
    rate(&mut a, ids[0], 5);
    sync(&mut a, &mut f);
    assert_eq!(f.core.catalog().photo(ids[0]).unwrap().rating, 5);
    assert_eq!(a.sync_state().unwrap().outbox.len(), 12);

    // then the server
    (f.format, f.refuses) = (None, None);
    let st = sync(&mut a, &mut f);
    assert_eq!((&st["state"], &st["waiting"], &st["pending"]), (&json!("idle"), &json!(false), &json!(0)), "{st}");
    for (n, id) in ids.iter().enumerate() {
        for (who, c) in [("here", &a.catalog), ("the server", f.core.catalog())] {
            let d = &c.photo(*id).unwrap().develop;
            assert_eq!(d.light.exposure, light(n), "photo {n}, {who}");
            assert_eq!(d.grain.style == GrainStyle::Realistic, n % 10 == 0, "photo {n}, {who}");
            assert_eq!(d.border.style == "mat", n % 10 == 5, "photo {n}, {who}");
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A change the server refuses for a reason this build doesn't foresee (the next new value): it is found, waits alone and
/// is tried again, and changes made since go.
#[test]
fn one_refused_change_does_not_stop_the_others() {
    for (code, says) in [(400, "once the server is updated"), (413, "too large"), (426, "once this app is updated")] {
        let mut f = Fake::new();
        let (mut a, root, ids) = first_device(&format!("refused-{code}"), &mut f);
        f.refuses = Some((code, "0.123"));
        rate(&mut a, ids[0], 4);
        edit(&mut a, ids[0], |s| s.light.exposure = 0.123);
        rate(&mut a, ids[1], 3);
        edit(&mut a, ids[1], |s| s.light.exposure = 1.0);
        let st = sync(&mut a, &mut f);
        let there = f.core.catalog();
        assert_eq!((there.photo(ids[0]).unwrap().rating, there.photo(ids[1]).unwrap().rating), (4, 3), "{code}");
        assert_eq!(there.photo(ids[1]).unwrap().develop.light.exposure, 1.0, "{code}");
        assert_eq!(a.sync_state().unwrap().outbox.len(), 1, "{code}: {st}");
        assert_eq!((&st["state"], &st["waiting"]), (&json!("error"), &json!(true)), "{st}");
        assert!(st["error"].as_str().unwrap().contains(says), "{st}");

        // (after a restart too, when it is tried and found again)
        drop(a);
        let mut a = open(&root.join("a"));
        rate(&mut a, ids[1], 5);
        sync(&mut a, &mut f);
        assert_eq!(f.core.catalog().photo(ids[1]).unwrap().rating, 5, "{code}");
        assert_eq!(exposure(&a, ids[0]), 0.123, "{code}: never lost here");

        f.refuses = None;
        let st = sync(&mut a, &mut f);
        assert_eq!(st["state"], "idle", "{st}");
        assert_eq!(f.core.catalog().photo(ids[0]).unwrap().develop.light.exposure, 0.123, "{code}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// A pull with a value this build doesn't know says to update the app, takes nothing of it and loses nothing.
#[test]
fn a_library_newer_than_the_app_says_to_update_it() {
    let mut f = Fake::new();
    let (mut a, root, ids) = first_device("newer-library", &mut f);
    let mut b = open(&root.join("b"));
    sign_in(&mut b);
    sync(&mut b, &mut f);
    edit(&mut a, ids[0], |s| s.grain.style = GrainStyle::Digital);
    sync(&mut a, &mut f);
    rate(&mut b, ids[1], 5);
    let cursor = b.sync_state().unwrap().config.cursor;
    f.unknown_value = Some(("\"digital\"", "\"hologram\""));
    let st = sync(&mut b, &mut f);
    assert_eq!((&st["state"], &st["waiting"]), (&json!("error"), &json!(false)), "{st}");
    let why = st["error"].as_str().unwrap();
    assert!(why.contains("Update this app") && !why.contains("hologram"), "{why}");
    assert_eq!((b.sync_state().unwrap().config.cursor, b.sync_state().unwrap().outbox.len()), (cursor, 1));

    f.unknown_value = None;
    assert_eq!(sync(&mut b, &mut f)["state"], "idle");
    assert_eq!(b.catalog.photo(ids[0]).unwrap().develop.grain.style, GrainStyle::Digital);
    assert_eq!(f.core.catalog().photo(ids[1]).unwrap().rating, 5);
    let _ = std::fs::remove_dir_all(&root);
}

/// An older build sent a border and a faded look to a server that dropped them. This build puts them back, whether the
/// server or the app is updated first.
#[test]
fn what_an_older_server_dropped_is_sent_again() {
    for server_first in [true, false] {
        let mut f = Fake::new();
        let (mut a, root, ids) = first_device(&format!("dropped-{server_first}"), &mut f);
        // as the older build left it: the edits here and counted as sent, one with a later change waiting
        for (id, fade) in [(ids[0], 0.0), (ids[1], 30.0)] {
            let op = edited(&a, id, |s| {
                s.border.style = "mat".into();
                s.profile.fade = fade;
            });
            a.catalog.apply(op).unwrap();
        }
        edit(&mut a, ids[0], |s| s.light.exposure = 0.5);
        let config = &mut a.sync.as_mut().unwrap().config;
        (config.read_as, config.dropped_sent) = (0, false);
        if !server_first {
            f.format = Some(23);
            // another device edited the photo meanwhile, as the server gave it: without the border
            let mut there = (*f.core.catalog().photo(ids[1]).unwrap().develop).clone();
            there.light.contrast = 40.0;
            let op = Op::SetDevelop { id: ids[1], settings: std::sync::Arc::new(there), label: "Edit".into(), edited: None };
            f.core.push(f.core.head(), &[op]).unwrap();
            let st = sync(&mut a, &mut f);
            assert_eq!((&st["waiting"], &st["pending"]), (&json!(true), &json!(2)), "{st}");
            assert!(f.core.catalog().photos().all(|p| p.develop.border.is_default()));
            f.format = None;
        }
        let st = sync(&mut a, &mut f);
        assert_eq!(st["state"], "idle", "{st}");
        for (who, c) in [("here", &a.catalog), ("the server", f.core.catalog())] {
            let get = |id: PhotoId| c.photo(id).unwrap().develop.clone();
            assert_eq!((get(ids[0]).border.style.as_str(), get(ids[0]).light.exposure), ("mat", 0.5), "{who}, server first: {server_first}");
            assert_eq!((get(ids[1]).border.style.as_str(), get(ids[1]).profile.fade), ("mat", 30.0), "{who}, server first: {server_first}");
            assert_eq!(get(ids[1]).light.contrast, if server_first { 0.0 } else { 40.0 }, "{who}: the other device's edit");
        }
        assert!(a.sync_state().unwrap().config.dropped_sent);
        let _ = std::fs::remove_dir_all(&root);
    }
}
