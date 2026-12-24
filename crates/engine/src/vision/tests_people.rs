//! Finding people with the deterministic stand-in (halves of a photo "have a face" when bright, and
//! look like their dominant colour): when faces are looked for, how people are listed, named and
//! shown, and failures that must not take the session down.

use std::sync::Arc;

use lightcraft_raster::Rgba8;
use lightcraft_vision::faces::FaceFound;
use lightcraft_vision::fake::FakeFaces;
use lightcraft_vision::{Error, FaceEngine};
use serde_json::{Value, json};

use crate::Session;

fn demo() -> Session {
    let mut s = Session::with_demo();
    s.vision.set_face_finder(Arc::new(FakeFaces));
    s.vision.text_edge = 192;
    s
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("lc-vision-people-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// Turns finding on and looks at every photo.
fn scanned(s: &mut Session) -> Value {
    s.execute("vision.setFaces", &json!({"on": true})).unwrap();
    s.execute("vision.index", &json!({"wait": true})).unwrap()
}

fn people(s: &mut Session, all: bool) -> Vec<Value> {
    s.execute("people.list", &json!({"all": all})).unwrap()["people"].as_array().unwrap().clone()
}

fn named_faces(s: &Session, name: &str) -> usize {
    s.catalog.photos().flat_map(|p| p.meta.regions.iter()).filter(|r| r.name.as_deref() == Some(name)).count()
}

#[test]
fn faces_are_looked_for_only_after_the_user_turns_them_on() {
    let mut s = demo();
    assert!(!s.vision.faces, "off by default");
    s.vision.set_embedder(Arc::new(lightcraft_vision::fake::FakeEmbedder));
    let r = s.execute("vision.index", &json!({"wait": true})).unwrap();
    assert_eq!(r["phase"], "describing", "{r}");
    assert_eq!(s.vision.faces_scanned(), 0);
    assert_eq!(s.execute("vision.model.status", &json!({})).unwrap()["faces"]["found"], Value::Null, "no face index was opened");

    assert_eq!(s.execute("vision.setFaces", &json!({"on": true})).unwrap()["enabled"], true);
    let r = s.execute("vision.index", &json!({"wait": true})).unwrap();
    let photos = s.vision_keys().len();
    assert_eq!(
        (r["total"].as_u64(), r["failed"].as_u64(), r["error"].clone()),
        (Some(photos as u64), Some(0), Value::Null),
        "only faces are left: {r}"
    );
    assert_eq!(r["phase"], "finding");
    assert_eq!(s.vision.faces_scanned(), photos, "every photo was looked at, with or without faces");
    let st = s.execute("vision.model.status", &json!({})).unwrap();
    assert_eq!(
        (st["faces"]["enabled"].clone(), st["faces"]["installed"].clone(), st["faces"]["scanned"].clone()),
        (json!(true), json!(true), json!(photos)),
        "{st}"
    );
    assert!(s.vision.faces_found() > 0, "the demo photos have bright halves");

    // nothing is looked at twice
    assert_eq!(s.execute("vision.index", &json!({"wait": true})).unwrap()["total"], 0);
}

#[test]
fn faces_that_look_alike_are_one_person() {
    let mut s = demo();
    scanned(&mut s);
    let all = people(&mut s, true);
    assert!(!all.is_empty());
    let faces: u64 = all.iter().map(|p| p["faces"].as_u64().unwrap()).sum();
    assert_eq!(faces as usize, s.vision.faces_found(), "every face is somebody");
    let sizes: Vec<u64> = all.iter().map(|p| p["faces"].as_u64().unwrap()).collect();
    assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "biggest first: {sizes:?}");
    for p in &all {
        assert!(p["name"].is_null(), "nobody is named yet");
        assert_eq!(p["pending"], p["faces"], "none of their faces is written to a photo");
        let cover = &p["cover"];
        assert!(cover["photo"].as_u64().is_some() && cover["rect"]["x1"].as_f64().unwrap() > cover["rect"]["x0"].as_f64().unwrap());
        assert!(!p["photoIds"].as_array().unwrap().is_empty());
    }
    let ids: std::collections::HashSet<&str> = all.iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), all.len(), "each person has an id of their own");
    // a limit
    assert_eq!(s.execute("people.list", &json!({"limit": 1})).unwrap()["people"].as_array().unwrap().len(), 1);
}

