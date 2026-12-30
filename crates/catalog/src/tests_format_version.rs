//! Issue #102: catalog format versions. Older formats load and are upgraded; a newer format is
//! refused with a clear error and left untouched (never read in part, truncated or set aside).

use crate::journal::{LOG, SNAPSHOT, VERSION, encode_record};
use crate::*;

fn photo(c: &mut Catalog) -> Op {
    let id = c.alloc_photo_id();
    Op::AddPhoto { photo: Box::new(Photo::new(id, Source::File { path: format!("/p/{}.jpg", id.0) }, "p.jpg", "JPEG", 4, 3, "2026-01-01")) }
}

/// A catalog with two photos and the log line for a third op on top of it.
fn legacy_parts() -> (Catalog, String, Catalog) {
    let mut c = Catalog::new();
    for _ in 0..2 {
        let op = photo(&mut c);
        c.apply(op).unwrap();
    }
    let base = c.clone();
    let id = c.photos().next().unwrap().id;
    let op = Op::SetRating { id, rating: 4 };
    c.apply(op.clone()).unwrap();
    (base, format!("{}\n", encode_record(3, &op)), c)
}

/// `catalog.snap` as this fork's builds of format 13 on write it, at stamp `version`: its settings as what differs from
/// the `defaults` in its header (upstream's snapshots never name them).
fn fork_snap(version: u32, catalog: &Catalog) -> Vec<u8> {
    let mut m = MemStore::new();
    journal::write_backup(&mut m, SNAPSHOT, catalog).unwrap();
    let text = String::from_utf8(m.get(SNAPSHOT).unwrap()).unwrap();
    assert!(text.contains("\"defaults\":"), "a compact snapshot");
    text.replacen(&format!("\"version\":{VERSION},"), &format!("\"version\":{version},"), 1).into_bytes()
}

fn snapshot_version(m: &MemStore) -> u64 {
    let v: serde_json::Value = serde_json::from_slice(&m.get(SNAPSHOT).unwrap()).unwrap();
    v["version"].as_u64().unwrap()
}

