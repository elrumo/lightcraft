//! Raws the host's decoder developed (`photo.attachDecoded`): on every device their records go by the raw, whichever of them shows
//! it from a DNG of its own (card #1124).

use super::*;
use crate::cmd::stand_in::tests::{develop, forget_note, raw_bytes, walk};

fn camera(d: &Device, name: &str) -> PathBuf {
    let p = d.root.join("camera").join(name);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, raw_bytes(name)).unwrap();
    p
}

fn import_raw(d: &mut Device, name: &str) -> PhotoId {
    let p = camera(d, name);
    let r = d.s.execute("library.import", &json!({"paths": [p.to_string_lossy()], "mode": "copy"})).unwrap();
    PhotoId(r["imported"][0].as_u64().unwrap_or_else(|| panic!("{r}")))
}

fn develop_on(d: &mut Device, id: PhotoId) {
    let root = d.root.clone();
    develop(&mut d.s, &root, id);
    assert!(d.s.catalog.photo(id).unwrap().stand_in_for.is_some());
}

fn only(d: &Device) -> PhotoId {
    let ids: Vec<PhotoId> = d.s.catalog.photos().filter(|p| p.in_library()).map(|p| p.id).collect();
    assert_eq!(ids.len(), 1, "one photo");
    ids[0]
}

fn rating(d: &Device, id: PhotoId) -> Option<u8> {
    d.s.catalog.photo(id).map(|p| p.rating)
}

fn album_of(d: &mut Device, name: &str, ids: &[PhotoId]) {
    let ids: Vec<u64> = ids.iter().map(|id| id.0).collect();
    d.s.execute("album.create", &json!({"name": name, "ids": ids})).unwrap();
}

fn members(d: &Device, name: &str) -> Vec<PhotoId> {
    d.s.catalog.albums().find(|a| a.name == name).map(|a| a.photos.clone()).unwrap_or_default()
}

fn settled(devices: &mut [&mut Device], cloud: &mut Cloud) {
    for _ in 0..3 {
        for d in devices.iter_mut() {
            d.sync(cloud);
        }
    }
    for d in devices.iter_mut() {
        assert_eq!(d.s.icloud_changes(), Default::default(), "nothing goes back and forth");
        assert_eq!(d.s.execute("icloud.wanted", &json!({})).unwrap()["total"], 0);
    }
}

/// Developed on one device, then on both: the photo stays everywhere, with its edits and albums going both ways. A device that
/// comes later gets the raw, not a DNG.
#[test]
fn a_developed_raw_in_icloud_drive_stays_on_the_other_devices() {
    let root = temp_dir("raw-drive");
    let mut cloud = Cloud::default();
    let (mut a, mut b) = (with_drive(&root, "a"), with_drive(&root, "b"));
    let on_a = import_raw(&mut a, "IMG_0001.cr3");
    rate(&mut a, on_a, 3);
    album_of(&mut a, "Before", &[on_a]);
    a.sync(&mut cloud);
    b.sync(&mut cloud);
    drive_sync(&[&a, &b]);
    assert_eq!(bring(&mut b)["added"], 1);
    let on_b = only(&b);
    settled(&mut [&mut a, &mut b], &mut cloud);
    assert_eq!(members(&b, "Before"), [on_b]);

    develop_on(&mut a, on_a);
    rate(&mut a, on_a, 5);
    album_of(&mut a, "After", &[on_a]);
    settled(&mut [&mut a, &mut b], &mut cloud);
    assert_eq!(rating(&b, on_b), Some(5), "still on b, with a's rating");
    assert_eq!((members(&b, "Before"), members(&b, "After")), (vec![on_b], vec![on_b]));

    develop_on(&mut b, on_b);
    rate(&mut b, on_b, 2);
    settled(&mut [&mut a, &mut b], &mut cloud);
    assert_eq!(rating(&a, on_a), Some(2));
    assert_eq!((members(&a, "Before"), members(&a, "After")), (vec![on_a], vec![on_a]));

    let mut c = with_drive(&root, "c");
    c.sync(&mut cloud);
    drive_sync(&[&a, &b, &c]);
    assert_eq!(bring(&mut c)["added"], 1);
    let on_c = only(&c);
    assert!(path_of(&c, on_c).ends_with("IMG_0001.cr3"));
    settled(&mut [&mut a, &mut b, &mut c], &mut cloud);
    assert_eq!((rating(&c, on_c), members(&c, "After")), (Some(2), vec![on_c]));

    // removed for good on one: gone everywhere, as any photo
    c.s.selection = crate::Selection::single(on_c);
    c.s.execute("photo.delete", &json!({"ids": [on_c.0]})).unwrap();
    c.s.execute("photo.deletePermanently", &json!({"ids": [on_c.0]})).unwrap();
    settled(&mut [&mut c, &mut a, &mut b], &mut cloud);
    assert!(a.s.catalog.photo(on_a).is_none() && b.s.catalog.photo(on_b).is_none());
}