#[test]
fn naming_a_person_names_their_faces_in_the_catalog() {
    let mut s = demo();
    scanned(&mut s);
    let first = people(&mut s, false)[0].clone();
    let id = first["id"].as_str().unwrap();
    let (faces, photos) = (first["faces"].as_u64().unwrap() as usize, first["photos"].as_u64().unwrap() as usize);

    assert_eq!(named_faces(&s, "Ada Lovelace"), 0);
    let r = s.execute("people.name", &json!({"cluster": id, "name": "  Ada   Lovelace "})).unwrap();
    assert_eq!(
        (r["name"].as_str(), r["faces"].as_u64(), r["photos"].as_u64(), r["keptOtherName"].as_u64()),
        (Some("Ada Lovelace"), Some(faces as u64), Some(photos as u64), Some(0)),
        "{r}"
    );
    assert!(named_faces(&s, "Ada Lovelace") >= faces.min(photos), "face regions with her name are on the photos");
    // the People view that already exists now has her, and the person: search finds her photos
    let named = s.catalog.people();
    let ada = named.iter().find(|p| p.name == "Ada Lovelace").expect("a named person");
    assert_eq!(ada.count, photos);
    s.execute("library.filter", &json!({"person": "ada lovelace"})).unwrap();
    assert_eq!(s.visible_cloned().len(), photos);
    s.execute("library.filter", &json!({"person": null})).unwrap();

    // she is no longer an unnamed person, but is there when everyone is asked for
    assert!(people(&mut s, false).iter().all(|p| p["id"] != id));
    let again = people(&mut s, true);
    let ada = again.iter().find(|p| p["id"] == id).unwrap();
    assert_eq!((ada["name"].as_str(), ada["pending"].as_u64()), (Some("Ada Lovelace"), Some(0)), "{ada}");

    // one undo takes the names back
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!(named_faces(&s, "Ada Lovelace"), 0);
    assert!(people(&mut s, false).iter().any(|p| p["id"] == id), "unnamed again");
}

#[test]
fn a_face_that_has_another_name_keeps_it_and_confirming_names_the_rest() {
    let mut s = demo();
    scanned(&mut s);
    let first = people(&mut s, false)[0].clone();
    let id = first["id"].as_str().unwrap().to_string();

    // somebody already wrote "Bob" on one of these faces: the cover face's photo
    let cover = first["cover"]["photo"].as_u64().unwrap();
    let rect = &first["cover"]["rect"];
    let mut meta = s.catalog.photo(lightcraft_catalog::PhotoId(cover)).unwrap().meta.clone();
    meta.regions.push(lightcraft_meta::Region {
        rect: lightcraft_geom::Rect {
            x0: rect["x0"].as_f64().unwrap(),
            y0: rect["y0"].as_f64().unwrap(),
            x1: rect["x1"].as_f64().unwrap(),
            y1: rect["y1"].as_f64().unwrap(),
        },
        kind: lightcraft_meta::RegionKind::Face,
        name: Some("Bob".into()),
        description: None,
    });
    s.commit("Name Bob", lightcraft_catalog::Op::SetMeta { id: lightcraft_catalog::PhotoId(cover), meta: Box::new(meta) }).unwrap();

    let r = s.execute("people.name", &json!({"cluster": id, "name": "Ada"})).unwrap();
    assert_eq!(r["keptOtherName"], 1, "{r}");
    assert_eq!(named_faces(&s, "Bob"), 1, "Bob is still Bob");
    // the person is Bob's cluster by vote or Ada's: either way one name; confirming again adds nothing
    let again = s.execute("people.name", &json!({"cluster": id, "name": "Ada"})).unwrap();
    assert_eq!(again["faces"], 0, "{again}");

    // a face region removed by hand shows up as a face waiting to be confirmed, and naming again adds it
    let ada_photo = s.catalog.photos().find(|p| p.meta.regions.iter().any(|r| r.name.as_deref() == Some("Ada"))).map(|p| p.id).unwrap();
    let index = s.catalog.photo(ada_photo).unwrap().meta.regions.iter().position(|r| r.name.as_deref() == Some("Ada")).unwrap();
    s.execute("photo.removeRegion", &json!({"id": ada_photo.0, "index": index})).unwrap();
    let all = people(&mut s, false);
    let p = all.iter().find(|p| p["id"] == id).expect("listed again: a face is waiting");
    assert_eq!((p["name"].as_str(), p["pending"].as_u64()), (Some("Ada"), Some(1)), "{p}");
    let back = s.execute("people.name", &json!({"cluster": id, "name": "Ada"})).unwrap();
    assert_eq!(back["faces"], 1, "{back}");
    assert!(people(&mut s, false).iter().all(|p| p["id"] != id), "all confirmed");
}