#[test]
fn v1_library_loads_and_is_upgraded() {
    let (base, log, full) = legacy_parts();
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":1,\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes());
    m.set(LOG, log.into_bytes());
    let (mut j, c, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(c.to_snapshot(), full.to_snapshot());
    assert_eq!((r.replayed, r.upgraded_from), (1, Some(1)));
    // rewritten in this format before anything is appended
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
    assert!(m.get(LOG).unwrap().is_empty());
    assert_eq!(j.seq(), 3);
    j.append(&[Op::SetLabelName { label: ColorLabel::ALL[0], name: Some("x".into()) }]).unwrap();
    drop(j);
    let (_, _, r) = Journal::open(Box::new(m)).unwrap();
    assert_eq!((r.replayed, r.upgraded_from), (1, None));
}

/// A library saved before albums could be ordered by hand opens as it was and is rewritten in the current format.
#[test]
fn v2_library_loads_and_is_upgraded() {
    let (base, log, full) = legacy_parts();
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":2,\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes());
    m.set(LOG, log.into_bytes());
    let (_, c, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(c.to_snapshot(), full.to_snapshot());
    assert_eq!((r.replayed, r.upgraded_from), (1, Some(2)));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

/// A library saved before keywords could be listed on their own opens as it was and is rewritten
/// in the current format.
#[test]
fn v3_library_loads_and_is_upgraded() {
    let (base, log, full) = legacy_parts();
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":3,\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes());
    m.set(LOG, log.into_bytes());
    let (_, c, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(c.to_snapshot(), full.to_snapshot());
    assert_eq!((r.replayed, r.upgraded_from), (1, Some(3)));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

/// Before it merged upstream's formats 3..7, this fork wrote `SetServerPath` (now format 10) as
/// format 3: such a library opens with its server paths and is rewritten in the current format.
#[test]
fn fork_v3_library_with_server_paths_loads_and_is_upgraded() {
    let (base, _, _) = legacy_parts();
    let id = base.photos().next().unwrap().id;
    let op = Op::SetServerPath { id, path: Some("Photos/IMG_1.jpg".into()) };
    let mut full = base.clone();
    full.apply(op.clone()).unwrap();
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":3,\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes());
    m.set(LOG, format!("{}\n", encode_record(3, &op)).into_bytes());
    let (_, c, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(c.to_snapshot(), full.to_snapshot());
    assert_eq!((r.replayed, r.upgraded_from), (1, Some(3)));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

/// A format 10 library (before the Hidden album) opens with every photo shown, and is upgraded.
#[test]
fn v10_library_loads_with_nothing_hidden_and_is_upgraded() {
    let (base, _, _) = legacy_parts();
    let id = base.photos().next().unwrap().id;
    let op = Op::SetServerPath { id, path: Some("Photos/IMG_1.jpg".into()) };
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":10,\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes());
    m.set(LOG, format!("{}\n", encode_record(3, &op)).into_bytes());
    let (_, c, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(r.upgraded_from, Some(10));
    assert!(c.photos().all(|p| !p.hidden));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

/// A format 13 library (before Keep Originals Where They Are) opens with every original in the library's care, and is
/// upgraded.
#[test]
fn v13_library_loads_with_no_origins_and_is_upgraded() {
    let (base, _, _) = legacy_parts();
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":13,\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes());
    let (_, c, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(r.upgraded_from, Some(13));
    assert!(c.photos().all(|p| p.origin.is_none()));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

/// Every older format number opens and is rewritten in this one: this fork's line (formats 10 to 14: server paths,
/// Hidden, video clips, compact snapshots, origins) and upstream's (formats 10 to 13: masks on the photo, lens
/// database profiles, shared grids, Lens Blur) use the same numbers for different fields, and a library of either
/// line loads, since every field either one added is `#[serde(default)]`.
#[test]
fn every_older_format_number_loads_and_is_upgraded() {
    for v in 1..VERSION {
        let (base, log, full) = legacy_parts();
        let m = MemStore::new();
        m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":{v},\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes());
        m.set(LOG, log.into_bytes());
        let (_, c, r) = Journal::open(Box::new(m.clone())).unwrap_or_else(|e| panic!("v{v}: {e}"));
        assert_eq!(c.to_snapshot(), full.to_snapshot(), "v{v}");
        assert_eq!((r.replayed, r.upgraded_from), (1, Some(v)), "v{v}");
        assert_eq!(snapshot_version(&m), u64::from(VERSION), "v{v}");
    }
}

/// A library of upstream's formats 10 to 13 opens with its masks on the photo, its lens database profile and its
/// Lens Blur fields, and is rewritten in this format.
#[test]
fn upstream_v10_to_v13_library_keeps_its_fields_and_is_upgraded() {
    let mut c = Catalog::new();
    let op = photo(&mut c);
    let Op::AddPhoto { photo: mut p } = op else { panic!("photo() adds a photo") };
    let id = p.id;
    let mut s = lightcraft_develop::DevelopSettings::default();
    s.masks.push(lightcraft_develop::Mask { id: 1, on_photo: true, ..Default::default() });
    s.lens_blur.transition = 0.25;
    s.lens_blur.focus_mask = Some(1);
    p.develop = std::sync::Arc::new(s);
    p.embedded_lens = Some(Box::new(lightcraft_develop::EmbeddedLens { source: lightcraft_develop::LensSource::Database, ..Default::default() }));
    c.apply(Op::AddPhoto { photo: p }).unwrap();
    let snap = c.to_snapshot();
    for v in 10..=13 {
        let m = MemStore::new();
        m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":{v},\"seq\":1,\"catalog\":{snap}}}\n").into_bytes());
        let (_, loaded, r) = Journal::open(Box::new(m.clone())).unwrap_or_else(|e| panic!("v{v}: {e}"));
        let p = loaded.photo(id).unwrap();
        assert!(p.develop.masks.first().is_some_and(|m| m.on_photo), "v{v}: the mask stays on the photo");
        assert_eq!((p.develop.lens_blur.transition, p.develop.lens_blur.focus_mask), (0.25, Some(1)), "v{v}");
        assert_eq!(p.embedded_lens.as_ref().map(|l| l.source), Some(lightcraft_develop::LensSource::Database), "v{v}");
        assert_eq!(r.upgraded_from, Some(v));
        assert_eq!(snapshot_version(&m), u64::from(VERSION));
        assert_eq!(loaded.to_snapshot(), c.to_snapshot(), "v{v}");
    }
}

/// A library of upstream's formats 14 and 15 (merged into this fork as v28) opens with a burst arranged by hand and
/// the denoiser pinned to a photo, and is rewritten in this format. Its pins are kept: only settings with denoise and
/// no pin ask for the previous model.
#[test]
fn upstream_v14_and_v15_library_keeps_its_fields_and_is_upgraded() {
    let mut c = Catalog::new();
    let op = photo(&mut c);
    let Op::AddPhoto { photo: mut p } = op else { panic!("photo() adds a photo") };
    let id = p.id;
    let pin = DenoiseModelPin { id: "upstream".into(), version: "3".into(), sha256: None };
    let mut s = DevelopSettings::default();
    s.enhance.denoise = 30.0;
    s.enhance.denoise_model = Some(pin.clone());
    p.develop = Arc::new(s);
    p.analysis = Some(Box::new(Analysis { group: Some(1), rank: Some(2), ..Default::default() }));
    c.apply(Op::AddPhoto { photo: p }).unwrap();
    let snap = c.to_snapshot();
    for v in 14..=15 {
        let m = MemStore::new();
        m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":{v},\"seq\":1,\"catalog\":{snap}}}\n").into_bytes());
        let (_, loaded, r) = Journal::open(Box::new(m.clone())).unwrap_or_else(|e| panic!("v{v}: {e}"));
        let p = loaded.photo(id).unwrap();
        assert_eq!(p.develop.enhance.denoise_model.as_ref(), Some(&pin), "v{v}");
        assert_eq!(p.analysis.as_deref().copied().and_then(|a| a.rank), Some(2), "v{v}");
        assert_eq!(r.upgraded_from, Some(v));
        assert_eq!(snapshot_version(&m), u64::from(VERSION));
        assert_eq!(loaded.to_snapshot(), c.to_snapshot(), "v{v}");
    }
}

/// A library of this fork's format 21 (before upstream's denoiser pins came in) with a denoise edit opens only with
/// the previous model given, and its edit is pinned to it in the upgraded snapshot.
#[test]
fn fork_v21_library_pins_its_denoise_edits_when_upgraded() {
    let mut c = Catalog::new();
    let op = photo(&mut c);
    let Op::AddPhoto { photo: mut p } = op else { panic!("photo() adds a photo") };
    let id = p.id;
    Arc::make_mut(&mut p.develop).enhance.denoise = 20.0;
    c.apply(Op::AddPhoto { photo: p }).unwrap();
    let m = MemStore::new();
    m.set(SNAPSHOT, fork_snap(21, &c));
    assert!(matches!(Journal::open(Box::new(m.clone())), Err(CatalogError::Invalid(why)) if why.contains("previous denoise model")));
    let pin = DenoiseModelPin { id: "before".into(), version: "1".into(), sha256: None };
    let (_, loaded, r) = Journal::open_with_legacy_denoise(Box::new(m.clone()), || Ok(pin.clone())).unwrap();
    assert_eq!(r.upgraded_from, Some(21));
    assert_eq!(loaded.photo(id).unwrap().develop.enhance.denoise_model.as_ref(), Some(&pin));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

/// A library of this fork's formats 13 and 14 (compact snapshots: the settings as what differs from the header's
/// `defaults`) opens as it was and is rewritten in this format.
#[test]
fn fork_v13_and_v14_compact_library_loads_and_is_upgraded() {
    let m = MemStore::new();
    let (mut j, mut c, _) = Journal::open(Box::new(m.clone())).unwrap();
    let op = photo(&mut c);
    c.apply(op.clone()).unwrap();
    let id = c.photos().next().unwrap().id;
    let rate = Op::SetRating { id, rating: 5 };
    c.apply(rate.clone()).unwrap();
    j.append(&[op, rate]).unwrap();
    j.snapshot(&c).unwrap();
    let written = String::from_utf8(m.get(SNAPSHOT).unwrap()).unwrap();
    assert!(written.contains("\"defaults\":"), "this build writes compact snapshots");
    let current = format!("\"version\":{VERSION},");
    for v in [13, 14] {
        let older = MemStore::new();
        older.set(SNAPSHOT, written.replacen(&current, &format!("\"version\":{v},"), 1).into_bytes());
        let (_, loaded, r) = Journal::open(Box::new(older.clone())).unwrap_or_else(|e| panic!("v{v}: {e}"));
        assert_eq!(loaded.to_snapshot(), c.to_snapshot(), "v{v}");
        assert_eq!(r.upgraded_from, Some(v));
        assert_eq!(snapshot_version(&older), u64::from(VERSION));
    }
}

/// A format 11 library (the Hidden album, this fork) opens with its hidden photos still hidden.
#[test]
fn fork_v11_library_keeps_hidden_photos() {
    let (mut base, _, _) = legacy_parts();
    let id = base.photos().next().unwrap().id;
    base.apply(Op::SetHidden { id, hidden: true }).unwrap();
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":11,\"seq\":3,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes());
    let (_, c, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(r.upgraded_from, Some(11));
    assert!(c.photo(id).is_some_and(|p| p.hidden));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

/// A photo's origin is kept through the snapshot and the log, and travels in `AddPhoto`.
#[test]
fn origin_round_trips() {
    let mut c = Catalog::new();
    let Op::AddPhoto { mut photo } = photo(&mut c) else { panic!("photo() adds a photo") };
    photo.origin = Some(Box::new(Origin { kind: OriginKind::Photos, cloud: Some("ABC:001:XYZ".into()), device: 7 }));
    let op = Op::AddPhoto { photo: photo.clone() };
    let back: Op = serde_json::from_str(&serde_json::to_string(&op).unwrap()).unwrap();
    assert_eq!(back, op);
    let mut d = Catalog::new();
    d.apply(op).unwrap();
    let snap = Catalog::from_snapshot(&d.to_snapshot()).unwrap();
    assert_eq!(snap.photo(photo.id).and_then(|p| p.origin.clone()), photo.origin);
}

/// v24 (card #573): the file a photo developed through a stand-in DNG was developed from is kept in the catalog (before, only
/// in the engine's `stand-ins.json`): it lasts through the log and the snapshot, undo takes it back, and it stays on this
/// device (a path, like the photo's file), out of what is synced.
#[test]
fn v24_keeps_the_original_of_a_stand_in() {
    let m = MemStore::new();
    let (mut j, mut c, _) = Journal::open(Box::new(m.clone())).unwrap();
    let add = photo(&mut c);
    let Op::AddPhoto { photo: added } = &add else { panic!("photo() adds a photo") };
    let id = added.id;
    c.apply(add.clone()).unwrap();
    let kept = "/Trip/DSC_0001.ORF";
    let op = Op::SetStandIn { id, path: Some(kept.into()) };
    assert_eq!(c.apply(op.clone()).unwrap(), Op::SetStandIn { id, path: None }, "undo forgets it");
    assert_eq!(c.photo(id).unwrap().kept_path(), Some(kept));
    j.append(&[add, op]).unwrap();
    drop(j);
    let (mut j, from_log, _) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(from_log.photo(id).unwrap().kept_path(), Some(kept), "from the log");
    j.snapshot(&from_log).unwrap();
    drop(j);
    let (_, from_snapshot, _) = Journal::open(Box::new(m.clone())).unwrap();
    let p = from_snapshot.photo(id).unwrap();
    assert_eq!(p.kept_path(), Some(kept), "from the snapshot");
    assert!(crate::sync::portable(p).stand_in_for.is_none(), "not sent to the server");
    assert!(crate::sync::key_of(&Op::SetStandIn { id, path: None }).is_none(), "nor is the op");
    // a photo of no stand-in writes nothing of it
    assert!(!serde_json::to_string(&photo(&mut Catalog::new())).unwrap().contains("stand_in_for"));
}

/// A photo an import converted keeps what its file was made from, through the log, the snapshot and the sync protocol, and is known
/// by both contents.
#[test]
fn v25_keeps_what_a_photo_was_converted_from() {
    let m = MemStore::new();
    let (mut j, mut c, _) = Journal::open(Box::new(m.clone())).unwrap();
    let Op::AddPhoto { photo: mut added } = photo(&mut c) else { panic!("photo() adds a photo") };
    let id = added.id;
    let from = ConvertedFrom { hash: "aa11".into(), size: 25_000_000, name: "IMG_1.CR3".into(), format: "CR3".into() };
    (added.content_hash, added.file_size, added.converted_from) = (Some("bb22".into()), 15_000_000, Some(Box::new(from.clone())));
    let add = Op::AddPhoto { photo: added };
    c.apply(add.clone()).unwrap();
    j.append(std::slice::from_ref(&add)).unwrap();
    drop(j);
    let (mut j, from_log, _) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(from_log.photo(id).unwrap().converted_from.as_deref(), Some(&from), "from the log");
    j.snapshot(&from_log).unwrap();
    drop(j);
    let (_, from_snapshot, _) = Journal::open(Box::new(m.clone())).unwrap();
    let p = from_snapshot.photo(id).unwrap();
    assert_eq!(p.converted_from.as_deref(), Some(&from), "from the snapshot");
    assert_eq!(p.content_hashes().collect::<Vec<_>>(), [(15_000_000, "bb22"), (25_000_000, "aa11")]);
    assert_eq!(crate::sync::portable(p).converted_from.as_deref(), Some(&from), "sent to the server");
    assert!(!serde_json::to_string(&photo(&mut Catalog::new())).unwrap().contains("converted_from"), "nothing for another photo");
}

/// v26 (card #1055): Convert to DNG says in its relink what the new file was made of. It lasts through the log, undo takes it back,
/// a relink to the same file elsewhere leaves it, and it stays on this device, as the op does.
#[test]
fn v26_a_relink_says_what_the_new_file_was_made_of() {
    let m = MemStore::new();
    let (mut j, mut c, _) = Journal::open(Box::new(m.clone())).unwrap();
    let add = photo(&mut c);
    let Op::AddPhoto { photo: added } = &add else { panic!("photo() adds a photo") };
    let (id, before) = (added.id, (**added).clone());
    c.apply(add.clone()).unwrap();
    let from = Box::new(ConvertedFrom { hash: "aa11".into(), size: 25_000_000, name: "IMG_1.CR3".into(), format: "CR3".into() });
    let relink = |path: &str, format: Option<&str>, converted_from| Op::Relink {
        id,
        file_name: "IMG_1.dng".into(),
        source: Source::File { path: path.into() },
        format: format.map(str::to_string),
        converted_from,
        kind: None,
    };
    let converted = relink("/a/IMG_1.dng", Some("DNG"), Some(from.clone()));
    let undo = c.apply(converted.clone()).unwrap();
    assert_eq!((c.photo(id).unwrap().camera_format(), c.photo(id).unwrap().format.as_str()), ("CR3", "DNG"));
    let moved = relink("/b/IMG_1.dng", None, None);
    let back = c.apply(moved.clone()).unwrap();
    assert_eq!(c.photo(id).unwrap().converted_from.as_ref(), Some(&from), "the same file elsewhere");
    j.append(&[add, converted, moved]).unwrap();
    drop(j);
    let (_, from_log, _) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(from_log.photo(id).unwrap().converted_from.as_ref(), Some(&from), "from the log");
    c.apply(back).unwrap();
    c.apply(undo.clone()).unwrap();
    assert_eq!((c.photo(id).unwrap().converted_from.as_ref(), &c.photo(id).unwrap().format), (None, &before.format), "undone");
    assert!(crate::sync::key_of(&undo).is_none(), "not sent to the server");
}

/// Before upstream's own format 9 (the preview-only stamp), this fork wrote `SetServerPath` as format 9:
/// such a library opens with its server paths and is rewritten as format 10.
#[test]
fn fork_v9_library_with_server_paths_loads_and_is_upgraded() {
    let (base, _, _) = legacy_parts();
    let id = base.photos().next().unwrap().id;
    let op = Op::SetServerPath { id, path: Some("Photos/IMG_1.jpg".into()) };
    let mut full = base.clone();
    full.apply(op.clone()).unwrap();
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":9,\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes());
    m.set(LOG, format!("{}\n", encode_record(3, &op)).into_bytes());
    let (_, c, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(c.to_snapshot(), full.to_snapshot());
    assert_eq!((r.replayed, r.upgraded_from), (1, Some(9)));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

/// A v6 library (before preview-only photos recorded which version decided it, #662) opens with
/// an empty stamp on its preview-only photos, so they are rechecked once, and is rewritten in the
/// current format.
#[test]
fn v6_preview_only_photo_loads_unstamped_and_is_upgraded() {
    let mut c = Catalog::new();
    let id = c.alloc_photo_id();
    let mut p = Photo::new(id, Source::File { path: "/p/a.cr3".into() }, "a.cr3", "CR3", 160, 120, "2026-01-01");
    p.kind = MediaKind::Raw;
    p.preview_only = Some("Cr3 files are not decoded yet".into());
    c.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    let snap = c.to_snapshot();
    assert!(!snap.contains("preview_checked"), "an empty stamp isn't written");
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":6,\"seq\":1,\"catalog\":{snap}}}\n").into_bytes());
    let (_, loaded, r) = Journal::open(Box::new(m.clone())).unwrap();
    let p = loaded.photo(id).unwrap();
    assert_eq!(p.preview_only.as_deref(), Some("Cr3 files are not decoded yet"));
    assert_eq!(p.preview_checked, "");
    assert_eq!(r.upgraded_from, Some(6));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

#[test]
fn versionless_log_only_library_is_upgraded() {
    let mut c = Catalog::new();
    let op = photo(&mut c);
    c.apply(op.clone()).unwrap();
    let m = MemStore::new();
    m.set(LOG, format!("{}\n", encode_record(1, &op)).into_bytes());
    let (_, loaded, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(loaded.to_snapshot(), c.to_snapshot());
    assert_eq!(r.upgraded_from, Some(0));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

/// A new library gets a snapshot in this format at once, so an older build never sees a bare log
/// it would read in part.
#[test]
fn new_library_is_written_in_this_format() {
    let m = MemStore::new();
    let (_, _, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert!(r.created);
    assert_eq!(r.upgraded_from, None);
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

fn assert_refused_untouched(m: &MemStore) {
    let before = m.files.lock().unwrap().clone();
    let e = Journal::open(Box::new(m.clone())).err().expect("refused");
    assert!(matches!(e, CatalogError::Newer(_)), "{e:?}");
    let msg = e.to_string();
    assert!(msg.contains("newer version of LightCraft") && msg.contains("left unchanged"), "{msg}");
    assert_eq!(*m.files.lock().unwrap(), before, "nothing modified, nothing renamed");
}

#[test]
fn newer_snapshot_is_refused_untouched() {
    let (base, log, _) = legacy_parts();
    let m = MemStore::new();
    m.set(
        SNAPSHOT,
        format!("{{\"format\":\"lightcraft-catalog\",\"version\":{},\"seq\":2,\"catalog\":{}}}\n", VERSION + 1, base.to_snapshot()).into_bytes(),
    );
    m.set(LOG, log.into_bytes());
    assert_refused_untouched(&m);
    // even when its catalog doesn't parse as this version's
    let m = MemStore::new();
    m.set(
        SNAPSHOT,
        format!("{{\"format\":\"lightcraft-catalog\",\"version\":{},\"seq\":2,\"catalog\":{{\"photos\":7}}}}\n", VERSION + 1).into_bytes(),
    );
    assert_refused_untouched(&m);
    let e = Journal::open(Box::new(m)).err().unwrap().to_string();
    assert!(e.contains(&format!("v{}", VERSION + 1)), "{e}");
}

/// The header is read from the bytes before `"catalog":`; a file laid out otherwise is still read whole, and the
/// refusals are the same either way.
#[test]
fn snapshot_header_is_read_from_the_prefix_or_the_whole_file() {
    let (base, _, _) = legacy_parts();
    let cat = base.to_snapshot();
    let head = format!("\"format\":\"lightcraft-catalog\",\"version\":{VERSION},\"seq\":2");
    // catalog first, header after: the prefix holds no header, the whole file does
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"catalog\":{cat},{head}}}\n").into_bytes());
    let (_, c, r) = Journal::open(Box::new(m)).unwrap();
    assert_eq!((c.to_snapshot(), r.snapshot_seq), (cat.clone(), 2));
    // spaces around the header's keys
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{ {head} , \"catalog\" : {cat} }}\n").into_bytes());
    assert_eq!(Journal::open(Box::new(m)).unwrap().1.to_snapshot(), cat);
    // another format, refused from the prefix alone
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"format\":\"other\",\"version\":1,\"seq\":0,\"catalog\":{cat}}}\n").into_bytes());
    let e = Journal::open(Box::new(m)).err().unwrap();
    assert!(matches!(e, CatalogError::Corrupt(_)) && e.to_string().contains("not a LightCraft catalog"), "{e}");
    // a `"catalog":` inside the format string cuts the prefix short: read whole, refused the same
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"format\":\"a\\\"catalog\\\":b\",\"version\":1,\"seq\":0,\"catalog\":{cat}}}\n").into_bytes());
    let e = Journal::open(Box::new(m)).err().unwrap();
    assert!(matches!(e, CatalogError::Corrupt(_)) && e.to_string().contains("not a LightCraft catalog"), "{e}");
    // no header at all, or no JSON: corrupt
    for bytes in [b"{\"catalog\":{}}\n".to_vec(), b"\"catalog\":".to_vec(), Vec::new(), b"{\"format\":\"lightcraft-catalog\",".to_vec()] {
        let m = MemStore::new();
        m.set(SNAPSHOT, bytes);
        let e = Journal::open(Box::new(m)).err().unwrap();
        assert!(matches!(e, CatalogError::Corrupt(_)), "{e:?}");
    }
}

/// Issue #3962: `catalog.snap` at stamp `version` holding `base`, with `extra` spliced in as more
/// top-level members (empty: an ordinary snapshot).
fn snap_at(version: u32, base: &Catalog, extra: &str) -> Vec<u8> {
    format!("{{\"format\":\"lightcraft-catalog\",\"version\":{version},{extra}\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes()
}

/// The readable stamps the layout tests run at: this build's and an older one.
const READABLE: [u32; 2] = [VERSION, VERSION - 1];

/// A snapshot at a readable stamp with a top-level key this format never writes (a fork that kept
/// its photos elsewhere) is refused untouched, not loaded as a catalog without them and then saved
/// over by the upgrade or the next snapshot (#3962). Before the fix the open succeeded.
#[test]
fn unknown_top_level_key_is_refused_untouched() {
    let (base, log, _) = legacy_parts();
    for version in READABLE {
        for (key, extra) in [("segments", r#""segments":["0001.seg","0002.seg"],"#), ("photoIndex", r#""photoIndex":{"count":2},"#)] {
            let m = MemStore::new();
            m.set(SNAPSHOT, snap_at(version, &base, extra));
            m.set(LOG, log.clone().into_bytes());
            assert_refused_untouched(&m);
            let e = Journal::open(Box::new(m)).err().unwrap().to_string();
            assert!(e.contains(&format!("{key:?}")) && e.contains("layout isn't one this version reads"), "v{version}: {e}");
        }
    }
}

/// A `segments` folder next to an otherwise ordinary snapshot: the snapshot isn't the whole
/// library, so it is refused untouched (#3962). Also with no snapshot at all, where a new empty
/// one would otherwise be written beside the folder. Before the fix the open succeeded.
#[test]
fn segments_folder_is_refused_untouched() {
    let (base, log, _) = legacy_parts();
    for version in READABLE {
        let m = MemStore::new();
        m.set(SNAPSHOT, snap_at(version, &base, ""));
        m.set(LOG, log.clone().into_bytes());
        m.set("segments/0001.seg", b"photos live here".to_vec());
        assert_refused_untouched(&m);
        let e = Journal::open(Box::new(m)).err().unwrap().to_string();
        assert!(e.contains("\"segments\" folder") && e.contains("layout isn't one this version reads"), "v{version}: {e}");
    }
    // no snapshot, with and without a log: refused for the folder, and no catalog.snap or
    // catalog.log appears beside it
    for log in [None, Some(log)] {
        let m = MemStore::new();
        m.set("segments/0001.seg", b"photos live here".to_vec());
        if let Some(log) = &log {
            m.set(LOG, log.clone().into_bytes());
        }
        assert_refused_untouched(&m);
        let e = Journal::open(Box::new(m.clone())).err().unwrap().to_string();
        assert!(e.contains("\"segments\" folder") && e.contains("layout isn't one this version reads"), "log {}: {e}", log.is_some());
        assert_eq!(m.get(SNAPSHOT), None, "no snapshot written beside the folder");
        assert_eq!(m.get(LOG).is_some(), log.is_some(), "no log created");
    }
}

/// A store that can't tell whether a `segments` folder is there fails the open with that error,
/// before anything is written: guessing "no folder" would let the upgrade or a new snapshot save
/// over a library it couldn't see (#3962). With a snapshot and without one.
#[test]
fn a_folder_check_that_fails_stops_the_open_untouched() {
    let (base, log, _) = legacy_parts();
    for snap in [Some(snap_at(VERSION - 1, &base, "")), None] {
        let t = crate::tests_torn_append::Torn::default();
        if let Some(snap) = &snap {
            t.files.set(SNAPSHOT, snap.clone());
        }
        t.files.set(LOG, log.clone().into_bytes());
        t.folder_fails.store(true, std::sync::atomic::Ordering::SeqCst);
        let before = t.files.files.lock().unwrap().clone();
        let e = Journal::open(Box::new(t.clone())).err().expect("the open fails");
        assert!(matches!(&e, CatalogError::Io(m) if m.contains("folder listing refused")), "snapshot {}: {e:?}", snap.is_some());
        assert_eq!(*t.files.files.lock().unwrap(), before, "nothing written, nothing renamed");
        // the same store once it can answer: the library opens
        t.folder_fails.store(false, std::sync::atomic::Ordering::SeqCst);
        Journal::open(Box::new(t)).unwrap();
    }
}

/// A snapshot whose top level isn't an object is corrupt, not newer and not a catalog, and keeps
/// its bytes (#3962): an array, a string, a number or `null`, and an array that reads as the
/// stamp (`[format, version]`, which the header check takes) and so reaches the key check.
#[test]
fn non_object_snapshot_is_corrupt_and_untouched() {
    let stamp_array = format!("[\"lightcraft-catalog\",{VERSION}]\n");
    for top in ["[]", "\"lightcraft-catalog\"", "7", "null", stamp_array.as_str()] {
        let m = MemStore::new();
        m.set(SNAPSHOT, top.as_bytes().to_vec());
        let e = Journal::open(Box::new(m.clone())).err().expect("refused");
        assert!(matches!(&e, CatalogError::Corrupt(msg) if msg.starts_with(SNAPSHOT)), "{top:.20}: {e:?}");
        assert_eq!(m.get(SNAPSHOT).as_deref(), Some(top.as_bytes()), "{top:.20}: snapshot untouched");
        assert_eq!(m.get(LOG), None, "{top:.20}: no log created");
    }
}

/// The checks behind the one-pass read keep their order (#3989): a snapshot whose keys come in
/// another order than this build writes them, or whose catalog doesn't parse, still gets the
/// answer of stamp, then layout, then catalog — not the first problem the pass ran into.
#[test]
fn snapshot_checks_keep_their_order_off_the_one_pass_read() {
    let (base, log, full) = legacy_parts();
    let cat = base.to_snapshot();
    let open = |snap: String| {
        let m = MemStore::new();
        m.set(SNAPSHOT, snap.into_bytes());
        m.set(LOG, log.clone().into_bytes());
        (Journal::open(Box::new(m.clone())), m)
    };
    // the catalog first, the stamp last: still a readable library
    let (r, _) = open(format!("{{\"catalog\":{cat},\"seq\":2,\"version\":{VERSION},\"format\":\"lightcraft-catalog\"}}"));
    assert_eq!(r.unwrap().1.to_snapshot(), full.to_snapshot());
    // an unknown key after a catalog that doesn't parse: refused for the key, not corrupt
    let (r, m) = open(format!("{{\"format\":\"lightcraft-catalog\",\"version\":{VERSION},\"seq\":2,\"catalog\":{{\"photos\":7}},\"segments\":[]}}"));
    assert!(matches!(r.err(), Some(CatalogError::Newer(e)) if e.contains("\"segments\"")));
    assert_refused_untouched(&m);
    // a newer stamp after the catalog: refused for the version
    let (r, _) = open(format!("{{\"format\":\"lightcraft-catalog\",\"catalog\":{cat},\"seq\":2,\"version\":{}}}", VERSION + 1));
    assert!(matches!(r.err(), Some(CatalogError::Newer(e)) if e.contains(&format!("v{}", VERSION + 1))));
    // a key twice: corrupt, as the header check finds it
    let (r, _) = open(format!("{{\"format\":\"lightcraft-catalog\",\"version\":{VERSION},\"version\":{VERSION},\"seq\":2,\"catalog\":{cat}}}"));
    assert!(matches!(r.err(), Some(CatalogError::Corrupt(e)) if e.contains("duplicate field")));
}

/// The same refusal through the native store, where the folder is a real directory: the snapshot
/// and log keep their bytes and no file is added (#3962). Before the fix the open succeeded.
#[test]
fn segments_folder_on_disk_is_refused_untouched() {
    let (base, log, _) = legacy_parts();
    for version in READABLE {
        let dir = std::env::temp_dir().join(format!("lc-layout-{version}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("segments")).unwrap();
        std::fs::write(dir.join("segments").join("0001.seg"), b"photos live here").unwrap();
        let snap = snap_at(version, &base, "");
        std::fs::write(dir.join(SNAPSHOT), &snap).unwrap();
        std::fs::write(dir.join(LOG), log.as_bytes()).unwrap();
        let before = names(&dir);
        let e = Journal::open(Box::new(FsStore::open(&dir).unwrap())).err().expect("refused");
        assert!(matches!(e, CatalogError::Newer(_)), "{e:?}");
        assert_eq!(std::fs::read(dir.join(SNAPSHOT)).unwrap(), snap);
        assert_eq!(std::fs::read(dir.join(LOG)).unwrap(), log.as_bytes());
        assert_eq!(names(&dir), before, "no file added or renamed");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// The entries of `dir`, sorted (what an open may not add to or rename).
fn names(dir: &std::path::Path) -> Vec<std::ffi::OsString> {
    let mut v: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name()).collect();
    v.sort();
    v
}

/// The native store's `has_folder` on disk (#3962): a regular file named `segments` is no folder
/// (the library opens), a `segments` folder with no snapshot beside it is refused and no
/// `catalog.snap` or `catalog.log` is created, and a link to a folder counts as the folder.
#[test]
fn segments_entries_on_disk() {
    let (base, log, full) = legacy_parts();
    let dir = std::env::temp_dir().join(format!("lc-layout-entries-{}", std::process::id()));

    // a file called `segments`: no folder, the library opens
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("segments"), b"not a folder").unwrap();
    std::fs::write(dir.join(SNAPSHOT), snap_at(VERSION, &base, "")).unwrap();
    std::fs::write(dir.join(LOG), log.as_bytes()).unwrap();
    let mut store = FsStore::open(&dir).unwrap();
    assert!(!store.has_folder("segments").unwrap());
    let (_, c, _) = Journal::open(Box::new(store)).unwrap();
    assert_eq!(c.to_snapshot(), full.to_snapshot());
    assert_eq!(std::fs::read(dir.join("segments")).unwrap(), b"not a folder");

    // a `segments` folder and nothing else: refused, nothing created beside it
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("segments")).unwrap();
    std::fs::write(dir.join("segments").join("0001.seg"), b"photos live here").unwrap();
    let before = names(&dir);
    let e = Journal::open(Box::new(FsStore::open(&dir).unwrap())).err().expect("refused");
    assert!(matches!(&e, CatalogError::Newer(m) if m.contains("\"segments\" folder")), "{e:?}");
    assert_eq!(names(&dir), before, "no catalog.snap or catalog.log created");

    // a link to a folder elsewhere: what another build would read, so refused too
    #[cfg(unix)]
    {
        let elsewhere = std::env::temp_dir().join(format!("lc-layout-elsewhere-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&elsewhere);
        std::fs::create_dir_all(&elsewhere).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("segments")).unwrap();
        let snap = snap_at(VERSION, &base, "");
        std::fs::write(dir.join(SNAPSHOT), &snap).unwrap();
        let before = names(&dir);
        assert!(FsStore::open(&dir).unwrap().has_folder("segments").unwrap());
        let e = Journal::open(Box::new(FsStore::open(&dir).unwrap())).err().expect("refused");
        assert!(matches!(e, CatalogError::Newer(_)), "{e:?}");
        assert_eq!(std::fs::read(dir.join(SNAPSHOT)).unwrap(), snap);
        assert_eq!(names(&dir), before, "no file added or renamed");
        assert_eq!(names(&elsewhere), Vec::<std::ffi::OsString>::new(), "nothing written through the link");
        std::fs::remove_dir_all(&elsewhere).unwrap();
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Controls for #3962: an ordinary library at a readable stamp still opens with its photos (a
/// `segments` *file* or a key-like string inside the catalog is no folder or top-level key), and a
/// stamp above [`VERSION`] is still refused for its version, even with an unknown key beside it.
#[test]
fn ordinary_layout_still_opens_and_a_newer_stamp_still_names_its_version() {
    let (base, log, full) = legacy_parts();
    for version in READABLE {
        let m = MemStore::new();
        m.set(SNAPSHOT, snap_at(version, &base, ""));
        m.set(LOG, log.clone().into_bytes());
        m.set("segments", b"not a folder".to_vec());
        let (_, c, r) = Journal::open(Box::new(m)).unwrap();
        assert_eq!(c.to_snapshot(), full.to_snapshot());
        assert_eq!(r.upgraded_from, (version != VERSION).then_some(version));
    }
    let m = MemStore::new();
    m.set(SNAPSHOT, snap_at(VERSION + 1, &base, r#""segments":[],"#));
    assert_refused_untouched(&m);
    let e = Journal::open(Box::new(m)).err().unwrap().to_string();
    assert!(e.contains(&format!("is catalog format v{}", VERSION + 1)), "{e}");
}

/// A log record with a valid CRC whose op this version doesn't know: refused, not taken for a
/// torn tail (truncated) or damage (renamed) — wherever it is in the log.
#[test]
fn unknown_op_in_the_log_is_refused_untouched() {
    let (base, log, _) = legacy_parts();
    let future = |seq: u64| {
        let body = r#"{"op":"fromTheFuture","id":1,"what":"something new"}"#;
        format!("{{\"seq\":{seq},\"crc\":{},\"op\":{body}}}\n", crc32fast::hash(body.as_bytes()))
    };
    let snap = format!("{{\"format\":\"lightcraft-catalog\",\"version\":{VERSION},\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot());
    let id = base.photos().next().unwrap().id;
    let after = format!("{}\n", encode_record(5, &Op::SetRating { id, rating: 1 }));
    for log in [format!("{log}{}", future(4)), format!("{log}{}{after}", future(4)), format!("{}{log}", future(3))] {
        let m = MemStore::new();
        m.set(SNAPSHOT, snap.clone().into_bytes());
        m.set(LOG, log.into_bytes());
        assert_refused_untouched(&m);
    }
    // a known op with a field of an unknown shape is "newer" too
    let body = r#"{"op":"setRating","id":1,"rating":"five stars"}"#;
    let m = MemStore::new();
    m.set(SNAPSHOT, snap.into_bytes());
    m.set(LOG, format!("{log}{{\"seq\":4,\"crc\":{},\"op\":{body}}}\n", crc32fast::hash(body.as_bytes())).into_bytes());
    assert_refused_untouched(&m);
}

/// A CRC mismatch is still damage / a torn tail (not "newer").
#[test]
fn bad_crc_is_still_a_torn_tail() {
    let (base, log, _) = legacy_parts();
    let m = MemStore::new();
    m.set(
        SNAPSHOT,
        format!("{{\"format\":\"lightcraft-catalog\",\"version\":{VERSION},\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes(),
    );
    let body = r#"{"op":"fromTheFuture"}"#;
    m.set(LOG, format!("{log}{{\"seq\":4,\"crc\":1,\"op\":{body}}}\n").into_bytes());
    let (_, _, r) = Journal::open(Box::new(m)).unwrap();
    assert!(r.torn_bytes > 0 && r.damaged.is_none(), "{r:?}");
}

/// A v13 library (bursts as culling made them) reads every analysis as not arranged by hand and
/// is rewritten in the current format; a place set by hand survives the round trip, and none is
/// written for a photo left as culling placed it.
#[test]
fn v13_analysis_loads_unarranged_and_is_upgraded() {
    let mut c = Catalog::new();
    let id = c.alloc_photo_id();
    let mut p = Photo::new(id, Source::File { path: "/p/a.jpg".into() }, "a.jpg", "JPEG", 160, 120, "2026-01-01");
    p.analysis = Some(Box::new(Analysis { sharpness: 61.0, clipped: 0.01, group: Some(2), best: true, ..Default::default() }));
    c.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    let snap = c.to_snapshot();
    assert!(!snap.contains("rank"), "nothing new is written for a burst culling made: {snap}");
    let m = MemStore::new();
    m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":13,\"seq\":1,\"catalog\":{snap}}}\n").into_bytes());
    let (_, loaded, r) = Journal::open(Box::new(m.clone())).unwrap();
    let a = loaded.photo(id).unwrap().analysis.as_deref().copied().unwrap();
    assert_eq!((a.group, a.best, a.rank, a.by_hand()), (Some(2), true, None, false));
    assert_eq!(r.upgraded_from, Some(13));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
    // a place set by hand round-trips
    let mut c = loaded;
    let b = Analysis { rank: Some(1), best: false, ..a };
    c.apply(Op::SetAnalysis { id, analysis: Some(b) }).unwrap();
    let again: Catalog = serde_json::from_str(&c.to_snapshot()).unwrap();
    assert_eq!(again.photo(id).unwrap().analysis.as_deref(), Some(&b));
}

#[test]
fn v14_denoiser_is_pinned_during_upgrade_and_only_once() {
    let mut base = Catalog::new();
    let id = base.alloc_photo_id();
    let mut local = Photo::new(id, Source::File { path: "/p/a.dng".into() }, "a.dng", "DNG", 160, 120, "2026-01-01");
    local.local = true;
    Arc::make_mut(&mut local.develop).enhance.denoise = 25.0;
    Arc::make_mut(&mut local.develop).enhance.denoise_on = Some(false);
    local.import_look = Some(local.develop.clone());
    local.set_local_baseline();
    base.apply(Op::AddPhoto { photo: Box::new(local) }).unwrap();

    let id2 = base.alloc_photo_id();
    let mut other = Photo::new(id2, Source::File { path: "/p/b.dng".into() }, "b.dng", "DNG", 160, 120, "2026-01-01");
    let legacy_pin = DenoiseModelPin { id: "legacy".into(), version: "1".into(), sha256: Some("a".repeat(64)) };
    let existing_pin = DenoiseModelPin { id: "existing".into(), version: "2".into(), sha256: None };
    let mut pinned = DevelopSettings::default();
    pinned.enhance.denoise = 40.0;
    pinned.enhance.denoise_model = Some(existing_pin.clone());
    other.versions.push(Version { name: "Saved".into(), created: "then".into(), settings: Arc::new(pinned), auto: false });
    let unedited = other.develop.clone();
    base.apply(Op::AddPhoto { photo: Box::new(other) }).unwrap();

    let mut step = DevelopSettings::default();
    step.enhance.denoise_on = Some(true);
    let op = Op::PushHistory { id: id2, step: HistoryStep { label: "Denoise".into(), settings: Arc::new(step), at: None, start: false } };
    let m = MemStore::new();
    let old = format!("{{\"format\":\"lightcraft-catalog\",\"version\":14,\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes();
    m.set(SNAPSHOT, old.clone());
    let log = format!("{}\n", encode_record(3, &op)).into_bytes();
    m.set(LOG, log.clone());

    assert!(matches!(Journal::open(Box::new(m.clone())), Err(CatalogError::Invalid(why)) if why.contains("previous denoise model")));
    assert_eq!(m.get(SNAPSHOT), Some(old.clone()));
    assert_eq!(m.get(LOG), Some(log.clone()));
    let err = CatalogError::Io("cannot preserve the global model".into());
    assert_eq!(
        Journal::open_with_legacy_denoise(Box::new(m.clone()), || Err(CatalogError::Io("cannot preserve the global model".into()))).err(),
        Some(err)
    );
    assert_eq!(m.get(SNAPSHOT), Some(old.clone()));
    assert_eq!(m.get(LOG), Some(log));

    let (_, loaded, report) = Journal::open_with_legacy_denoise(Box::new(m.clone()), || Ok(legacy_pin.clone())).unwrap();
    assert_eq!((report.replayed, report.upgraded_from), (1, Some(14)));
    assert_eq!(m.get(&report.kept[0]), Some(old));
    let first = loaded.photo(id).unwrap();
    assert!(first.untouched_local());
    assert_eq!(first.develop.enhance.denoise_on, Some(false));
    assert_eq!(first.develop.enhance.denoise_model.as_ref(), Some(&legacy_pin));
    assert_eq!(first.import_look.as_ref().unwrap().enhance.denoise_model.as_ref(), Some(&legacy_pin));
    let second = loaded.photo(id2).unwrap();
    assert_eq!(second.develop, unedited);
    assert_eq!(second.history[0].settings.enhance.denoise_model.as_ref(), Some(&legacy_pin));
    assert_eq!(second.versions[0].settings.enhance.denoise_model.as_ref(), Some(&existing_pin));

    let snapshot = m.get(SNAPSHOT);
    let (_, reopened, report) = Journal::open_with_legacy_denoise(Box::new(m.clone()), || panic!("already migrated")).unwrap();
    assert_eq!(report.upgraded_from, None);
    assert_eq!(reopened.to_snapshot(), loaded.to_snapshot());
    assert_eq!(m.get(SNAPSHOT), snapshot);
}

#[test]
fn pinned_ops_protect_a_library_until_its_current_snapshot_is_durable() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static FULL: AtomicBool = AtomicBool::new(true);
    for old_library in [true, false] {
        FULL.store(true, Ordering::SeqCst);
        let files = MemStore::new();
        let (base, old_log, _) = legacy_parts();
        let old_snap = format!("{{\"format\":\"lightcraft-catalog\",\"version\":14,\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot());
        if old_library {
            files.set(SNAPSHOT, old_snap.as_bytes().to_vec());
            files.set(LOG, old_log.as_bytes().to_vec());
        }
        let store = Refusing { files: files.clone(), refuse: |name| name == SNAPSHOT && FULL.load(Ordering::SeqCst) };
        let (mut journal, mut catalog, report) = Journal::open(Box::new(store)).unwrap();
        assert_eq!(report.upgraded_from, None);
        let seq = journal.seq();
        let add = photo(&mut catalog);
        catalog.apply(add.clone()).unwrap();
        let id = catalog.photos().next().unwrap().id;
        let rating = Op::SetRating { id, rating: 1 };
        let mut develop = DevelopSettings::default();
        develop.enhance.denoise_model = Some(DenoiseModelPin { id: "custom".into(), version: "2".into(), sha256: Some("a".repeat(64)) });
        let develop = Arc::new(develop);
        let pinned = Op::Batch { ops: vec![Op::SetDevelop { id, settings: develop.clone(), label: "Model".into(), edited: None }] };
        catalog.apply(rating.clone()).unwrap();
        catalog.apply(pinned.clone()).unwrap();
        journal.append(&[add, rating.clone(), pinned.clone()]).unwrap();
        let log = String::from_utf8(files.get(LOG).unwrap()).unwrap();
        let mut tail = log.lines().rev();
        let protected = tail.next().unwrap();
        assert_eq!(tail.next().unwrap(), encode_record(seq + 2, &rating), "an ordinary edit stays readable");
        assert_eq!(journal::decode_record(protected), Some((seq + 3, pinned.clone())));
        // The v14 reader verifies the CRC, then deserializes the body directly as Op.
        // A valid CRC with an unknown op is Newer, which refuses the library untouched.
        let record: serde_json::Value = serde_json::from_str(protected).unwrap();
        let body = protected.split_once(",\"op\":").unwrap().1.strip_suffix('}').unwrap();
        assert_eq!(record["crc"].as_u64(), Some(u64::from(crc32fast::hash(body.as_bytes()))));
        assert!(serde_json::from_str::<Op>(body).is_err());

        // Reopening after a crash replays the tagged change from the log.
        let crashed = MemStore::new();
        if old_library {
            crashed.set(SNAPSHOT, old_snap.as_bytes().to_vec());
        }
        crashed.set(LOG, log.into_bytes());
        let (_, reopened, _) = Journal::open(Box::new(crashed)).unwrap();
        assert_eq!(reopened.photo(id).unwrap().develop, develop);

        FULL.store(false, Ordering::SeqCst);
        journal.snapshot(&catalog).unwrap();
        if old_library {
            assert_eq!(files.get("catalog.snap.v14-3"), Some(old_snap.into_bytes()));
            assert_eq!(files.get("catalog.log.v14-3"), Some(old_log.into_bytes()));
        }
        journal.append(std::slice::from_ref(&pinned)).unwrap();
        assert_eq!(String::from_utf8(files.get(LOG).unwrap()).unwrap(), encode_record(seq + 4, &pinned) + "\n");
    }
}

#[test]
fn an_album_with_a_custom_order_is_protected_while_the_library_is_in_its_old_format() {
    let files = MemStore::new();
    let (base, old_log, _) = legacy_parts();
    let old_snap = format!("{{\"format\":\"lightcraft-catalog\",\"version\":25,\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot());
    files.set(SNAPSHOT, old_snap.into_bytes());
    files.set(LOG, old_log.into_bytes());
    let store = Refusing { files: files.clone(), refuse: |name| name == SNAPSHOT };
    let (mut journal, mut catalog, _) = Journal::open(Box::new(store)).unwrap();
    let seq = journal.seq();
    let ids: Vec<PhotoId> = catalog.photos().map(|p| p.id).collect();
    let (plain_id, ordered_id) = (catalog.alloc_album_id(), catalog.alloc_album_id());
    let plain = Op::AddAlbum { album: Album { photos: ids.clone(), ..Album::new(plain_id, "Plain") } };
    let ordered = Op::AddAlbum { album: Album { photos: ids.clone(), photo_order: vec![ids[1], ids[0]], ..Album::new(ordered_id, "Ordered") } };
    let batch = Op::Batch { ops: vec![ordered.clone()] };
    catalog.apply(plain.clone()).unwrap();
    catalog.apply(ordered.clone()).unwrap();
    journal.append(&[plain.clone(), ordered.clone(), batch.clone()]).unwrap();
    let log = String::from_utf8(files.get(LOG).unwrap()).unwrap();
    let mut tail = log.lines().rev();
    let (protected_batch, protected_album) = (tail.next().unwrap(), tail.next().unwrap());
    assert_eq!(tail.next().unwrap(), encode_record(seq + 1, &plain), "an album without an order stays readable");
    for (line, op) in [(protected_album, &ordered), (protected_batch, &batch)] {
        assert_eq!(journal::decode_record(line).map(|(_, op)| op), Some(op.clone()));
        let body = line.split_once(",\"op\":").unwrap().1.strip_suffix('}').unwrap();
        assert!(serde_json::from_str::<Op>(body).is_err(), "an older build refuses it");
        // what a format-25 build knows: a plain op, or the denoiser or Import-step tag around one
        #[derive(serde::Deserialize)]
        #[serde(tag = "op", rename_all = "camelCase")]
        enum Format25 {
            PinnedDenoise { change: Op },
            StartStep { change: Op },
        }
        let format25 = serde_json::from_str(body).map(|(Format25::PinnedDenoise { change } | Format25::StartStep { change })| change);
        assert!(format25.is_err(), "a format-25 build refuses it too");
    }
}

/// Both automatic and hand-picked profiles used five gain coefficients before v20. A library whose upgrade
/// is deferred must not journal measured attenuation, which an older reader would refuse the whole library for;
/// it is journaled once a snapshot has upgraded the library.
#[test]
fn vignette_gain_loads_and_attenuation_waits_for_the_upgrade() {
    use lightcraft_develop::LensSource;
    use serde_json::json;
    for (version, source) in [(16_u32, LensSource::Database), (17, LensSource::Chosen), (18, LensSource::Chosen), (19, LensSource::Chosen)] {
        let (base, _, _) = legacy_parts();
        let id = base.photos().next().unwrap().id;
        let key = id.0.to_string();
        let mut snap = json!({"format":"lightcraft-catalog", "version":version, "seq":2, "catalog":base});
        let gain = json!([0.5, 0.0, 0.0, 0.0, 0.0]);
        let mut lens = json!({"vignette":{"k":gain, "center":{"x":0.5, "y":0.5}, "radius":0.6}, "source":source});
        snap["catalog"]["photos"][&key]["embedded_lens"] = lens.clone();
        let files = MemStore::new();
        files.set(SNAPSHOT, serde_json::to_vec(&snap).unwrap());

        let store = Refusing { files: files.clone(), refuse: |name| name == SNAPSHOT };
        let (mut journal, catalog, report) = Journal::open(Box::new(store)).unwrap();
        assert_eq!(report.upgraded_from, None);
        assert_eq!(snapshot_version(&files), u64::from(version));
        let loaded = catalog.photo(id).unwrap().embedded_lens.as_deref().unwrap();
        assert!(loaded.vignette.unwrap().gain_at_radius_squared(1.0) > 1.0);
        assert_eq!(serde_json::to_value(loaded).unwrap()["vignette"]["k"], gain);

        lens["vignette"]["k"] = json!({"attenuation":[-0.8, -0.3, 0.05]});
        let boxed: Box<lightcraft_develop::EmbeddedLens> = serde_json::from_value(lens).unwrap();
        let change = Op::SetEmbeddedLens { id, lens: Some(boxed.clone()) };
        let batch = Op::Batch { ops: vec![change.clone()] };
        let mut added = (**catalog.photo(id).unwrap()).clone();
        added.embedded_lens = Some(boxed);
        let add = Op::AddPhoto { photo: Box::new(added) };
        for op in [&change, &batch, &add] {
            assert!(journal.needs_snapshot_for(std::slice::from_ref(op)), "v{version}: attenuation needs the upgrade first");
            assert!(journal.append(std::slice::from_ref(op)).is_err());
            assert!(files.get(LOG).is_none_or(|log| log.is_empty()), "v{version}: nothing reached the log");
        }
        let rating = Op::SetRating { id, rating: 4 };
        assert!(!journal.needs_snapshot_for(std::slice::from_ref(&rating)));
        journal.append(std::slice::from_ref(&rating)).unwrap();
        drop(journal);

        // the plain store upgrades the library; then the attenuation is journaled and replays
        let (mut journal, _, report) = Journal::open(Box::new(files.clone())).unwrap();
        assert_eq!((report.upgraded_from, report.replayed), (Some(version), 1));
        assert_eq!(snapshot_version(&files), u64::from(VERSION));
        assert!(!journal.needs_snapshot_for(std::slice::from_ref(&change)));
        journal.append(std::slice::from_ref(&change)).unwrap();
        drop(journal);
        let log = String::from_utf8(files.get(LOG).unwrap()).unwrap();
        let last = log.lines().last().unwrap();
        assert_eq!(journal::decode_record(last), Some((4, change)));
        let record: serde_json::Value = serde_json::from_str(last).unwrap();
        let k = &record["op"]["lens"]["vignette"]["k"];
        assert_eq!(k, &json!({"attenuation":[-0.8, -0.3, 0.05]}));
        assert!(serde_json::from_value::<[f64; 5]>(k.clone()).is_err(), "older readers must reject the new coefficient shape");

        let (_, replayed, report) = Journal::open(Box::new(files.clone())).unwrap();
        assert_eq!((report.upgraded_from, report.replayed), (None, 1));
        let restored = replayed.photo(id).unwrap().embedded_lens.as_deref().unwrap();
        assert_eq!(restored.source, source);
        assert_eq!(restored.vignette.unwrap().gain_at_radius_squared(1.0), lightcraft_develop::EmbeddedVignette::MIN_ATTENUATION.recip());
        let (_, reopened, _) = Journal::open(Box::new(files)).unwrap();
        assert_eq!(reopened.photo(id).unwrap().embedded_lens.as_deref(), Some(restored));
    }
}

/// Upstream's v18 and v19 readers understand source facts and this fork's don't, and the number says neither which it
/// was, so the facts wait for the upgrade: refused while it can't be written (other changes still save), and saved
/// once it is.
#[test]
fn v18_and_v19_save_source_facts_once_the_deferred_upgrade_is_written() {
    for version in [18, 19] {
        let (base, _, _) = legacy_parts();
        let id = base.photos().next().unwrap().id;
        let files = MemStore::new();
        files.set(SNAPSHOT, snap_at(version, &base, ""));
        let store = Refusing { files: files.clone(), refuse: |name| name == SNAPSHOT };
        let (mut journal, _, _) = Journal::open(Box::new(store)).unwrap();
        let facts = [Op::SetSourceWb { id, wb: Some((5200.0, 3.0)), relative: Some(true) }];
        assert!(journal.needs_snapshot_for(&facts));
        assert!(journal.append(&facts).is_err());
        journal.append(&[Op::SetRating { id, rating: 2 }]).unwrap();
        drop(journal);
        let (mut journal, _, report) = Journal::open(Box::new(files.clone())).unwrap();
        assert_eq!((report.upgraded_from, report.replayed), (Some(version), 1));
        journal.append(&facts).unwrap();
        drop(journal);
        let (_, catalog, _) = Journal::open(Box::new(files)).unwrap();
        let photo = catalog.photo(id).unwrap();
        assert_eq!(photo.as_shot_wb, Some((5200.0, 3.0)));
        assert_eq!(photo.source_relative_wb, Some(true));
    }
}

/// A reader through v22 would lose the raw alias on Add or refuse to replay a legacy DNG repair.
#[test]
fn dng_origins_wait_for_the_snapshot_upgrade_and_replay_together() {
    let (base, _, _) = legacy_parts();
    let mut added = (**base.photos().next().unwrap()).clone();
    let id = added.id;
    added.dng_origin = Some(Box::new(("raw".into(), "dng".into())));
    let change = Op::SetDngOrigin { id, origin: added.dng_origin.clone() };
    for version in [20, 21, 22] {
        let files = MemStore::new();
        files.set(SNAPSHOT, snap_at(version, &base, ""));
        let store = Refusing { files: files.clone(), refuse: |name| name == SNAPSHOT };
        let (mut journal, _, _) = Journal::open(Box::new(store)).unwrap();
        assert!(journal.append(&[Op::AddPhoto { photo: Box::new(added.clone()) }]).is_err());
        assert!(journal.append(&[Op::Batch { ops: vec![change.clone()] }]).is_err());
        journal.append(&[Op::SetRating { id, rating: 4 }]).unwrap();
        drop(journal);

        let (mut journal, _, report) = Journal::open(Box::new(files.clone())).unwrap();
        assert_eq!((report.upgraded_from, report.replayed), (Some(version), 1));
        journal.append(std::slice::from_ref(&change)).unwrap();
        drop(journal);
        let (_, catalog, _) = Journal::open(Box::new(files)).unwrap();
        assert_eq!(catalog.photo(id).unwrap().dng_origin.as_deref(), Some(&("raw".into(), "dng".into())));
    }
}

/// Guard for the version rule (see `journal` → *Format versions*): adding an [`Op`] variant breaks
/// this match. When it does, bump `journal::VERSION`, add a row to the format table, and add the
/// variant here under the new version. A version that only adds serialized fields raises
/// `NEWEST_FIELDS` instead.
#[test]
fn op_variants_are_versioned() {
    fn since(op: &Op) -> u32 {
        match op {
            Op::AddPhoto { .. }
            | Op::RemovePhoto { .. }
            | Op::SetRating { .. }
            | Op::SetFlag { .. }
            | Op::SetLabel { .. }
            | Op::SetDevelop { .. }
            | Op::SetMeta { .. }
            | Op::SetDeleted { .. }
            | Op::SetLocal { .. }
            | Op::SetVersions { .. }
            | Op::SetHistory { .. }
            | Op::PushHistory { .. }
            | Op::AddAlbum { .. }
            | Op::RemoveAlbum { .. }
            | Op::RenameAlbum { .. }
            | Op::MoveAlbum { .. }
            | Op::SetAlbumPhotos { .. }
            | Op::SetAlbumCover { .. }
            | Op::SetAlbumRules { .. }
            | Op::AddStack { .. }
            | Op::RemoveStack { .. }
            | Op::SetStack { .. }
            | Op::SetCaptured { .. }
            | Op::SetAnalysis { .. }
            | Op::SetFile { .. }
            | Op::Relink { .. }
            | Op::SetContent { .. }
            | Op::SetLabelName { .. }
            | Op::Batch { .. } => 1,
            Op::SetBrowsed { .. } => 2,
            Op::SetAlbumOrder { .. } => 3,
            Op::SetEmbeddedLens { .. } => 4,
            Op::SetKeyword { .. } => 5,
            Op::SetFolderRecord { .. } => 6,
            Op::SetAsShotWb { .. } => 7,
            Op::SetHistoryCursor { .. } => 8,
            Op::SetServerPath { .. } => 10,
            Op::SetHidden { .. } => 11,
            Op::SetAlbumHidden { .. } | Op::SetAlbumLeftOut { .. } => 22,
            Op::SetStandIn { .. } => 24,
            // (upstream's 16, 18, 27, 23 and 26)
            Op::SetLensChecked { .. }
            | Op::SetSourceWb { .. }
            | Op::SetDngOrigin { .. }
            | Op::SetSidecarReadProfile { .. }
            | Op::SetAlbumPhotoOrder { .. } => 28,
        }
    }
    /// v29 carries `DevelopSettings.gradient_map`, a field.
    /// v28 merged upstream's formats 14 to 27 into this fork. Their fields (upstream's numbers): `Analysis.rank` (14),
    /// `Enhance.denoise_model` (15), `Photo.lens_checked` (16), `EmbeddedLens.source = chosen` (17), `Op::Relink.kind` and
    /// `Photo.source_relative_wb` (18), `FilmNegative.measure_border` (19), `EmbeddedVignette.k` attenuation (20),
    /// `Filter.missing` in saved smart albums (21), `HistoryStep.start` (22), `Photo.sidecar_read_profile` (23), the
    /// `FilmNegative` toning controls (24), `Meta.film_camera` and `film_lens` (25), `Album.photo_order` (26) and
    /// `Photo.dng_origin` (27).
    /// v15 merged upstream's formats 10 to 13, fields only: `Mask.on_photo`, `EmbeddedLens.source`,
    /// `Catalog.grids` / `SegMask.grid` and upstream's Lens Blur fields. Before it, v12 carried `DevelopSettings.video`,
    /// a clip's trim and poster frame, v13 wrote the snapshot's settings as what differs from its `defaults`
    /// (`crate::compact`), v14 carried `Photo.origin`, v16 `ExposureLayer.text` / `behind` and v17 `ExposureLayer.shape` /
    /// `drawing`, v18 `LayerText`'s type options, v19 `ExposureLayer.style`, v20 `ExposureLayer.subject` and `name`, v21 `ExposureLayer.group` and `parent` and v23 `ExposureLayer.edits`, v25 `Photo.converted_from`, v26 `Op::Relink.converted_from`: none has an op of its own
    /// (v9 was upstream's `Photo.preview_checked`).
    const NEWEST_FIELDS: u32 = 29;
    let newest = since(&Op::SetDngOrigin { id: PhotoId(1), origin: None });
    assert_eq!(newest.max(NEWEST_FIELDS), VERSION, "the newest op's or fields' version must be the current format version");
    // (v24's `SetStandIn` is this device's, like `Relink`: never synced, so it doesn't count for the sync protocol)
    assert!(crate::sync::key_of(&Op::SetStandIn { id: PhotoId(1), path: None }).is_none());
    // (nor do the lens lookup's stamp and the profile a sidecar was read with: this device's database and files)
    assert!(crate::sync::key_of(&Op::SetLensChecked { id: PhotoId(1), checked: String::new() }).is_none());
    assert!(crate::sync::key_of(&Op::SetSidecarReadProfile { id: PhotoId(1), profile: None }).is_none());
    let order = Op::SetAlbumPhotoOrder { id: AlbumId(1), order: vec![] };
    assert!(crate::sync::key_of(&order).is_some());
    let newest_synced = since(&order);
    /// The newest version whose ops or fields go over the sync protocol (v29's gradient map, v28's are listed above, v25's originals of converted photos, v23's layer edits, v21's layer groups, v20's layer subjects and names, v19's layer styles, v18's type options, v17's shape and drawing layers, v16's text and behind-the-subject layers; v13
    /// is only how `catalog.snap` is written, and so is v15's shared grid table).
    const NEWEST_SYNCED_FIELDS: u32 = 29;
    assert_eq!(newest_synced.max(NEWEST_SYNCED_FIELDS), crate::journal::SYNC_VERSION, "a new op or synced field raises SYNC_VERSION");
}

#[test]
fn v15_relink_replays_without_kind_and_new_classification_has_an_exact_inverse() {
    let mut c = Catalog::new();
    let id = c.alloc_photo_id();
    let mut p = Photo::new(id, Source::File { path: "/old.dng".into() }, "old.dng", "DNG", 4, 3, "");
    p.kind = MediaKind::Raw;
    Arc::make_mut(&mut p.develop).enhance.denoise = 25.0;
    c.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    let legacy: Op = serde_json::from_value(serde_json::json!({
        "op": "relink", "id": id.0, "file_name": "moved.dng",
        "source": {"type": "file", "path": "/moved.dng"}, "format": "DNG"
    }))
    .unwrap();
    let record = encode_record(1, &legacy);
    assert!(!record.contains("\"kind\""), "old path-only records omit classification");
    let store = MemStore::new();
    store.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":15,\"seq\":0,\"catalog\":{}}}\n", c.to_snapshot()).into_bytes());
    store.set(LOG, format!("{record}\n").into_bytes());
    let (mut journal, mut c, report) = Journal::open(Box::new(store.clone())).unwrap();
    assert_eq!((report.replayed, report.upgraded_from), (1, Some(15)));
    assert_eq!(snapshot_version(&store), u64::from(VERSION));
    assert_eq!(c.photo(id).unwrap().file_name, "moved.dng");
    assert_eq!(c.photo(id).unwrap().source, Source::File { path: "/moved.dng".into() });
    let before = c.photo(id).unwrap().clone();
    assert_eq!(before.kind, MediaKind::Raw);
    assert!(before.develop.enhance.denoise_model.is_none(), "upgrading v15 must not pin the legacy v14 denoiser");
    let updated = Op::Relink {
        id,
        file_name: "image.png".into(),
        source: Source::File { path: "/image.png".into() },
        format: Some("PNG".into()),
        kind: Some(MediaKind::Image),
        converted_from: None,
    };
    let inverse = c.apply(updated.clone()).unwrap();
    assert_eq!((c.photo(id).unwrap().kind, c.photo(id).unwrap().format.as_str()), (MediaKind::Image, "PNG"));
    assert!(matches!(&inverse, Op::Relink { kind: Some(MediaKind::Raw), format: Some(format), .. } if format == "DNG"));
    c.apply(inverse).unwrap();
    assert_eq!(c.photo(id).unwrap(), &before);
    c.apply(updated.clone()).unwrap();
    journal.append(&[updated]).unwrap();
    drop(journal);
    let (_, reopened, _) = Journal::open(Box::new(store)).unwrap();
    assert_eq!((reopened.photo(id).unwrap().kind, reopened.photo(id).unwrap().format.as_str()), (MediaKind::Image, "PNG"));
}

/// A library of format 28 (before Gradient Map) opens as it was, is upgraded with its files kept, and keeps the gradient
/// map a later edit gives a photo.
#[test]
fn a_format_28_library_is_upgraded_and_keeps_a_gradient_map() {
    let (catalog, _, _) = legacy_parts();
    let id = catalog.photos().next().unwrap().id;
    let files = MemStore::new();
    files.set(SNAPSHOT, snap_at(28, &catalog, ""));
    let (mut journal, opened, report) = Journal::open(Box::new(files.clone())).unwrap();
    assert_eq!((report.upgraded_from, report.kept.is_empty()), (Some(28), false));
    assert!(opened.photos().all(|p| p.develop.gradient_map.is_default()));
    let mut settings = (*opened.photo(id).unwrap().develop).clone();
    let map = &mut settings.gradient_map;
    (map.enabled, map.amount, map.blend) = (true, 70.0, "softLight".into());
    map.stops.insert(1, lightcraft_develop::GradientStop { at: 0.4, color: [0.9, 0.3, 0.2] });
    let expected = map.clone();
    journal.append(&[Op::SetDevelop { id, settings: Arc::new(settings), label: "Gradient Map".into(), edited: None }]).unwrap();
    drop(journal);
    for _ in 0..2 {
        let (mut journal, again, _) = Journal::open(Box::new(files.clone())).unwrap();
        assert_eq!(again.photo(id).unwrap().develop.gradient_map, expected);
        // (then from the compact snapshot, not the log)
        journal.snapshot(&again).unwrap();
        assert_eq!(snapshot_version(&files), u64::from(VERSION));
    }
}

/// A film note is a field an older build would drop without saying so, so a library from before it is upgraded (and
/// its files kept) at open, and the note a later change set is not lost.
#[test]
fn format_22_film_notes_survive_the_upgrade() {
    let (catalog, _, _) = legacy_parts();
    let id = catalog.photos().next().unwrap().id;
    let files = MemStore::new();
    files.set(SNAPSHOT, snap_at(21, &catalog, ""));
    let mut meta = catalog.photo(id).unwrap().meta.clone();
    meta.edit_details(|d| (d.film_stock, d.film_camera, d.film_lens) = ("Portra 400".into(), "Pentax K1000".into(), "SMC 50mm f/2".into()));
    files.set(LOG, format!("{}\n", encode_record(3, &Op::SetMeta { id, meta: Box::new(meta) })).into_bytes());

    let (_, reopened, report) = Journal::open(Box::new(files.clone())).unwrap();

    assert_eq!(report.upgraded_from, Some(21));
    let m = &reopened.photo(id).unwrap().meta;
    assert_eq!((m.film_stock(), m.film_camera(), m.film_lens()), ("Portra 400", "Pentax K1000", "SMC 50mm f/2"));
    assert_eq!(snapshot_version(&files), u64::from(VERSION));
}

#[test]
fn format_21_toning_controls_survive_the_upgrade() {
    let (catalog, _, _) = legacy_parts();
    let id = catalog.photos().next().unwrap().id;
    let files = MemStore::new();
    files.set(SNAPSHOT, snap_at(21, &catalog, ""));
    let mut settings = (*catalog.photo(id).unwrap().develop).clone();
    let n = &mut settings.film_negative;
    (n.separation, n.highlight_hue, n.highlight_amount, n.highlight_reach) = (0.3, 40.0, 0.5, 20.0);
    (n.shadow_hue, n.shadow_amount, n.shadow_reach, n.mid_hue, n.mid_amount) = (210.0, 0.4, 25.0, 120.0, 0.2);
    (n.highlight_rolloff, n.shadow_rolloff) = (0.6, 0.7);
    let expected = n.clone();
    let set = Op::SetDevelop { id, settings: Arc::new(settings), label: "Toning".into(), edited: None };
    files.set(LOG, format!("{}\n", encode_record(3, &set)).into_bytes());

    let (journal, reopened, report) = Journal::open(Box::new(files.clone())).unwrap();

    assert_eq!(report.upgraded_from, Some(21));
    assert_eq!(reopened.photo(id).unwrap().develop.film_negative, expected);
    assert_eq!(snapshot_version(&files), u64::from(VERSION));
    drop(journal);
    let (_, again, _) = Journal::open(Box::new(files)).unwrap();
    assert_eq!(again.photo(id).unwrap().develop.film_negative, expected);
}

#[test]
fn format_18_measurement_border_survives_the_upgrade() {
    let (catalog, _, _) = legacy_parts();
    let id = catalog.photos().next().unwrap().id;
    let files = MemStore::new();
    files.set(SNAPSHOT, snap_at(18, &catalog, ""));
    let mut settings = (*catalog.photo(id).unwrap().develop).clone();
    settings.film_negative.measure_border = 0.2;
    let set = Op::SetDevelop { id, settings: Arc::new(settings), label: "Border".into(), edited: None };
    files.set(LOG, format!("{}\n", encode_record(3, &set)).into_bytes());

    let (journal, reopened, report) = Journal::open(Box::new(files.clone())).unwrap();

    assert_eq!(report.upgraded_from, Some(18));
    assert_eq!(reopened.photo(id).unwrap().develop.film_negative.measure_border, 0.2);
    assert_eq!(snapshot_version(&files), u64::from(VERSION));
    drop(journal);
    let (_, again, _) = Journal::open(Box::new(files)).unwrap();
    assert_eq!(again.photo(id).unwrap().develop.film_negative.measure_border, 0.2);
}

/// A library written by a format 20 build (measured lens shading stored as attenuation, in its snapshot and its log)
/// opens in this build, is upgraded with its files kept, keeps its attenuation, and then journals the profile a photo
/// had when another app's sidecar was read (format 23), which replays. Before format 23 had its own number, a v20
/// snapshot was taken as this build's own format: not upgraded, nothing kept, so the build that wrote it would accept
/// the library and then refuse it at the first such record.
#[test]
fn format_20_library_with_measured_shading_is_upgraded_to_record_sidecar_profiles() {
    use serde_json::json;
    let (base, _, _) = legacy_parts();
    let id = base.photos().next().unwrap().id;
    let key = id.0.to_string();
    let attenuation = json!({"attenuation":[-0.8, -0.3, 0.05]});
    let lens = json!({"vignette":{"k":attenuation, "center":{"x":0.5, "y":0.5}, "radius":0.6}, "source":"database"});
    let mut snap = json!({"format":"lightcraft-catalog", "version":20, "seq":2, "catalog":base});
    snap["catalog"]["photos"][&key]["embedded_lens"] = lens.clone();
    let snap = serde_json::to_vec(&snap).unwrap();
    let mut logged = lens;
    logged["vignette"]["k"] = json!({"attenuation":[-0.5, -0.2, 0.01]});
    let logged: Box<lightcraft_develop::EmbeddedLens> = serde_json::from_value(logged).unwrap();
    let change = Op::SetEmbeddedLens { id, lens: Some(logged.clone()) };
    let log = format!("{}\n", encode_record(3, &change));
    let files = MemStore::new();
    files.set(SNAPSHOT, snap.clone());
    files.set(LOG, log.clone().into_bytes());

    let (mut journal, catalog, report) = Journal::open(Box::new(files.clone())).unwrap();

    assert_eq!((report.upgraded_from, report.replayed), (Some(20), 1));
    assert_eq!(report.kept, ["catalog.snap.v20-3", "catalog.log.v20-3"]);
    assert_eq!(files.get("catalog.snap.v20-3"), Some(snap), "the v20 files are kept byte for byte");
    assert_eq!(files.get("catalog.log.v20-3"), Some(log.into_bytes()));
    assert_eq!(snapshot_version(&files), u64::from(VERSION));
    assert_eq!(catalog.photo(id).unwrap().embedded_lens.as_deref(), Some(&*logged));
    let read = Op::SetSidecarReadProfile { id, profile: Some("lc.color".into()) };
    assert!(!journal.needs_snapshot_for(std::slice::from_ref(&read)));
    journal.append(std::slice::from_ref(&read)).unwrap();
    drop(journal);

    let (_, reopened, report) = Journal::open(Box::new(files)).unwrap();
    assert_eq!((report.upgraded_from, report.replayed), (None, 1));
    let photo = reopened.photo(id).unwrap();
    assert_eq!(photo.sidecar_read_profile.as_deref().map(String::as_str), Some("lc.color"));
    assert_eq!(photo.embedded_lens.as_deref(), Some(&*logged), "the measured shading survives the upgrade");
}

#[test]
fn format_17_chosen_lens_survives_the_source_facts_upgrade() {
    use lightcraft_develop::{EmbeddedLens, LensSource};

    let (catalog, _, _) = legacy_parts();
    let id = catalog.photos().next().unwrap().id;
    let files = MemStore::new();
    files.set(SNAPSHOT, snap_at(17, &catalog, ""));
    let chosen = Op::SetEmbeddedLens { id, lens: Some(Box::new(EmbeddedLens { source: LensSource::Chosen, ..Default::default() })) };
    files.set(LOG, format!("{}\n", encode_record(3, &chosen)).into_bytes());

    let (_, reopened, report) = Journal::open(Box::new(files.clone())).unwrap();

    assert_eq!(report.upgraded_from, Some(17));
    assert_eq!(reopened.photo(id).unwrap().embedded_lens.as_ref().map(|lens| lens.source), Some(LensSource::Chosen));
    assert_eq!(snapshot_version(&files), u64::from(VERSION));
}

#[test]
fn format_16_lens_stamps_survive_the_source_facts_upgrade() {
    let (catalog, _, _) = legacy_parts();
    let id = catalog.photos().next().unwrap().id;
    let files = MemStore::new();
    files.set(SNAPSHOT, snap_at(16, &catalog, ""));
    let stamp = Op::SetLensChecked { id, checked: "1:old".into() };
    files.set(LOG, format!("{}\n", encode_record(3, &stamp)).into_bytes());

    let (_, reopened, report) = Journal::open(Box::new(files.clone())).unwrap();

    assert_eq!(report.upgraded_from, Some(16));
    assert_eq!(reopened.photo(id).unwrap().lens_checked, "1:old");
    assert_eq!(snapshot_version(&files), u64::from(VERSION));
}

#[test]
fn a_classifying_relink_is_saved_only_after_the_new_format_is_durable() {
    let (base, log, _) = legacy_parts();
    let files = MemStore::new();
    files.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":15,\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes());
    files.set(LOG, log.into_bytes());
    let blocked = Refusing { files: files.clone(), refuse: |name| name == SNAPSHOT };
    let (mut journal, catalog, report) = Journal::open(Box::new(blocked)).unwrap();
    assert!(report.upgraded_from.is_none());
    let id = catalog.photos().next().unwrap().id;
    let op = Op::Batch {
        ops: vec![Op::Relink {
            id,
            file_name: "raw.dng".into(),
            source: Source::File { path: "/raw.dng".into() },
            format: Some("DNG".into()),
            kind: Some(MediaKind::Raw),
            converted_from: None,
        }],
    };
    let before = files.get(LOG);
    assert!(journal.append(std::slice::from_ref(&op)).is_err());
    assert_eq!(files.get(LOG), before);
    assert!(journal.append(&[Op::SetRating { id, rating: 5 }]).is_ok(), "older operations remain writable");
    drop(journal);

    let (mut journal, mut base, _) = Journal::open(Box::new(files.clone())).unwrap();
    base.apply(op.clone()).unwrap();
    journal.append(&[op]).unwrap();
    drop(journal);
    let (_, reopened, _) = Journal::open(Box::new(files)).unwrap();
    assert_eq!(reopened.photo(id).unwrap(), base.photo(id).unwrap());
}

/// Given a library left at format 21 (its snapshot can't be written yet), when a film note or a smart album rule on a
/// film field is journaled, then the append is refused until the snapshot is durable (a format-21 build would drop the
/// note, and ignore the rule so the album widened), and an ordinary metadata change still saves.
#[test]
fn film_fields_wait_for_the_format_22_snapshot() {
    use crate::{Album, AlbumId, Filter, Rule, RuleSet};
    let (base, log, _) = legacy_parts();
    let files = MemStore::new();
    files.set(SNAPSHOT, snap_at(21, &base, ""));
    files.set(LOG, log.into_bytes());
    let blocked = Refusing { files: files.clone(), refuse: |name| name == SNAPSHOT };
    let (mut journal, catalog, report) = Journal::open(Box::new(blocked)).unwrap();
    assert!(report.upgraded_from.is_none());
    let id = catalog.photos().next().unwrap().id;
    let mut film = catalog.photo(id).unwrap().meta.clone();
    film.edit_details(|d| d.film_lens = "SMC 50mm f/2".into());
    let rule = |field: &str| {
        let rule_set = RuleSet {
            rules: vec![Rule::Group {
                group: RuleSet { rules: vec![Rule::Field { field: field.into(), op: "contains".into(), value: "x".into() }], ..Default::default() },
            }],
            ..Default::default()
        };
        Filter { rule_set: Some(rule_set), ..Default::default() }
    };
    let refused = [
        Op::SetMeta { id, meta: Box::new(film) },
        Op::Batch { ops: vec![Op::SetAlbumRules { id: AlbumId(1), rules: Box::new(rule("filmStock")) }] },
        Op::SetAlbumRules { id: AlbumId(1), rules: Box::new(Filter { film_camera: Some("k1000".into()), ..Default::default() }) },
        Op::AddAlbum { album: Album { smart: Some(Box::new(rule("filmLens"))), ..Album::new(AlbumId(2), "Film") } },
    ];
    let before = files.get(LOG);
    for op in &refused {
        assert!(journal.append(std::slice::from_ref(op)).is_err(), "{op:?}");
    }
    assert_eq!(files.get(LOG), before);
    // A saved filter preset or a smart album is tried against the upgrade first when it names a film field.
    assert!(journal.needs_snapshot_for_filter(&rule("filmStock")));
    assert!(journal.needs_snapshot_for_filter(&Filter { film_lens: Some("50mm".into()), ..Default::default() }));
    assert!(!journal.needs_snapshot_for_filter(&rule("camera")));
    let plain = Op::SetMeta { id, meta: Box::new(catalog.photo(id).unwrap().meta.clone()) };
    journal.append(&[plain, Op::SetAlbumRules { id: AlbumId(1), rules: Box::new(rule("camera")) }]).unwrap();
}

// ---- an upgrade keeps what it replaces

/// Review of #4216: while a library is still in an older format, an edit that holds History's marked Import step is
/// logged under a tag no older build knows, so a build from format 15 to 21 refuses the library instead of reading the
/// step without its marker. This build reads it back with the marker.
#[test]
fn a_marked_history_step_is_logged_so_an_older_build_refuses_it() {
    let files = MemStore::new();
    let (base, _, _) = legacy_parts();
    let old_snap = format!("{{\"format\":\"lightcraft-catalog\",\"version\":19,\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot());
    files.set(SNAPSHOT, old_snap.as_bytes().to_vec());
    let store = Refusing { files: files.clone(), refuse: |name| name == SNAPSHOT };
    let (mut journal, mut catalog, _) = Journal::open(Box::new(store)).unwrap();
    let seq = journal.seq();
    let id = catalog.photos().next().unwrap().id;
    let step = HistoryStep { label: IMPORT_STEP.into(), settings: std::sync::Arc::new(DevelopSettings::default()), at: None, start: true };
    let marked = Op::Batch { ops: vec![Op::PushHistory { id, step }] };
    catalog.apply(marked.clone()).unwrap();
    journal.append(std::slice::from_ref(&marked)).unwrap();
    let log = String::from_utf8(files.get(LOG).unwrap()).unwrap();
    let line = log.lines().last().unwrap();
    assert_eq!(journal::decode_record(line), Some((seq + 1, marked.clone())), "this build reads it");
    // A build from format 15 to 21 reads the body as an Op, else as a pinned denoiser change.
    let body = line.split_once(",\"op\":").unwrap().1.strip_suffix('}').unwrap();
    let tag = serde_json::from_str::<serde_json::Value>(body).unwrap()["op"].clone();
    assert!(serde_json::from_str::<Op>(body).is_err() && tag != "pinnedDenoise", "an older build can't read it: {tag}");

    let crashed = MemStore::new();
    crashed.set(SNAPSHOT, old_snap.into_bytes());
    crashed.set(LOG, log.into_bytes());
    let (_, reopened, _) = Journal::open(Box::new(crashed)).unwrap();
    assert!(reopened.photo(id).unwrap().history.last().is_some_and(|h| h.start), "the replayed step keeps its marker");
}

/// A store whose writes of some files fail.
struct Refusing {
    files: MemStore,
    refuse: fn(&str) -> bool,
}

impl Store for Refusing {
    fn read(&mut self, name: &str) -> std::io::Result<Option<Vec<u8>>> {
        self.files.read(name)
    }
    fn write_atomic(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
        if (self.refuse)(name) {
            return Err(std::io::Error::other("disk full"));
        }
        self.files.write_atomic(name, data)
    }
    fn append(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
        self.files.append(name, data)
    }
    fn truncate(&mut self, name: &str, len: u64) -> std::io::Result<()> {
        self.files.truncate(name, len)
    }
    fn remove(&mut self, name: &str) -> std::io::Result<()> {
        self.files.remove(name)
    }
    fn describe(&self) -> String {
        "refusing".into()
    }
}

/// The library `fixtures/v<N>-catalog.*` holds, written by the build of format `N`.
fn fixture(version: u32) -> Option<(&'static str, &'static str)> {
    match version {
        6 => Some((include_str!("fixtures/v6-catalog.snap.json"), include_str!("fixtures/v6-catalog.log.jsonl"))),
        _ => None,
    }
}

/// A format 6 library (the fixture) in a store.
fn v6_library() -> (MemStore, Vec<u8>, Vec<u8>) {
    let (snap, log) = fixture(6).unwrap();
    let m = MemStore::new();
    m.set(SNAPSHOT, snap.as_bytes().to_vec());
    m.set(LOG, log.as_bytes().to_vec());
    (m, snap.as_bytes().to_vec(), log.as_bytes().to_vec())
}

/// Given a library in an older format, when it is opened (which rewrites it in this build's
/// format, and older builds can't read that), then the files it was are kept beside it, byte for
/// byte, under names that say their format and the change they end at; the report names them;
/// and put back under their own names they are the library as it was.
#[test]
fn an_upgrade_keeps_the_files_it_replaces() {
    let (m, snap, log) = v6_library();
    let (_, upgraded, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(r.upgraded_from, Some(6));
    assert_eq!(r.kept, ["catalog.snap.v6-8", "catalog.log.v6-8"]);
    assert_eq!((m.get("catalog.snap.v6-8"), m.get("catalog.log.v6-8")), (Some(snap.clone()), Some(log.clone())));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));

    // the way back: the kept files under their own names
    let back = MemStore::new();
    back.set(SNAPSHOT, m.get("catalog.snap.v6-8").unwrap());
    back.set(LOG, m.get("catalog.log.v6-8").unwrap());
    assert_eq!(snapshot_version(&back), 6);
    let (_, mut as_it_was, _) = Journal::open(Box::new(back)).unwrap();
    as_it_was.revision = upgraded.revision;
    assert_eq!(as_it_was, upgraded);
}

/// Given a library that is in this build's format already, or a new one, when it is opened,
/// then nothing is kept: there is nothing an older build could have read.
#[test]
fn nothing_is_kept_without_an_upgrade() {
    let m = MemStore::new();
    let (_, _, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert!(r.created && r.kept.is_empty());
    let (_, _, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert!(r.kept.is_empty() && r.upgraded_from.is_none());
    assert_eq!(m.files.lock().unwrap().keys().collect::<Vec<_>>(), [SNAPSHOT]);
}

/// Given a library from before snapshots (only a log), when it is opened, then the log is kept
/// (as format 0: there was no number yet) and no snapshot is made up for it.
#[test]
fn an_upgrade_of_a_log_only_library_keeps_the_log() {
    let mut c = Catalog::new();
    let op = photo(&mut c);
    let log = format!("{}\n", encode_record(1, &op)).into_bytes();
    let m = MemStore::new();
    m.set(LOG, log.clone());
    let (_, _, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!((r.upgraded_from, r.kept.as_slice()), (Some(0), ["catalog.log.v0-1".to_string()].as_slice()));
    assert_eq!(m.get("catalog.log.v0-1"), Some(log));
    assert_eq!(m.get("catalog.snap.v0-1"), None);
}

/// Given an older library whose files can't be kept (the disk is full), when it is opened, then
/// it is not upgraded without its way back: it opens as it is, with its files as they were and
/// nothing half kept, and is upgraded once there is room.
#[test]
fn a_library_that_cannot_be_kept_is_not_upgraded() {
    let (m, snap, log) = v6_library();
    let store = Refusing { files: m.clone(), refuse: |name| name.starts_with("catalog.log.v") };
    let (_, c, r) = Journal::open(Box::new(store)).unwrap();
    assert_eq!((c.photos().count(), r.upgraded_from, r.kept.len()), (3, None, 0));
    assert_eq!((m.get(SNAPSHOT), m.get(LOG)), (Some(snap), Some(log)));
    assert_eq!(m.files.lock().unwrap().keys().collect::<Vec<_>>(), [LOG, SNAPSHOT], "nothing half kept");

    let (_, c, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!((c.photos().count(), r.upgraded_from, r.kept.len()), (3, Some(6), 2));
}

/// Given an older library on disk whose files can't be kept (the staging name of the second is taken by a directory,
/// so the first was written and must be removed again), when it is opened, then it is not upgraded, and no copy or
/// half-written staging file of the files it tried to keep is left lying about in the library's folder.
#[test]
fn a_library_on_disk_that_cannot_be_kept_leaves_nothing_lying_about() {
    let dir = std::env::temp_dir().join(format!("lc-keep-fails-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("catalog.log.v6-8.tmp")).unwrap();
    let (snap, log) = fixture(6).unwrap();
    std::fs::write(dir.join(SNAPSHOT), snap).unwrap();
    std::fs::write(dir.join(LOG), log).unwrap();

    let (_, c, r) = Journal::open(Box::new(FsStore::open(&dir).unwrap())).unwrap();
    assert_eq!((c.photos().count(), r.upgraded_from, r.kept.len()), (3, None, 0));
    let mut names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, [LOG, "catalog.log.v6-8.tmp", SNAPSHOT], "nothing but the library and the name that was taken");
    assert_eq!(std::fs::read(dir.join(SNAPSHOT)).unwrap(), snap.as_bytes());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A format 18 reader would accept these records but treat the smart album as unfiltered.
#[test]
fn missing_metadata_smart_albums_wait_for_a_current_snapshot() {
    let (base, log, _) = legacy_parts();
    let files = MemStore::new();
    files.set(SNAPSHOT, snap_at(18, &base, ""));
    files.set(LOG, log.into_bytes());
    let store = Refusing { files: files.clone(), refuse: |name| name == SNAPSHOT };
    let (mut journal, mut c, _) = Journal::open(Box::new(store)).unwrap();
    let mut album = Album::new(c.alloc_album_id(), "No caption");
    let id = album.id;
    let rules = Box::new(Filter { missing: Some("caption".into()), ..Default::default() });
    album.smart = Some(rules.clone());
    let add = Op::AddAlbum { album };
    let change = Op::Batch { ops: vec![Op::SetAlbumRules { id, rules }] };
    let before = files.get(LOG);
    assert!(journal.append(std::slice::from_ref(&add)).is_err());
    assert!(journal.append(&[change]).is_err());
    assert_eq!(files.get(LOG), before);
    drop(journal);

    let (mut journal, _, upgrade) = Journal::open(Box::new(files.clone())).unwrap();
    assert_eq!(upgrade.upgraded_from, Some(18));
    journal.append(&[add]).unwrap();
    drop(journal);
    let (_, reopened, _) = Journal::open(Box::new(files)).unwrap();
    assert_eq!(reopened.album(id).unwrap().smart.as_ref().unwrap().missing.as_deref(), Some("caption"));
}

#[test]
fn nested_missing_rules_wait_for_the_upgrade_but_older_rules_still_append() {
    let (base, log, _) = legacy_parts();
    let files = MemStore::new();
    files.set(SNAPSHOT, snap_at(18, &base, ""));
    files.set(LOG, log.into_bytes());
    let store = Refusing { files: files.clone(), refuse: |name| name == SNAPSHOT };
    let (mut journal, mut c, _) = Journal::open(Box::new(store)).unwrap();
    let grouped = |field: &str, value: &str| -> Box<Filter> {
        serde_json::from_value(serde_json::json!({"ruleSet":{"rules":[
            {"group":{"match":"none","rules":[{"field":field, "op":"is", "value":value}]}}
        ]}}))
        .unwrap()
    };
    let id = c.alloc_album_id();
    let mut album = Album::new(id, "With caption");
    album.smart = Some(grouped("missing", "caption"));
    let before = files.get(LOG);
    assert!(journal.append(&[Op::AddAlbum { album: album.clone() }]).is_err());
    assert_eq!(files.get(LOG), before);
    album.smart = Some(grouped("flag", "pick"));
    journal.append(&[Op::AddAlbum { album }]).unwrap();
    let before = files.get(LOG);
    let edit = Op::SetAlbumRules { id, rules: grouped("missing", "caption") };
    assert!(journal.append(&[Op::Batch { ops: vec![edit] }]).is_err());
    assert_eq!(files.get(LOG), before);
}

/// Given an older library whose upgrade can't be written, when it is opened, then it opens as it
/// was, with no copy of it left lying about: there is nothing to go back from.
#[test]
fn a_failed_upgrade_leaves_no_copy() {
    let (m, snap, log) = v6_library();
    let store = Refusing { files: m.clone(), refuse: |name| name == SNAPSHOT };
    let (_, c, r) = Journal::open(Box::new(store)).unwrap();
    assert_eq!((c.photos().count(), r.upgraded_from, r.kept.len()), (3, None, 0));
    assert_eq!((m.get(SNAPSHOT), m.get(LOG)), (Some(snap), Some(log)));
    assert_eq!(m.files.lock().unwrap().keys().collect::<Vec<_>>(), [LOG, SNAPSHOT]);
}

/// Given an older library whose upgrade is written but whose log then can't be emptied, when it
/// is opened, then it is upgraded all the same (the log's changes are in the snapshot, and are
/// passed over when it is read), and the files it was are kept: its way back is not thrown away
/// because something failed after the upgrade.
#[test]
fn an_upgrade_that_is_written_keeps_its_copies_whatever_fails_after() {
    let (m, snap, log) = v6_library();
    let store = Refusing { files: m.clone(), refuse: |name| name == LOG };
    let (_, c, r) = Journal::open(Box::new(store)).unwrap();
    assert_eq!((c.photos().count(), r.upgraded_from), (3, Some(6)));
    assert_eq!(r.kept, ["catalog.snap.v6-8", "catalog.log.v6-8"]);
    assert_eq!((m.get("catalog.snap.v6-8"), m.get("catalog.log.v6-8")), (Some(snap), Some(log.clone())));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
    // the log it could not empty is all in the snapshot
    assert_eq!(m.get(LOG), Some(log));
    let (_, mut again, r) = Journal::open(Box::new(m)).unwrap();
    again.revision = c.revision;
    assert_eq!((again, r.replayed, r.upgraded_from), (c, 0, None));
}

/// Given an older library whose log is damaged, when it is opened (which saves what could be
/// read in this build's format), then that is an upgrade like any other: the snapshot it was is
/// kept beside the damaged log.
#[test]
fn a_damaged_older_library_keeps_its_snapshot() {
    let (m, snap, log) = v6_library();
    // a record in the middle that is not what was written, with good ones after it
    let mut lines: Vec<String> = String::from_utf8(log).unwrap().lines().map(str::to_string).collect();
    lines[1] = lines[1].replacen("\"crc\":", "\"crc\":1", 1);
    let damaged = format!("{}\n", lines.join("\n")).into_bytes();
    m.set(LOG, damaged.clone());
    let (_, _, r) = Journal::open(Box::new(m.clone())).unwrap();
    let kept_log = r.damaged.clone().expect("damaged");
    assert_eq!((r.upgraded_from, r.kept.as_slice()), (Some(6), ["catalog.snap.v6-4".to_string()].as_slice()), "{r:?}");
    assert_eq!((m.get("catalog.snap.v6-4"), m.get(&kept_log)), (Some(snap), Some(damaged)));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

/// Given an older library whose log is damaged, when the upgrade is written but the damaged log
/// can't be replaced, then the library is refused (working in it would add changes after the
/// damage, where the next open would not read them), with the snapshot it was kept; and it
/// opens, repaired, once the log can be written.
#[test]
fn a_damaged_older_library_is_not_worked_in_with_its_damaged_log_in_place() {
    let (m, snap, log) = v6_library();
    let mut lines: Vec<String> = String::from_utf8(log).unwrap().lines().map(str::to_string).collect();
    lines[1] = lines[1].replacen("\"crc\":", "\"crc\":1", 1);
    m.set(LOG, format!("{}\n", lines.join("\n")).into_bytes());
    let store = Refusing { files: m.clone(), refuse: |name| name == LOG };
    let e = Journal::open(Box::new(store)).err().expect("refused");
    assert!(matches!(&e, CatalogError::Io(why) if why.contains("damaged log")), "{e}");
    assert_eq!(m.get("catalog.snap.v6-4"), Some(snap), "its way back stays");

    let (_, c, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(c.photos().count(), 3);
    assert!(r.damaged.is_some() && m.get(LOG).unwrap().is_empty(), "{r:?}");
}

/// Given an older library whose upgrade fails in a way that leaves it unknown whether it was
/// written (the snapshot can't be read afterwards), then the files it was are kept: the way
/// back is given up only when the library is known to be as it was.
#[test]
fn an_upgrade_that_cannot_be_checked_keeps_its_copies() {
    /// Fails the write of the snapshot, and every read of it after that.
    struct Blind {
        files: MemStore,
        failed: bool,
    }
    impl Store for Blind {
        fn read(&mut self, name: &str) -> std::io::Result<Option<Vec<u8>>> {
            if self.failed && name == SNAPSHOT {
                return Err(std::io::Error::other("unreadable"));
            }
            self.files.read(name)
        }
        fn write_atomic(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
            if name == SNAPSHOT {
                self.failed = true;
                return Err(std::io::Error::other("the share went away"));
            }
            self.files.write_atomic(name, data)
        }
        fn append(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
            self.files.append(name, data)
        }
        fn truncate(&mut self, name: &str, len: u64) -> std::io::Result<()> {
            self.files.truncate(name, len)
        }
        fn remove(&mut self, name: &str) -> std::io::Result<()> {
            self.files.remove(name)
        }
        fn describe(&self) -> String {
            "blind".into()
        }
    }
    let (m, snap, log) = v6_library();
    let e = Journal::open(Box::new(Blind { files: m.clone(), failed: false })).err().expect("refused");
    assert!(matches!(&e, CatalogError::Io(why) if why.contains("can't be told")), "{e}");
    assert_eq!((m.get("catalog.snap.v6-8"), m.get("catalog.log.v6-8")), (Some(snap), Some(log)));
}

/// Given an older library that was not upgraded at open (its files can't be kept), when a later
/// snapshot would upgrade it (a compaction, or closing), then that snapshot is not written: the
/// library stays as it was, with nothing half kept, and is never upgraded without its way back.
#[test]
fn a_library_that_could_not_be_kept_is_not_upgraded_by_a_later_snapshot_either() {
    let (m, snap, log) = v6_library();
    let store = Refusing { files: m.clone(), refuse: |name| name.starts_with("catalog.log.v") };
    let (mut j, c, r) = Journal::open(Box::new(store)).unwrap();
    assert_eq!(r.upgraded_from, None);
    assert!(j.snapshot(&c).is_err(), "closing");
    assert!(j.snapshot_in_background(&c).is_err(), "a compaction");
    assert_eq!((m.get(SNAPSHOT), m.get(LOG)), (Some(snap), Some(log)));
    assert_eq!(m.files.lock().unwrap().keys().collect::<Vec<_>>(), [LOG, SNAPSHOT], "nothing half kept");
}

/// Given an older library whose upgrade could not be written at open (a full disk), when a later
/// snapshot is written (the disk has room again), then the files it was are kept first, as the
/// open would have kept them, and the library is upgraded.
#[test]
fn a_library_left_in_its_old_format_keeps_its_files_when_a_later_snapshot_upgrades_it() {
    static FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    let (m, snap, log) = v6_library();
    let store = Refusing { files: m.clone(), refuse: |name| name == SNAPSHOT && FULL.load(std::sync::atomic::Ordering::SeqCst) };
    let (mut j, c, r) = Journal::open(Box::new(store)).unwrap();
    assert_eq!((r.upgraded_from, r.kept.len()), (None, 0));
    assert!(j.snapshot(&c).is_err(), "still full");
    assert_eq!(m.files.lock().unwrap().keys().collect::<Vec<_>>(), [LOG, "catalog.log.v6-8", SNAPSHOT, "catalog.snap.v6-8"], "kept, not upgraded");
    FULL.store(false, std::sync::atomic::Ordering::SeqCst);
    j.snapshot(&c).unwrap();
    assert_eq!((m.get("catalog.snap.v6-8"), m.get("catalog.log.v6-8")), (Some(snap), Some(log)));
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
}

/// Given an older library whose log is damaged and whose snapshot can't be kept, when it is
/// opened, then it is refused and left as it was (it is not repaired without its way back).
#[test]
fn a_damaged_older_library_whose_snapshot_cannot_be_kept_is_refused() {
    let (m, snap, log) = v6_library();
    let mut lines: Vec<String> = String::from_utf8(log).unwrap().lines().map(str::to_string).collect();
    lines[1] = lines[1].replacen("\"crc\":", "\"crc\":1", 1);
    let damaged = format!("{}\n", lines.join("\n")).into_bytes();
    m.set(LOG, damaged.clone());
    let store = Refusing { files: m.clone(), refuse: |name| name.starts_with("catalog.snap.v") };
    let e = Journal::open(Box::new(store)).err().expect("refused");
    assert!(matches!(&e, CatalogError::Io(why) if why.contains("can't be kept")), "{e}");
    assert_eq!((m.get(SNAPSHOT), m.get(LOG)), (Some(snap), Some(damaged)));
}

/// Given an older library that was not upgraded at open (its files can't be kept), when a later
/// snapshot upgrades it, then the files that snapshot kept are told once, after it is written
/// (not before, not for a snapshot that failed, and the open's report has none).
#[test]
fn the_files_a_later_snapshot_keeps_are_told_once_it_is_written() {
    static FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    let (m, _, _) = v6_library();
    let store = Refusing { files: m.clone(), refuse: |name| name == SNAPSHOT && FULL.load(std::sync::atomic::Ordering::SeqCst) };
    let (mut j, c, r) = Journal::open(Box::new(store)).unwrap();
    assert!(r.kept.is_empty());
    assert!(j.snapshot(&c).is_err(), "still full");
    assert!(j.take_kept().is_empty(), "kept for a snapshot that is not written: nothing to tell yet");
    FULL.store(false, std::sync::atomic::Ordering::SeqCst);
    j.snapshot(&c).unwrap();
    assert_eq!(j.take_kept(), ["catalog.snap.v6-8", "catalog.log.v6-8"]);
    assert!(j.take_kept().is_empty(), "once");
}

/// Given a library opened in its old format (its upgrade could not be written) that is then
/// changed, in this build's ops, before any snapshot is tried, when a later snapshot upgrades it,
/// then the files kept are the library as it was at open, under the names the open would have
/// given them: not the log as it is now, and nothing piles up. (An older build can read them
/// whatever was appended since.)
#[test]
fn files_kept_by_a_later_snapshot_are_the_library_as_it_was_at_open() {
    static FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    let (m, snap, log) = v6_library();
    let store = Refusing { files: m.clone(), refuse: |name| name == SNAPSHOT && FULL.load(std::sync::atomic::Ordering::SeqCst) };
    let (mut j, c, _) = Journal::open(Box::new(store)).unwrap();
    j.append(&[Op::SetLabelName { label: ColorLabel::ALL[0], name: Some("x".into()) }]).unwrap();
    assert!(m.get(LOG).unwrap().len() > log.len(), "the log has grown");
    assert!(j.snapshot(&c).is_err(), "still full");
    FULL.store(false, std::sync::atomic::Ordering::SeqCst);
    j.snapshot(&c).unwrap();
    assert_eq!(j.take_kept(), ["catalog.snap.v6-8", "catalog.log.v6-8"]);
    assert_eq!((m.get("catalog.snap.v6-8"), m.get("catalog.log.v6-8")), (Some(snap), Some(log)));
    let files = m.files.lock().unwrap();
    assert_eq!(files.keys().filter(|k| k.contains(".v6-")).count(), 2, "{:?}", files.keys());
}

/// Given a library left in its old format whose snapshot is in this build's format already (a
/// write that landed and reported a failure, before anything was kept), when snapshots are
/// written, then each of them works: the upgrade is done, with nothing to keep (the old files
/// are gone from under that name), and nothing is refused until the library is reopened.
#[test]
fn a_snapshot_that_landed_is_the_upgrade_done() {
    static FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    let (m, _, log) = v6_library();
    let store = Refusing { files: m.clone(), refuse: |name| name == SNAPSHOT && FULL.load(std::sync::atomic::Ordering::SeqCst) };
    let (mut j, c, _) = Journal::open(Box::new(store)).unwrap();
    FULL.store(false, std::sync::atomic::Ordering::SeqCst);
    m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":{VERSION},\"seq\":8,\"catalog\":{}}}\n", c.to_snapshot()).into_bytes());
    j.snapshot(&c).unwrap();
    j.snapshot(&c).unwrap();
    assert!(j.take_kept().is_empty());
    assert_eq!(snapshot_version(&m), u64::from(VERSION));
    assert!(!m.files.lock().unwrap().keys().any(|k| k.contains(".v6-")), "nothing kept from a snapshot that is not the old one");
    let _ = log;
}

/// Given a library left in its old format, when a snapshot lands after its files were kept but
/// reports a failure, and the snapshot is tried again, then the retry goes through, and the files
/// told are the old library, not the snapshot that is there now.
#[test]
fn a_snapshot_that_landed_after_its_files_were_kept_is_tried_again() {
    static LAND: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    struct Landing {
        inner: Refusing,
    }
    impl Store for Landing {
        fn read(&mut self, name: &str) -> std::io::Result<Option<Vec<u8>>> {
            self.inner.read(name)
        }
        fn write_atomic(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
            use std::sync::atomic::Ordering::SeqCst;
            if name == SNAPSHOT && LAND.load(SeqCst) == 1 {
                // lands, and says it did not (the share dropped the answer)
                self.inner.files.write_atomic(name, data)?;
                LAND.store(2, SeqCst);
                return Err(std::io::Error::other("the share went away"));
            }
            self.inner.write_atomic(name, data)
        }
        fn append(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
            self.inner.append(name, data)
        }
        fn truncate(&mut self, name: &str, len: u64) -> std::io::Result<()> {
            self.inner.truncate(name, len)
        }
        fn remove(&mut self, name: &str) -> std::io::Result<()> {
            self.inner.remove(name)
        }
        fn describe(&self) -> String {
            "landing".into()
        }
    }
    let (m, snap, log) = v6_library();
    let store =
        Landing { inner: Refusing { files: m.clone(), refuse: |name| name == SNAPSHOT && LAND.load(std::sync::atomic::Ordering::SeqCst) == 0 } };
    let (mut j, c, _) = Journal::open(Box::new(store)).unwrap();
    LAND.store(1, std::sync::atomic::Ordering::SeqCst);
    assert!(j.snapshot(&c).is_err(), "landed, and said it did not");
    assert_eq!(snapshot_version(&m), u64::from(VERSION), "it did land");
    // the upgrade landed: its way back is told now, not only after a later snapshot succeeds
    assert_eq!(j.take_kept(), ["catalog.snap.v6-8", "catalog.log.v6-8"]);
    j.snapshot(&c).unwrap();
    assert_eq!((m.get("catalog.snap.v6-8"), m.get("catalog.log.v6-8")), (Some(snap), Some(log)), "the old library, not the snapshot that landed");
    assert!(j.take_kept().is_empty(), "told once");
}

/// Given a library left in its old format whose snapshot failed after its files were kept, when
/// the snapshot is tried again (a compaction retries as the log grows), then the files are not
/// copied again: a large library is not written out in full at every retry.
#[test]
fn files_kept_for_a_failed_snapshot_are_not_written_again_on_a_retry() {
    static FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    let (m, _, _) = v6_library();
    let store = Refusing { files: m.clone(), refuse: |name| name == SNAPSHOT && FULL.load(std::sync::atomic::Ordering::SeqCst) };
    let (mut j, c, _) = Journal::open(Box::new(store)).unwrap();
    assert!(j.snapshot(&c).is_err());
    m.set("catalog.snap.v6-8", b"marker".to_vec());
    assert!(j.snapshot(&c).is_err(), "still full");
    assert_eq!(m.get("catalog.snap.v6-8"), Some(b"marker".to_vec()), "not written again");
    FULL.store(false, std::sync::atomic::Ordering::SeqCst);
    j.snapshot(&c).unwrap();
    assert_eq!(j.take_kept(), ["catalog.snap.v6-8", "catalog.log.v6-8"]);
}

/// Given a library restored from an older backup that reaches the same format and change as a set
/// kept before (other bytes under the same names), when it is upgraded, then the set kept before is
/// left as it was, and the new files are kept beside it, both under names ending `-2`.
#[test]
fn files_kept_before_are_never_overwritten() {
    let (m, snap, log) = v6_library();
    m.set("catalog.snap.v6-8", b"an earlier snapshot".to_vec());
    m.set("catalog.log.v6-8", b"an earlier log".to_vec());
    let (_, _, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!((r.upgraded_from, r.kept.as_slice()), (Some(6), ["catalog.snap.v6-8-2".to_string(), "catalog.log.v6-8-2".to_string()].as_slice()));
    assert_eq!((m.get("catalog.snap.v6-8"), m.get("catalog.log.v6-8")), (Some(b"an earlier snapshot".to_vec()), Some(b"an earlier log".to_vec())));
    assert_eq!((m.get("catalog.snap.v6-8-2"), m.get("catalog.log.v6-8-2")), (Some(snap), Some(log)));
}

/// Given that set and a copy of it with the same name taken too, when the library is upgraded, then the next free name is used.
#[test]
fn the_next_free_name_is_used_when_several_are_taken() {
    let (m, snap, _) = v6_library();
    for name in ["catalog.snap.v6-8", "catalog.snap.v6-8-2"] {
        m.set(name, name.as_bytes().to_vec());
    }
    let (_, _, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(r.kept, ["catalog.snap.v6-8-3", "catalog.log.v6-8-3"]);
    assert_eq!(m.get("catalog.snap.v6-8-3"), Some(snap));
}

/// Given kept files that are there already, byte for byte the same (an earlier open of this very library), when it is
/// opened, then they are the copy: nothing is written under another name.
#[test]
fn kept_files_that_are_there_already_are_reused() {
    let (m, snap, log) = v6_library();
    m.set("catalog.snap.v6-8", snap);
    m.set("catalog.log.v6-8", log);
    let (_, _, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(r.kept, ["catalog.snap.v6-8", "catalog.log.v6-8"]);
    assert!(!m.files.lock().unwrap().keys().any(|k| k.ends_with("-2")));
}

/// Given a set kept before whose snapshot is this very one but whose log holds other bytes, when the library is
/// upgraded, then both files of the new set take the next name, and the set kept before is left as it was.
#[test]
fn a_set_with_the_same_snapshot_and_another_log_is_not_reused_in_part() {
    let (m, snap, log) = v6_library();
    m.set("catalog.snap.v6-8", snap.clone());
    m.set("catalog.log.v6-8", b"another log".to_vec());
    let (_, _, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!(r.kept, ["catalog.snap.v6-8-2", "catalog.log.v6-8-2"]);
    assert_eq!((m.get("catalog.snap.v6-8"), m.get("catalog.log.v6-8")), (Some(snap.clone()), Some(b"another log".to_vec())));
    assert_eq!((m.get("catalog.snap.v6-8-2"), m.get("catalog.log.v6-8-2")), (Some(snap), Some(log)));
}

/// Given a hundred sets kept before under every name the upgrade may take, when the library is opened, then it is not
/// upgraded, nothing is written and nothing is removed: an upgrade that can't keep its files is not done.
#[test]
fn an_upgrade_is_refused_when_a_hundred_kept_sets_are_in_the_way() {
    let (m, snap, log) = v6_library();
    m.set("catalog.snap.v6-8", b"earlier".to_vec());
    for copy in 2..=100 {
        m.set(&format!("catalog.snap.v6-8-{copy}"), b"earlier".to_vec());
    }
    let before = m.files.lock().unwrap().clone();
    let (_, _, r) = Journal::open(Box::new(m.clone())).unwrap();
    assert_eq!((r.upgraded_from, r.kept.len()), (None, 0));
    assert_eq!(*m.files.lock().unwrap(), before, "nothing written or removed");
    assert_eq!((m.get(SNAPSHOT), m.get(LOG)), (Some(snap), Some(log)));
}

/// Given kept files that were there before and an upgrade that is then not written (a full disk), when the library is
/// opened, then they stay: only what this open wrote is removed again.
#[test]
fn an_upgrade_that_is_not_written_removes_only_what_it_kept() {
    let (m, snap, log) = v6_library();
    m.set("catalog.snap.v6-8", snap.clone());
    m.set("catalog.log.v6-8", log.clone());
    let store = Refusing { files: m.clone(), refuse: |name| name == SNAPSHOT };
    let (_, _, r) = Journal::open(Box::new(store)).unwrap();
    assert_eq!((r.upgraded_from, r.kept.len()), (None, 0));
    assert_eq!((m.get("catalog.snap.v6-8"), m.get("catalog.log.v6-8")), (Some(snap), Some(log)), "kept before, and still there");
    assert_eq!(snapshot_version(&m), 6);

    // and a different set that was in the way, with the new one not written whole
    let (m, snap, log) = v6_library();
    m.set("catalog.snap.v6-8", b"earlier".to_vec());
    m.set("catalog.log.v6-8", b"earlier".to_vec());
    let store = Refusing { files: m.clone(), refuse: |name| name.starts_with("catalog.log.v") };
    let (_, _, r) = Journal::open(Box::new(store)).unwrap();
    assert_eq!((r.upgraded_from, r.kept.len()), (None, 0));
    assert_eq!((m.get("catalog.snap.v6-8"), m.get("catalog.log.v6-8")), (Some(b"earlier".to_vec()), Some(b"earlier".to_vec())));
    assert_eq!((m.get(SNAPSHOT), m.get(LOG)), (Some(snap), Some(log)));
    assert_eq!(m.files.lock().unwrap().keys().collect::<Vec<_>>(), [LOG, "catalog.log.v6-8", SNAPSHOT, "catalog.snap.v6-8"], "nothing half kept");
}

/// Given a store that writes a kept file and then reports a failure (a network share that dropped its answer), when an
/// older library is opened, then it is not upgraded, and the file that landed is not left behind.
#[test]
fn a_kept_file_that_landed_despite_an_error_is_removed() {
    struct Dropped(MemStore);
    impl Store for Dropped {
        fn read(&mut self, name: &str) -> std::io::Result<Option<Vec<u8>>> {
            self.0.read(name)
        }
        fn write_atomic(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
            self.0.write_atomic(name, data)?;
            if name.starts_with("catalog.log.v") {
                return Err(std::io::Error::other("the share went away"));
            }
            Ok(())
        }
        fn append(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
            self.0.append(name, data)
        }
        fn truncate(&mut self, name: &str, len: u64) -> std::io::Result<()> {
            self.0.truncate(name, len)
        }
        fn remove(&mut self, name: &str) -> std::io::Result<()> {
            self.0.remove(name)
        }
        fn describe(&self) -> String {
            "dropped".into()
        }
    }
    let (m, snap, log) = v6_library();
    let (_, c, r) = Journal::open(Box::new(Dropped(m.clone()))).unwrap();
    assert_eq!((c.photos().count(), r.upgraded_from, r.kept.len()), (3, None, 0));
    assert_eq!((m.get(SNAPSHOT), m.get(LOG)), (Some(snap), Some(log)));
    assert_eq!(m.files.lock().unwrap().keys().collect::<Vec<_>>(), [LOG, SNAPSHOT], "nothing left of the kept set");
}

/// Given a store that keeps no replaced files (the browser's), when an older library is opened, then the report says so
/// (so a damaged log set aside beside it isn't presented as half of a copy of the library as it was).
#[test]
fn the_report_says_whether_the_store_keeps_files() {
    struct Browser(MemStore);
    impl Store for Browser {
        fn read(&mut self, name: &str) -> std::io::Result<Option<Vec<u8>>> {
            self.0.read(name)
        }
        fn write_atomic(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
            self.0.write_atomic(name, data)
        }
        fn append(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
            self.0.append(name, data)
        }
        fn truncate(&mut self, name: &str, len: u64) -> std::io::Result<()> {
            self.0.truncate(name, len)
        }
        fn keeps_replaced_formats(&self) -> bool {
            false
        }
        fn describe(&self) -> String {
            "browser".into()
        }
    }
    let (m, _, _) = v6_library();
    let (_, _, r) = Journal::open(Box::new(Browser(m.clone()))).unwrap();
    assert!(!r.kept_files && r.kept.is_empty() && r.upgraded_from == Some(6), "{r:?}");
    let (m, _, _) = v6_library();
    let (_, _, r) = Journal::open(Box::new(m)).unwrap();
    assert!(r.kept_files);
}

/// A sync server keeps an older user library with a denoise edit opening (it has no denoise models
/// to pin it to): the library is upgraded and the edit stays as it was, with no model.
#[test]
fn a_server_opens_an_older_library_with_a_denoise_edit() {
    let mut base = Catalog::new();
    let id = base.alloc_photo_id();
    let mut p = Photo::new(id, Source::File { path: "/p/a.dng".into() }, "a.dng", "DNG", 160, 120, "2026-01-01");
    Arc::make_mut(&mut p.develop).enhance.denoise = 25.0;
    base.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    let m = MemStore::new();
    m.set(SNAPSHOT, fork_snap(21, &base));
    assert!(Journal::open(Box::new(m.clone())).is_err(), "a device's open still needs the model");
    let server = crate::sync::ServerCore::open(Box::new(m.clone())).unwrap();
    let e = &server.catalog().photo(id).unwrap().develop.enhance;
    assert_eq!((e.denoise, e.denoise_model.as_ref()), (25.0, None), "the edit is kept, unpinned");
    assert_eq!(snapshot_version(&m), u64::from(VERSION), "and the library is upgraded");
}

/// A lens profile chosen by hand (#1049) is a value of `EmbeddedLens.source` that builds before format 17 can't read:
/// a library from one is upgraded (its files kept, so the older build refuses the new one as newer instead of
/// misreading it), and the chosen profile is there when the library is opened again.
#[test]
fn a_library_before_chosen_lens_profiles_is_upgraded() {
    use lightcraft_develop::{EmbeddedLens, LensSource};
    for older in [15, 16] {
        let (base, _, _) = legacy_parts();
        let m = MemStore::new();
        m.set(
            SNAPSHOT,
            format!("{{\"format\":\"lightcraft-catalog\",\"version\":{older},\"seq\":2,\"catalog\":{}}}\n", base.to_snapshot()).into_bytes(),
        );
        let (mut j, c, r) = Journal::open(Box::new(m.clone())).unwrap();
        assert_eq!(r.upgraded_from, Some(older), "v{older}");
        assert!(!r.kept.is_empty(), "v{older}: the files it was are kept");
        let id = c.photos().next().unwrap().id;
        j.append(&[Op::SetEmbeddedLens { id, lens: Some(Box::new(EmbeddedLens { source: LensSource::Chosen, ..Default::default() })) }]).unwrap();
        drop(j);
        let (_, c, _) = Journal::open(Box::new(m)).unwrap();
        assert_eq!(c.photo(id).unwrap().embedded_lens.as_ref().map(|l| l.source), Some(LensSource::Chosen), "v{older}");
    }
}

/// Given a library left at an older format because its upgrade could not be written, when a source fact is appended, then
/// it is refused (an older build of this fork would drop it, and upstream's 18 to 27 read as older here too) and accepted
/// in this build's format, which records and replays it.
#[test]
fn source_facts_are_refused_until_the_library_is_in_this_builds_format() {
    for (version, accepted) in [(17, false), (18, false), (27, false), (VERSION, true)] {
        let (catalog, _, _) = legacy_parts();
        let id = catalog.photos().next().unwrap().id;
        let files = MemStore::new();
        files.set(SNAPSHOT, snap_at(version, &catalog, ""));
        let store = Refusing { files: files.clone(), refuse: |name| name == SNAPSHOT };
        let (mut journal, _, _) = Journal::open(Box::new(store)).unwrap();
        let fact = Op::SetSourceWb { id, wb: None, relative: None };
        assert_eq!(journal.append(&[fact]).is_ok(), accepted, "left at format {version}");
    }
}

/// Given a library left at format 21, when a smart album's text holds a film search token (`film:portra`, a constraint here
/// and plain text to a format-21 build), then the append is refused; a quoted phrase and an ordinary search are literal text
/// in both and save, whether the op sets an album's rules or adds a smart album inside a batch.
#[test]
fn film_search_tokens_wait_for_the_format_22_snapshot() {
    use crate::{Album, AlbumId, Filter};
    let (base, log, _) = legacy_parts();
    let files = MemStore::new();
    files.set(SNAPSHOT, snap_at(21, &base, ""));
    files.set(LOG, log.into_bytes());
    let blocked = Refusing { files: files.clone(), refuse: |name| name == SNAPSHOT };
    let (mut journal, _, _) = Journal::open(Box::new(blocked)).unwrap();
    let text = |t: &str| Filter { text: t.into(), ..Default::default() };
    for (search, accepted) in [
        ("film:portra", false),
        ("rating:3 filmlens:\"smc 50\"", false),
        ("filmstoc\u{212A}:portra", false),
        ("\"film:portra\"", true),
        ("portra 400", true),
    ] {
        let set = Op::SetAlbumRules { id: AlbumId(1), rules: Box::new(text(search)) };
        let add = Op::AddAlbum { album: Album { smart: Some(Box::new(text(search))), ..Album::new(AlbumId(2), "Film") } };
        for op in [set, Op::Batch { ops: vec![add] }] {
            assert_eq!(journal.append(&[op]).is_ok(), accepted, "{search:?}");
        }
    }
}

/// `json` as upstream writes it: its film-model negative conversion under `negative`.
fn as_upstream(json: &str) -> String {
    assert!(json.contains("\"film_negative\":{"));
    json.replace("\"film_negative\":{", "\"negative\":{")
}

/// A library as upstream wrote it in its formats 16 to 27 opens with everything those formats added, from its snapshot
/// and from its log, and is upgraded with its files kept. An edit with denoise and no model there stays so: upstream
/// names the model of each edit as it is made. (The numbers 16 to 25 are formats of this fork too; the snapshot's
/// header says which it is.)
#[test]
fn upstream_v16_to_v27_library_keeps_its_fields_and_is_upgraded() {
    use lightcraft_develop::{EmbeddedLens, LensSource};
    let mut c = Catalog::new();
    let (Op::AddPhoto { photo: mut p }, other) = (photo(&mut c), photo(&mut c)) else { panic!("photo() adds a photo") };
    let id = p.id;
    let mut s = DevelopSettings::default();
    s.enhance.denoise = 30.0;
    let n = &mut s.film_negative;
    (n.enabled, n.preset, n.contrast, n.measure_border, n.separation) = (true, "Portra 400".into(), 12.0, 0.2, 5.0);
    n.base = Some([0.4, 0.3, 0.2]);
    let edited = Arc::new(s);
    p.develop = edited.clone();
    p.history = vec![HistoryStep { label: IMPORT_STEP.into(), settings: Arc::default(), at: None, start: true }];
    p.lens_checked = "1:old".into();
    p.as_shot_wb = Some((5200.0, 3.0));
    p.source_relative_wb = Some(true);
    p.sidecar_read_profile = Some(Box::new("lc.color".into()));
    p.dng_origin = Some(Box::new(("raw".into(), "dng".into())));
    let lens = serde_json::json!({"vignette":{"k":{"attenuation":[-0.8, -0.3, 0.05]}, "center":{"x":0.5, "y":0.5}, "radius":0.6}, "source":"chosen"});
    p.embedded_lens = Some(Box::new(serde_json::from_value::<EmbeddedLens>(lens).unwrap()));
    p.meta.edit_details(|d| (d.film_stock, d.film_camera, d.film_lens) = ("Portra 400".into(), "Pentax K1000".into(), "SMC 50mm f/2".into()));
    c.apply(Op::AddPhoto { photo: p }).unwrap();
    c.apply(other).unwrap();
    let ids: Vec<PhotoId> = c.photos().map(|p| p.id).collect();
    let (ordered, smart) = (c.alloc_album_id(), c.alloc_album_id());
    let order = vec![ids[1], ids[0]];
    c.apply(Op::AddAlbum { album: Album { photos: ids.clone(), photo_order: order.clone(), ..Album::new(ordered, "Ordered") } }).unwrap();
    let rules = Filter { missing: Some("caption".into()), ..Default::default() };
    c.apply(Op::AddAlbum { album: Album { smart: Some(Box::new(rules)), ..Album::new(smart, "No caption") } }).unwrap();
    let snap = as_upstream(&c.to_snapshot());

    // the other photo gets the same conversion in the log
    let change = Op::SetDevelop { id: ids[1], settings: edited.clone(), label: "Convert".into(), edited: None };
    let body = as_upstream(&serde_json::to_string(&change).unwrap());
    let log = format!("{{\"seq\":3,\"crc\":{},\"op\":{body}}}\n", crc32fast::hash(body.as_bytes()));
    c.apply(change).unwrap();

    for v in 16..=27 {
        let m = MemStore::new();
        m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":{v},\"seq\":2,\"catalog\":{snap}}}\n").into_bytes());
        m.set(LOG, log.clone().into_bytes());
        let (journal, loaded, r) = Journal::open(Box::new(m.clone())).unwrap_or_else(|e| panic!("v{v}: {e}"));
        assert_eq!((r.upgraded_from, r.replayed, r.kept.len()), (Some(v), 1, 2), "v{v}");
        assert_eq!(snapshot_version(&m), u64::from(VERSION));
        drop(journal);
        let (_, again, _) = Journal::open(Box::new(m)).unwrap();
        for (what, got) in [("opened", &loaded), ("opened again", &again)] {
            assert_eq!(got.to_snapshot(), c.to_snapshot(), "v{v} {what}");
            for id in &ids {
                let d = &got.photo(*id).unwrap().develop;
                assert_eq!(d.film_negative, edited.film_negative, "v{v} {what}");
                assert!(!d.negative.enabled, "v{v} {what}: not this fork's conversion as well");
                assert_eq!(d.enhance.denoise_model, None, "v{v} {what}");
            }
            assert_eq!(got.photo(id).unwrap().embedded_lens.as_ref().map(|l| l.source), Some(LensSource::Chosen));
            assert_eq!(got.album_photo_order(ordered), order, "v{v} {what}");
        }
    }
}

/// A library of this fork's formats 15 to 25 says nowhere which model its denoise edits were made with, so the upgrade
/// names the one before, whether it was compacted (its snapshot names the `defaults`) or is all in its log since it was
/// made; its own negative conversion stays what it is. Upstream's library that is all in its log names a model in the
/// edits it made, and is left as it is.
#[test]
fn fork_v15_to_v25_library_pins_its_denoise_edits_and_keeps_its_negatives() {
    let pin = DenoiseModelPin { id: "before".into(), version: "1".into(), sha256: None };
    let mut c = Catalog::new();
    let Op::AddPhoto { photo: mut p } = photo(&mut c) else { panic!("photo() adds a photo") };
    let id = p.id;
    let s = Arc::make_mut(&mut p.develop);
    s.enhance.denoise = 20.0;
    (s.negative.enabled, s.negative.contrast) = (true, 15.0);
    let negative = s.negative;
    let add = Op::AddPhoto { photo: p };
    c.apply(add.clone()).unwrap();
    let never_compacted = |v: u32, ops: &[&Op]| {
        let m = MemStore::new();
        let empty = Catalog::new().to_snapshot();
        m.set(SNAPSHOT, format!("{{\"format\":\"lightcraft-catalog\",\"version\":{v},\"seq\":0,\"catalog\":{empty}}}\n").into_bytes());
        let log: String = ops.iter().zip(1..).map(|(op, seq)| format!("{}\n", encode_record(seq, op))).collect();
        m.set(LOG, log.into_bytes());
        m
    };
    for v in 15..=25 {
        let compacted = MemStore::new();
        compacted.set(SNAPSHOT, fork_snap(v, &c));
        for (what, m) in [("compacted", compacted), ("never compacted", never_compacted(v, &[&add]))] {
            assert!(Journal::open(Box::new(m.clone())).is_err(), "v{v} {what}: the model has to be given");
            let (_, loaded, r) = Journal::open_with_legacy_denoise(Box::new(m), || Ok(pin.clone())).unwrap();
            assert_eq!(r.upgraded_from, Some(v), "v{v} {what}");
            let d = &loaded.photo(id).unwrap().develop;
            assert_eq!(d.enhance.denoise_model.as_ref(), Some(&pin), "v{v} {what}");
            assert_eq!((d.negative, d.film_negative.enabled), (negative, false), "v{v} {what}");
        }
        // upstream's: one edit names its model, so the one that names none has none
        let mut theirs = c.clone();
        let Op::AddPhoto { photo: mut p } = photo(&mut theirs) else { panic!("photo() adds a photo") };
        let s = Arc::make_mut(&mut p.develop);
        (s.enhance.denoise, s.enhance.denoise_model) = (40.0, Some(pin.clone()));
        let (_, loaded, _) = Journal::open(Box::new(never_compacted(v, &[&add, &Op::AddPhoto { photo: p }]))).unwrap();
        assert_eq!(loaded.photo(id).unwrap().develop.enhance.denoise_model, None, "v{v}");
    }
}

/// Only upstream's conversion is read under the other name: this fork's own, and the same letters in a text, stay.
#[test]
fn only_upstreams_negative_is_renamed() {
    let renamed = |s: &str| String::from_utf8(journal::upstream_names(s.as_bytes()).into_owned()).unwrap();
    let ours = r#"{"negative":{"enabled":true,"kind":"color","base":[1.0,1.0,1.0]},"film":{"preset":"x"}}"#;
    assert_eq!(renamed(ours), ours);
    let theirs = r#"[{"negative":{"enabled":true,"advanced":false,"preset":"Gold","measured":{"base":[1,1,1]}}},{"negative":{"kind":"bw"}}]"#;
    assert_eq!(renamed(theirs), theirs.replacen("\"negative\"", "\"film_negative\"", 1));
    let text = serde_json::json!({"title": r#""negative":{"preset":"x"}"#}).to_string();
    assert_eq!(renamed(&text), text);
    assert_eq!(renamed("{\"negative\":{"), "{\"negative\":{", "cut short");
}