/// A photo developed by a build that didn't note its raw, whose record that build deleted, so that the other device dropped it:
/// the raw is read once and the record sent again, and the photo is back there from the file iCloud Drive still has.
#[test]
fn a_photo_dropped_elsewhere_comes_back() {
    let root = temp_dir("raw-back");
    let mut cloud = Cloud::default();
    let (mut a, mut b) = (with_drive(&root, "a"), with_drive(&root, "b"));
    let on_a = import_raw(&mut a, "IMG_0001.cr3");
    let on_a_too = import_raw(&mut a, "IMG_0002.cr3");
    album_of(&mut a, "Trip", &[on_a, on_a_too]);
    a.sync(&mut cloud);
    b.sync(&mut cloud);
    drive_sync(&[&a, &b]);
    assert_eq!(bring(&mut b)["added"], 2);
    settled(&mut [&mut a, &mut b], &mut cloud);

    // what the old build did: the photo's record deleted, its album's naming the DNG, and so b's photo gone
    let key = key_of(&a, on_a);
    develop_on(&mut a, on_a);
    forget_note(&mut a.s, on_a);
    let name = crate::icloud::record_name("edit", &key);
    cloud.records.remove(&name).unwrap();
    cloud.change(&name, true);
    a.tags.remove(&name);
    let (album, r) = cloud.records.iter_mut().find(|(_, r)| r.kind == "album").unwrap();
    (r.data, r.tag) = (r.data.replace(&key, &key_of(&a, on_a)), r.tag + 1);
    let sent =
        Sent { name: album.clone(), kind: r.kind.clone(), key: r.key.clone(), hash: lightcraft_preview::hash_bytes(r.data.as_bytes()).to_string() };
    a.tags.insert(album.clone(), r.tag);
    cloud.change(&sent.name, false);
    a.cursor = cloud.seq;
    a.s.icloud_sent(&[sent], &[name]);
    b.sync(&mut cloud);
    assert_eq!((b.s.catalog.photos().count(), members(&b, "Trip").len()), (1, 1), "dropped on b");

    rate(&mut a, on_a, 4);
    // (the app, updated, opens the library)
    a.s.close_library().unwrap();
    a = reopened(a, &root, "a");
    a.sync(&mut cloud);
    assert!(cloud.records.values().any(|r| r.kind == "edit" && r.key == key), "sent again, by its raw");
    b.sync(&mut cloud);
    drive_sync(&[&a, &b]);
    assert_eq!(bring(&mut b)["added"], 1);
    settled(&mut [&mut a, &mut b], &mut cloud);
    let on_b = b.s.catalog.photos().find(|p| p.rating == 4).map(|p| p.id).expect("back, with its rating");
    assert!(members(&b, "Trip").contains(&on_b), "and in its album");
    assert_eq!((members(&a, "Trip").len(), members(&b, "Trip").len()), (2, 2));
}

/// The device after the app was started again.
fn reopened(old: Device, root: &Path, name: &str) -> Device {
    let Device { s, clock, cursor, tags, epoch, .. } = old;
    drop(s);
    let root = root.join(name);
    let mut s = Session::new().with_fs();
    s.open_library(root.join("lib"), false).unwrap();
    s.set_photo_library_staging(Some(root.join("staging")));
    let c = clock.clone();
    s.icloud_set_clock(Box::new(move || c.load(Ordering::SeqCst)));
    let mut d = Device { s, root, clock, cursor, tags, epoch };
    d.s.execute("icloud.folder", &json!({"path": drive(&d).to_string_lossy()})).unwrap();
    d
}