#[test]
fn a_person_shows_their_photos_and_a_bad_request_is_an_error() {
    let mut s = demo();
    scanned(&mut s);
    let first = people(&mut s, false)[0].clone();
    let id = first["id"].as_str().unwrap();
    let r = s.execute("people.show", &json!({"cluster": id})).unwrap();
    let shown: Vec<u64> = r["photos"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap()).collect();
    assert_eq!(shown.len(), first["photos"].as_u64().unwrap() as usize);
    assert_eq!(s.visible_cloned().iter().map(|i| i.0).collect::<Vec<_>>(), shown);
    assert_eq!(s.filter.semantic.as_deref(), Some("an unnamed person"));
    s.execute("library.filter", &json!({"semantic": null, "only": []})).unwrap();

    for (name, why) in [("", "empty"), ("   ", "blank"), ("a\u{7}b", "a control character"), (&"x".repeat(500), "too long")] {
        assert!(s.execute("people.name", &json!({"cluster": id, "name": name})).is_err(), "{why}");
    }
    assert!(s.execute("people.name", &json!({"cluster": "nonsense", "name": "Ada"})).is_err());
    assert!(s.execute("people.name", &json!({"name": "Ada"})).is_err());
    assert!(s.execute("people.show", &json!({"cluster": "ffffffffffffffffffffffffffffffff.0"})).is_err());
    assert_eq!(named_faces(&s, "Ada"), 0, "nothing was written");
}

#[test]
fn a_person_listed_before_the_faces_were_grouped_again_is_still_found() {
    let mut s = demo();
    scanned(&mut s);
    let clusters = s.people_clusters(false).unwrap();
    let person = clusters.iter().find(|c| c.members.len() > 1).expect("a person with several faces");
    // (a person is named by their best face: when the groups form again another face can be the best, and the list an app
    // made a moment before names the person by a face that is not the best any more)
    let (best, other) = (person.id.clone(), person.members[1].id());
    assert_ne!(best, other);
    assert!(clusters.iter().all(|c| c.id != other), "no person is called by that face now");

    let r = s.execute("people.name", &json!({"cluster": other, "name": "Ada"})).unwrap();
    assert!(r["faces"].as_u64().unwrap() >= 1, "{r}");
    let all = people(&mut s, true);
    let ada = all.iter().find(|p| p["id"] == best.as_str()).expect("the person");
    assert_eq!(ada["name"], "Ada", "{ada}");
    assert!(s.execute("people.show", &json!({"cluster": other})).is_ok());

    // a face nobody has is still a person that is no longer there
    let gone = s.execute("people.name", &json!({"cluster": "ffffffffffffffffffffffffffffffff.3", "name": "Ada"})).unwrap_err().to_string();
    assert!(gone.contains("no longer there"), "{gone}");
}