/// Developed by the old build and not synced since: the record the cloud still has says which raw it is, even while iCloud Drive
/// keeps that raw elsewhere. Nothing is deleted, and an edit made here travels.
#[test]
fn a_record_the_cloud_still_has_is_kept() {
    for away in [false, true] {
        let root = temp_dir(&format!("raw-kept-{away}"));
        let mut cloud = Cloud::default();
        let (mut a, mut b) = (with_drive(&root, "a"), with_drive(&root, "b"));
        let on_a = import_raw(&mut a, "IMG_0001.cr3");
        a.sync(&mut cloud);
        b.sync(&mut cloud);
        drive_sync(&[&a, &b]);
        bring(&mut b);
        settled(&mut [&mut a, &mut b], &mut cloud);
        develop_on(&mut a, on_a);
        forget_note(&mut a.s, on_a);
        let raw = PathBuf::from(a.s.catalog.photo(on_a).unwrap().kept_path().unwrap());
        if away {
            std::fs::remove_file(&raw).unwrap();
        }
        a.s.close_library().unwrap();
        a = reopened(a, &root, "a");
        assert_eq!(a.s.icloud_changes().delete, Vec::<String>::new(), "away: {away}");
        let note = a.s.catalog.photo(on_a).unwrap().converted_from.clone().expect("noted from the record");
        let bytes = raw_bytes("IMG_0001.cr3");
        assert_eq!((note.name.as_str(), note.size), ("IMG_0001.cr3", if away { 0 } else { bytes.len() as u64 }));
        a.s.execute("develop.set", &json!({"ids": [on_a.0], "control": "light.exposure", "value": 0.5})).unwrap();
        settled(&mut [&mut a, &mut b], &mut cloud);
        assert_eq!(b.s.catalog.photo(only(&b)).unwrap().develop.light.exposure, 0.5);
        // that raw imported is still this photo
        let again = a.root.join("camera/again.cr3");
        std::fs::write(&again, bytes).unwrap();
        let r = a.s.execute("library.import", &json!({"paths": [again.to_string_lossy()], "mode": "copy"})).unwrap();
        assert_eq!((&r["imported"], &r["duplicates"][0]["existing"]), (&json!([]), &json!(on_a.0)), "away: {away}: {r}");
    }
}

/// A picture of the Photos library: its edits go both ways after it was developed on one device or both.
#[test]
fn edits_of_a_developed_photos_library_raw_travel() {
    let root = temp_dir("raw-asset");
    let mut cloud = Cloud::default();
    let (mut a, mut b) = (Device::new(&root, "a"), Device::new(&root, "b"));
    let open = |d: &mut Device, asset: &str| {
        let p = d.root.join("staging").join("IMG_0001.cr3");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, raw_bytes("IMG_0001.cr3")).unwrap();
        d.s.execute("photoLibrary.open", &json!({"asset": asset, "path": p.to_string_lossy(), "cloud": "CLOUD-1"})).unwrap()
    };
    let on_a = id_of(&open(&mut a, "A-1"));
    develop_on(&mut a, on_a);
    a.s.execute("develop.set", &json!({"control": "light.exposure", "value": 0.7})).unwrap();
    a.sync(&mut cloud);
    let record = cloud.records.values().find(|r| r.kind == "edit").expect("sent").clone();
    let data: Value = serde_json::from_str(&record.data).unwrap();
    assert_eq!((data["asset"].as_str(), data["name"].as_str()), (Some("CLOUD-1"), Some("IMG_0001.cr3")));

    b.sync(&mut cloud);
    let r = open(&mut b, "B-1");
    assert_eq!((r["local"].as_bool(), r["synced"].as_bool()), (Some(false), Some(true)), "{r}");
    let on_b = id_of(&r);
    assert_eq!(b.s.catalog.photo(on_b).unwrap().develop.light.exposure, 0.7);
    develop_on(&mut b, on_b);
    b.s.execute("develop.set", &json!({"control": "light.exposure", "value": 0.2})).unwrap();
    settled(&mut [&mut b, &mut a], &mut cloud);
    assert_eq!(a.s.catalog.photo(on_a).unwrap().develop.light.exposure, 0.2);
}