#[test]
fn a_person_the_server_listed_is_found_by_any_of_their_faces_too() {
    let mut s = demo();
    scanned(&mut s);
    let clusters = s.people_clusters(false).unwrap();
    let person = clusters.iter().find(|c| c.members.len() > 1).expect("a person with several faces").clone();

    // a device that finds no faces itself (iOS, the web) names the people the sync server found
    let mut thin = Session::with_demo();
    thin.vision.text_edge = 192;
    thin.vision.remote.set_status(Some(json!({"available": true, "faces": {"enabled": true}})));
    thin.vision.remote.people = Some((web_time::Instant::now(), clusters.clone()));
    let listed = people(&mut thin, false);
    assert!(listed.iter().any(|p| p["id"] == person.id.as_str()), "the server's person is listed");

    // the server has grouped them again since: the list's id is another face of the person's group now
    let r = thin.execute("people.name", &json!({"cluster": person.members[1].id(), "name": "Ada"})).unwrap();
    assert!(r["faces"].as_u64().unwrap() >= 1, "{r}");
    assert!(named_faces(&thin, "Ada") >= 1);
}

// The people a server lists, and the faces this device finds, are no catalog change: a frontend that sees only the host's
// state would keep the People page as it was when it opened (empty, on a phone the server had not answered yet)
#[test]
fn the_people_s_revision_moves_when_the_server_answers_and_when_faces_are_found_here() {
    let mut here = demo();
    let before = here.vision.found_people_rev();
    scanned(&mut here);
    assert!(here.vision.faces_found() > 0);
    assert_ne!(here.vision.found_people_rev(), before, "faces found on this device");
    let clusters = here.people_clusters(false).unwrap();
    let person = clusters.iter().find(|c| c.members.len() > 1).expect("a person with several faces").clone();

    let mut thin = Session::with_demo();
    thin.vision.remote.set_status(Some(json!({"available": true, "faces": {"enabled": true}})));
    let (before, catalog) = (thin.vision.found_people_rev(), thin.catalog.revision);
    let members = person.members.iter().map(|m| server_member(&here, m)).collect();
    server_says(&mut thin, &person.id, members);
    assert_ne!(thin.vision.found_people_rev(), before, "the server's answer");
    assert_eq!(thin.catalog.revision, catalog, "and it is no catalog change");
}

#[test]
fn the_server_s_people_stay_while_the_server_can_t_be_reached() {
    let mut s = demo();
    scanned(&mut s);
    let clusters = s.people_clusters(false).unwrap();

    let mut thin = Session::with_demo();
    thin.vision.text_edge = 192;
    thin.vision.remote.set_status(Some(json!({"available": true, "faces": {"enabled": true}})));
    thin.vision.remote.people = Some((web_time::Instant::now(), clusters.clone()));
    let listed = people(&mut thin, false);
    let id = listed.first().expect("the server's people are listed")["id"].as_str().unwrap().to_string();

    // the minute's check of what the server can do didn't get through (a phone on a weak network): it is not known now
    // (HB-451: the people went, and naming the one tapped said they were "no longer there")
    thin.vision.remote.set_status(None);
    assert_eq!(people(&mut thin, false).len(), listed.len(), "the people the server listed are still there");
    let r = thin.execute("people.name", &json!({"cluster": id, "name": "Ada"})).unwrap();
    assert!(r["faces"].as_u64().unwrap() >= 1, "{r}");

    // a server that says it finds no faces now has no people here
    thin.vision.remote.set_status(Some(json!({"available": true, "faces": {"enabled": false}})));
    assert!(people(&mut thin, true).is_empty());
}

/// A member of a person as the server lists it: `[photo, face, x0, y0, x1, y1, score]`.
fn server_member(on: &Session, m: &super::FaceRef) -> Value {
    let photo = on.vision_keys().get(&m.key).and_then(|ids| ids.first()).map_or(9_999_999, |id| id.0);
    json!([photo, m.index, m.rect[0], m.rect[1], m.rect[2], m.rect[3], m.score])
}

/// What the server answers to `GET /api/people/clusters`: one person, by the id it gives them.
fn server_says(on: &mut Session, id: &str, members: Vec<Value>) {
    let body = json!({"clusters": [{"id": id, "members": members}]}).to_string();
    on.people_arrived(&crate::cloud_sync::Done { id: 0, status: 200, body });
}

#[test]
fn a_server_person_listed_before_the_server_grouped_them_again_is_still_found() {
    let mut s = demo();
    scanned(&mut s);
    let clusters = s.people_clusters(false).unwrap();
    let person = clusters.iter().find(|c| c.members.len() > 2).expect("a person with three faces").clone();
    let m = &person.members;

    let mut thin = Session::with_demo();
    thin.vision.text_edge = 192;
    thin.vision.remote.set_status(Some(json!({"available": true, "faces": {"enabled": true}})));

    // the server's best face of them is on a photo this device has not got yet (a library that is still syncing)
    let faces = vec![json!([9_999_999u64, 0, 0.1, 0.1, 0.2, 0.2, 0.9]), server_member(&thin, &m[0]), server_member(&thin, &m[1])];
    server_says(&mut thin, "00000000000000000000000000000001.0", faces);
    let listed = people(&mut thin, true);
    let id = listed[0]["id"].as_str().expect("an id").to_string();
    assert_eq!(id, m[0].id(), "named by their best face here, not by the server's, which no face here has");

    // the server groups the faces again: another face it has and this device has not is the best now, and the order changed
    let faces = vec![json!([9_999_998u64, 0, 0.3, 0.3, 0.4, 0.4, 0.95]), server_member(&thin, &m[1]), server_member(&thin, &m[0])];
    server_says(&mut thin, "00000000000000000000000000000002.0", faces);
    assert_eq!(people(&mut thin, true)[0]["id"], m[1].id().as_str(), "the id changed under the list the app holds");

    let r = thin.execute("people.name", &json!({"cluster": id, "name": "Ada"})).unwrap();
    assert!(r["faces"].as_u64().unwrap() >= 1, "{r}");
    assert!(named_faces(&thin, "Ada") >= 1);
}