/// Moving into iCloud Drive takes the raw there, and the photo is shown from its DNG as before.
#[test]
fn a_developed_raw_moves_into_icloud_drive() {
    let root = temp_dir("raw-move");
    let mut cloud = Cloud::default();
    let (mut a, mut b) = (Device::new(&root, "a"), with_drive(&root, "b"));
    let id = import_raw(&mut a, "IMG_0001.cr3");
    develop_on(&mut a, id);
    let copy = PhotoId(a.s.execute("photo.virtualCopy", &json!({"ids": [id.0]})).unwrap()["ids"][0].as_u64().unwrap());
    let dng = path_of(&a, id);
    std::fs::create_dir_all(drive(&a)).unwrap();
    a.s.execute("icloud.folder", &json!({"path": drive(&a).to_string_lossy()})).unwrap();
    let st = a.s.execute("icloud.photos", &json!({"on": true})).unwrap();
    assert_eq!((st["movable"]["photos"].as_u64(), st["movable"]["bytes"].as_u64()), (Some(1), Some(raw_bytes("IMG_0001.cr3").len() as u64)), "{st}");
    let r = a.s.execute("icloud.moveIn", &json!({})).unwrap();
    assert_eq!((r["moved"].as_u64(), r["left"].as_u64()), (Some(1), Some(0)), "{r}");
    assert!(walk(&a.root.join("lib/Originals")).is_empty(), "moved");
    for id in [id, copy] {
        let p = a.s.catalog.photo(id).unwrap();
        let raw = Path::new(p.kept_path().unwrap());
        assert!(raw.starts_with(drive(&a)) && raw.is_file(), "{}", raw.display());
        assert_eq!((path_of(&a, id), p.preview_only.is_none()), (dng.clone(), true), "still shown from its DNG");
    }
    a.sync(&mut cloud);
    b.sync(&mut cloud);
    drive_sync(&[&a, &b]);
    assert_eq!(bring(&mut b)["added"], 1);
    assert!(path_of(&b, only(&b)).ends_with("IMG_0001.cr3"));
    settled(&mut [&mut a, &mut b], &mut cloud);
}

/// What was found in a photo is kept by the DNG shown here, and travels by the raw.
#[test]
fn what_was_found_in_a_developed_raw_travels_by_the_raw() {
    use crate::vision::portable_bits::VECTOR;
    use lightcraft_vision::fake::FakeEmbedder;
    let root = temp_dir("raw-analysis");
    let mut cloud = Cloud::default();
    let (mut a, mut b) = (with_drive(&root, "a"), with_drive(&root, "b"));
    for d in [&mut a, &mut b] {
        d.s.vision.set_embedder(Arc::new(FakeEmbedder));
    }
    let on_a = import_raw(&mut a, "IMG_0001.cr3");
    let raw = key_of(&a, on_a);
    develop_on(&mut a, on_a);
    a.s.execute("vision.index", &json!({"wait": true})).unwrap();
    assert_eq!(parts(&a, &key_of(&a, on_a)) & VECTOR, VECTOR);
    a.sync(&mut cloud);
    assert!(cloud.records.values().any(|r| r.kind == "analysis" && r.key == raw), "{:?}", cloud.records.keys());

    // taken by a device that shows the raw, and by one that shows a DNG of its own
    b.sync(&mut cloud);
    drive_sync(&[&a, &b]);
    bring(&mut b);
    b.sync(&mut cloud);
    assert_eq!(parts(&b, &raw) & VECTOR, VECTOR);
    settled(&mut [&mut a, &mut b], &mut cloud);
    let mut c = with_drive(&root, "c");
    c.s.vision.set_embedder(Arc::new(FakeEmbedder));
    let on_c = import_raw(&mut c, "IMG_0001.cr3");
    develop_on(&mut c, on_c);
    c.sync(&mut cloud);
    assert_eq!(parts(&c, &key_of(&c, on_c)) & VECTOR, VECTOR, "under the DNG it shows");
    assert!(cloud.records.values().any(|r| r.kind == "analysis" && r.key == raw), "never deleted");
}