#[test]
fn faces_survive_a_restart_and_can_be_forgotten() {
    let dir = temp_dir("persist");
    let mut s = Session::new();
    s.open_library(&dir, true).unwrap();
    s.vision.set_face_finder(Arc::new(FakeFaces));
    s.vision.text_edge = 192;
    scanned(&mut s);
    let (found, photos) = (s.vision.faces_found(), s.vision.faces_scanned());
    assert!(found > 0 && dir.join("search").join("faces-fake-faces.bin").is_file());
    let before: Vec<String> = people(&mut s, true).iter().map(|p| p["id"].as_str().unwrap().to_string()).collect();
    s.close_library().ok();
    drop(s);

    let mut again = Session::new();
    again.open_library(&dir, true).unwrap();
    assert!(again.vision.faces, "the choice was saved with the library");
    again.vision.set_face_finder(Arc::new(FakeFaces));
    again.vision.text_edge = 192;
    assert_eq!(again.execute("vision.index", &json!({"wait": true})).unwrap()["total"], 0, "nothing is looked at twice");
    assert_eq!((again.vision.faces_found(), again.vision.faces_scanned()), (found, photos));
    let after: Vec<String> = people(&mut again, true).iter().map(|p| p["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(after, before, "the same people");

    // forgetting empties it, on disk too
    let r = again.execute("people.deleteData", &json!({})).unwrap();
    assert_eq!((r["faces"].as_u64(), r["photos"].as_u64()), (Some(found as u64), Some(photos as u64)));
    assert_eq!((again.vision.faces_found(), again.vision.faces_scanned()), (0, 0));
    assert!(people(&mut again, true).is_empty());
    assert_eq!(std::fs::metadata(dir.join("search").join("faces-fake-faces.bin")).unwrap().len() as usize, lightcraft_vision::store::HEADER_LEN);
    // and photos can be looked at again
    assert!(again.execute("vision.index", &json!({"wait": true})).unwrap()["total"].as_u64().unwrap() > 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Gives every face the finder found in `person` an unnamed face region on its photos (as Detect Faces would).
fn regions_for(s: &mut Session, person: &super::Cluster) {
    let photos = s.vision_keys();
    for m in &person.members {
        for id in photos.get(&m.key).into_iter().flatten() {
            let [x0, y0, x1, y1] = m.rect;
            s.execute("photo.addRegion", &json!({"id": id.0, "rect": {"x0": x0, "y0": y0, "x1": x1, "y1": y1}})).unwrap();
        }
    }
}

/// The groups `faces.unnamed` gives, as sets of (photo, region index).
fn unnamed_groups(s: &mut Session) -> Vec<std::collections::BTreeSet<(u64, u64)>> {
    let r = s.execute("faces.unnamed", &json!({})).unwrap();
    let mut out: Vec<std::collections::BTreeSet<(u64, u64)>> = Vec::new();
    let mut last = None;
    for f in r["faces"].as_array().unwrap() {
        let g = f["group"].as_u64().unwrap();
        if last != Some(g) {
            assert!(last.is_none_or(|l| g == l + 1), "groups are numbered in order and listed together: {r}");
            out.push(Default::default());
            last = Some(g);
        }
        out.last_mut().unwrap().insert((f["photo"].as_u64().unwrap(), f["index"].as_u64().unwrap()));
    }
    out
}

#[test]
fn unnamed_faces_of_one_found_person_are_one_group_here_and_from_the_server() {
    let mut s = demo();
    scanned(&mut s);
    let clusters = s.people_clusters(false).unwrap();
    let mut big = clusters.iter().filter(|c| c.members.len() > 1);
    let (a, b) = (big.next().expect("a person with two faces").clone(), big.next().expect("and another").clone());
    regions_for(&mut s, &a);
    regions_for(&mut s, &b);
    // no recognition model here: the finder's people group the faces
    let groups = unnamed_groups(&mut s);
    assert_eq!(groups.iter().map(|g| g.len()).collect::<Vec<_>>(), [a.members.len(), b.members.len()], "{groups:?}");
    assert!(s.execute("faces.unnamed", &json!({})).unwrap()["ordered"] == true);

    // a device that finds no faces itself (web, iOS) groups them by the people the sync server found
    let mut thin = Session::with_demo();
    thin.vision.text_edge = 192;
    regions_for(&mut thin, &a);
    regions_for(&mut thin, &b);
    assert_eq!(unnamed_groups(&mut thin).len(), a.members.len() + b.members.len(), "nothing to group them by yet");
    thin.vision.remote.set_status(Some(json!({"available": true, "faces": {"enabled": true}})));
    thin.vision.remote.people = Some((web_time::Instant::now(), clusters.clone()));
    assert_eq!(unnamed_groups(&mut thin), groups, "the same people as the device that found them");
}

/// The faces `people.faces` lists of `id`: (face id, name).
fn faces_of(s: &mut Session, id: &str) -> Vec<(String, Option<String>)> {
    let r = s.execute("people.faces", &json!({"cluster": id})).unwrap();
    r["faces"].as_array().unwrap().iter().map(|f| (f["id"].as_str().unwrap().to_string(), f["name"].as_str().map(str::to_string))).collect()
}

#[test]
fn confirming_some_of_a_person_s_faces_names_only_those_and_one_can_be_somebody_else() {
    let mut s = demo();
    scanned(&mut s);
    let person = people(&mut s, false).into_iter().find(|p| p["faces"].as_u64().unwrap() >= 3).expect("a person with three faces");
    let id = person["id"].as_str().unwrap().to_string();
    let listed = s.execute("people.faces", &json!({"cluster": id})).unwrap();
    let faces = faces_of(&mut s, &id);
    assert_eq!(faces.len() as u64, person["faces"].as_u64().unwrap(), "every face of theirs: {listed}");
    assert_eq!(listed["pending"], person["pending"]);
    assert!(faces.iter().all(|(_, name)| name.is_none()), "none confirmed yet");
    let face = &listed["faces"][0];
    assert!(face["photo"].as_u64().is_some() && face["rect"]["x1"].as_f64().unwrap() > face["rect"]["x0"].as_f64().unwrap(), "{face}");

    // the sheet: the first face is them, the second somebody else, the rest left for later; one step
    let undo = s.undo.len();
    let r = s.execute("people.name", &json!({"cluster": id, "name": "Ada", "faces": [faces[0].0, {"id": faces[1].0, "name": "  Bob "}]})).unwrap();
    assert!(r["faces"].as_u64().unwrap() >= 2, "{r}");
    assert_eq!(s.undo.len(), undo + 1, "one step");
    let after = faces_of(&mut s, &id);
    assert_eq!(after[0].1.as_deref(), Some("Ada"));
    assert_eq!(after[1].1.as_deref(), Some("Bob"));
    assert!(after[2..].iter().all(|(_, name)| name.is_none()), "the rest still wait: {after:?}");
    assert!(people(&mut s, false).iter().any(|p| p["id"] == id.as_str()), "listed: faces still wait for a Confirm");

    // one undo takes both back
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(faces_of(&mut s, &id).iter().all(|(_, name)| name.is_none()));

    // faces that are not the person's, a bad list, a bad name: errors, and nothing is written
    let other = s.people_clusters(false).unwrap().iter().find(|c| c.id != id).map(|c| c.members[0].id()).expect("another person");
    let e = s.execute("people.name", &json!({"cluster": id, "name": "Ada", "faces": [other]})).unwrap_err().to_string();
    assert!(e.contains("no longer this person's"), "{e}");
    for faces in [json!("x"), json!([3]), json!([{"name": "Bob"}]), json!([{"id": faces[0].0, "name": "a\u{7}b"}])] {
        assert!(s.execute("people.name", &json!({"cluster": id, "name": "Ada", "faces": faces})).is_err(), "{faces}");
    }
    assert_eq!((named_faces(&s, "Ada"), named_faces(&s, "Bob")), (0, 0));
    assert!(s.execute("people.faces", &json!({"cluster": "nonsense"})).is_err());
}

#[test]
fn without_recognition_a_face_is_suggested_the_name_of_the_person_it_is_with() {
    let mut s = demo();
    scanned(&mut s);
    let clusters = s.people_clusters(false).unwrap();
    // a person with faces on two photos
    let person = clusters.iter().find(|c| c.members.iter().any(|m| m.key != c.members[0].key)).expect("a person in two photos").clone();
    let (best, other) = (&person.members[0], person.members.iter().find(|m| m.key != person.members[0].key).unwrap());
    s.execute("people.name", &json!({"cluster": person.id, "name": "Ada", "faces": [best.id()]})).unwrap();
    // the other face is a box on its photo (the loupe shows boxes), and so is a box no face was found in
    let photo = s.vision_keys()[&other.key][0];
    let [x0, y0, x1, y1] = other.rect;
    let at = s.execute("photo.addRegion", &json!({"id": photo.0, "rect": {"x0": x0, "y0": y0, "x1": x1, "y1": y1}})).unwrap()["index"].clone();
    let nobody =
        s.execute("photo.addRegion", &json!({"id": photo.0, "rect": {"x0": 0.9, "y0": 0.9, "x1": 0.97, "y1": 0.97}})).unwrap()["index"].clone();

    // no recognition model here (a phone): this was a `badParams` error, and the face boxes had no names to suggest (HB-492)
    assert!(s.face_models_dir.is_none());
    let r = s.execute("faces.suggest", &json!({"ids": [photo.0], "budgetMs": 0})).unwrap();
    assert_eq!(r["recognition"], false, "{r}");
    assert_eq!(r["photos"][0]["id"], photo.0);
    let faces = r["photos"][0]["faces"].as_array().unwrap();
    let of = |i: &Value| faces.iter().find(|f| f["index"] == *i).unwrap_or_else(|| panic!("{i} in {r}"));
    assert_eq!(of(&at)["suggestion"]["name"], "Ada", "{r}");
    assert_eq!(of(&at)["candidates"][0]["name"], "Ada");
    assert!(of(&nobody)["suggestion"].is_null(), "{r}");

    // a device that finds no faces itself suggests from the people the sync server found
    let mut thin = Session::with_demo();
    thin.vision.text_edge = 192;
    // (the same photos, with the same boxes and names: synced)
    for id in [photo, s.vision_keys()[&best.key][0]] {
        let meta = s.catalog.photo(id).unwrap().meta.clone();
        thin.commit("Sync", lightcraft_catalog::Op::SetMeta { id, meta: Box::new(meta) }).unwrap();
    }
    let r = thin.execute("faces.suggest", &json!({"ids": [photo.0]})).unwrap();
    assert!(r["photos"][0]["faces"].as_array().unwrap().iter().all(|f| f["suggestion"].is_null()), "nobody found yet: {r}");
    thin.vision.remote.set_status(Some(json!({"available": true, "faces": {"enabled": true}})));
    thin.vision.remote.people = Some((web_time::Instant::now(), clusters.clone()));
    let r = thin.execute("faces.suggest", &json!({"ids": [photo.0]})).unwrap();
    assert!(r["photos"][0]["faces"].as_array().unwrap().iter().any(|f| f["index"] == at && f["suggestion"]["name"] == "Ada"), "{r}");
    // and photos that aren't there are left out, not an error
    assert_eq!(thin.execute("faces.suggest", &json!({"ids": [987_654]})).unwrap()["photos"], json!([]));
    assert!(thin.execute("faces.suggest", &json!({"ids": "x"})).is_err(), "bad ids are still an error");
}

/// A finder that fails, or panics, on every photo.
struct Broken {
    panic: bool,
}

impl FaceEngine for Broken {
    fn engine(&self) -> &str {
        "broken-faces"
    }
    fn faces(&self, _: &Rgba8) -> Result<Vec<FaceFound>, Error> {
        if self.panic { panic!("faces exploded") } else { Err(Error::Model("no faces today".into())) }
    }
}

#[test]
fn a_failing_or_panicking_finder_is_an_error_not_a_crash() {
    for panic in [false, true] {
        let mut s = Session::with_demo();
        s.vision.set_face_finder(Arc::new(Broken { panic }));
        s.vision.text_edge = 192;
        s.execute("vision.setFaces", &json!({"on": true})).unwrap();
        let r = s.execute("vision.index", &json!({"wait": true})).unwrap();
        assert_eq!(r["running"], json!(false), "the run ends: {r}");
        assert!(r["error"].as_str().is_some_and(|e| e.contains("stopped") && (e.contains("today") || e.contains("exploded"))), "{r}");
        assert_eq!(s.vision.faces_scanned(), 0);
        assert!(people(&mut s, true).is_empty());
        assert!(s.execute("photo.rate", &json!({"rating": 3})).is_ok(), "and the session carries on");
    }
}

#[test]
fn the_face_models_are_downloaded_only_when_the_user_agreed() {
    let mut s = demo();
    let e = s.execute("vision.faces.download", &json!({})).unwrap_err().to_string();
    assert!(e.contains("acknowledged") && e.contains("MIT") && e.contains("Apache"), "{e}");
    assert_eq!(s.execute("vision.faces.download", &json!({"acknowledged": true})).unwrap()["started"], json!(false), "installed already");
    assert_eq!(s.execute("vision.faces.cancel", &json!({})).unwrap()["cancelled"], json!(false));

    let mut plain = Session::with_demo();
    let st = plain.execute("vision.model.status", &json!({})).unwrap()["faces"].clone();
    assert_eq!((st["installed"].clone(), st["enabled"].clone()), (json!(false), json!(false)), "{st}");
    // finding people is not on for a library that never asked
    assert!(plain.execute("people.list", &json!({})).unwrap()["people"].as_array().unwrap().is_empty());
    if !cfg!(feature = "vision") {
        assert!(plain.execute("vision.faces.download", &json!({"acknowledged": true})).is_err());
    }
}
