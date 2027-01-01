use std::sync::Arc;

use lightcraft_develop::DevelopSettings;
use serde_json::json;

use super::sync::*;
use super::*;

fn add_photo(c: &mut Catalog) -> Op {
    let id = c.alloc_photo_id();
    Op::AddPhoto { photo: Box::new(Photo::new(id, Source::Demo { scene: 1 }, "a.jpg", "JPEG", 60, 40, "2026-01-01T00:00:00")) }
}

fn develop(c: &Catalog, id: PhotoId, f: impl FnOnce(&mut DevelopSettings)) -> Op {
    let mut s = (*c.photo(id).unwrap().develop).clone();
    f(&mut s);
    Op::SetDevelop { id, settings: Arc::new(s), label: "Edit".into(), edited: None }
}

/// A device: its catalog, pending changes and how far it has pulled.
struct Replica {
    cat: Catalog,
    out: Outbox,
    cursor: u64,
    space: u32,
    dirty: bool,
}

impl Replica {
    fn join(s: &ServerCore, space: u32) -> Replica {
        let (cursor, snap) = s.snapshot();
        let mut cat = Catalog::from_snapshot(&snap).unwrap();
        cat.set_id_space(space);
        Replica { cat, out: Outbox::default(), cursor, space, dirty: false }
    }
    fn local(&mut self, op: Op) {
        if let Ok(inv) = self.cat.apply(op.clone()) {
            self.out.record(&op, &inv, &self.cat);
        }
    }
    fn pull(&mut self, s: &mut ServerCore) {
        match s.since(self.cursor, usize::MAX).unwrap() {
            Pull::Ops(ops) => {
                for (seq, op) in ops {
                    if let Some(op) = self.out.merge_remote(&op)
                        && self.cat.apply(op).is_err()
                    {
                        self.dirty = true;
                    }
                    self.cursor = seq;
                }
            }
            Pull::Gone => self.dirty = true,
        }
    }
    fn push(&mut self, s: &mut ServerCore, lose_ack: bool) {
        let (ops, pushed) = self.out.take_push(usize::MAX, &self.cat);
        if ops.is_empty() {
            return;
        }
        match s.push(self.cursor, &ops) {
            Ok(head) if !lose_ack => {
                self.out.acked(&pushed);
                self.cursor = head;
            }
            Ok(_) | Err(PushError::Behind { .. }) | Err(PushError::Storage(_)) => {}
            Err(PushError::Rejected { index, .. }) => {
                self.out.rejected(&pushed, index);
                self.dirty = true;
            }
        }
    }
    fn repair(&mut self, s: &ServerCore) {
        let (seq, snap) = s.snapshot();
        let mut c = Catalog::from_snapshot(&snap).unwrap();
        carry_local(&self.cat, &mut c);
        c.set_id_space(self.space);
        self.out.rebase(&self.cat, &mut c);
        self.cat = c;
        self.cursor = seq;
        self.dirty = false;
    }
    fn sync(&mut self, s: &mut ServerCore) {
        // (through its file, as when the app opens again)
        self.out = serde_json::from_slice(&serde_json::to_vec(&self.out).unwrap()).unwrap();
        self.pull(s);
        if self.dirty {
            self.repair(s);
        }
        self.push(s, false);
    }
}

/// What every device must agree on (ids counters and device-local state aside).
fn shared(c: &Catalog) -> Catalog {
    let mut c = c.clone();
    for p in c.photos.values_mut() {
        let p = Arc::make_mut(p);
        p.history.clear();
        p.local_baseline = None;
    }
    c.next_photo = 0;
    c.next_album = 0;
    c.next_stack = 0;
    c.browsed.clear();
    // (both revisions: the library revision counts the ops of this device, and is part of what Catalog compares)
    c.set_revision(0);
    c
}

fn server() -> ServerCore {
    ServerCore::open(Box::new(MemStore::new())).unwrap()
}

#[test]
fn id_spaces_keep_devices_apart() {
    let mut a = Catalog::new();
    let legacy = a.alloc_photo_id();
    assert_eq!(legacy, PhotoId(1), "a library that never synced is unchanged");
    a.set_id_space(3);
    let p = a.alloc_photo_id();
    assert_eq!(p.0, (3 << ID_SPACE_SHIFT) | 1);
    assert_eq!(a.alloc_album_id().0, (3 << ID_SPACE_SHIFT) | 1);
    // a photo from another device's space doesn't move this device's counter
    let other = PhotoId((5 << ID_SPACE_SHIFT) | 9);
    a.apply(Op::AddPhoto { photo: Box::new(Photo::new(other, Source::Demo { scene: 1 }, "x", "JPEG", 1, 1, "t")) }).unwrap();
    assert_eq!(a.alloc_photo_id().0, (3 << ID_SPACE_SHIFT) | 2);
    // reopened (the counter is saved), and re-entering the space after the highest id in it
    let mut b = Catalog::from_snapshot(&a.to_snapshot()).unwrap();
    b.set_id_space(3);
    assert_eq!(b.alloc_photo_id().0, (3 << ID_SPACE_SHIFT) | 3);
    let mut c = Catalog::from_snapshot(&a.to_snapshot()).unwrap();
    c.set_id_space(5);
    assert_eq!(c.alloc_photo_id().0, (5 << ID_SPACE_SHIFT) | 10);
    // hostile ids don't overflow
    c.apply(Op::AddPhoto { photo: Box::new(Photo::new(PhotoId(u64::MAX), Source::Demo { scene: 1 }, "x", "JPEG", 1, 1, "t")) }).unwrap();
}

#[test]
fn merge3_keeps_both_sides() {
    let base = json!({"light": {"exposure": 0, "contrast": 0}, "photos": [1, 2, 3], "curve": [0, 1]});
    let ours = json!({"light": {"exposure": 1, "contrast": 0}, "photos": [1, 3, 4], "curve": [0, 2]});
    let theirs = json!({"light": {"exposure": 0, "contrast": 20}, "photos": [1, 2, 3, 5], "curve": [0, 3]});
    assert_eq!(
        merge3(&base, &ours, &theirs),
        json!({"light": {"exposure": 1, "contrast": 20}, "photos": [1, 3, 5, 4], "curve": [0, 2]}),
        "both sliders, both album changes; other arrays are one value (ours)"
    );
    // a field only we added, one only we removed
    assert_eq!(merge3(&json!({"a": 1}), &json!({"b": 2}), &json!({"a": 1, "c": 3})), json!({"b": 2, "c": 3}));
    assert_eq!(merge3(&json!(1), &json!(1), &json!(2)), json!(2), "unchanged here: theirs");
}

#[test]
fn outbox_records_shared_changes_only() {
    let mut c = Catalog::new();
    let add = add_photo(&mut c);
    let mut out = Outbox::default();
    let inv = c.apply(add.clone()).unwrap();
    out.record(&add, &inv, &c);
    let id = PhotoId(1);
    // a batch is recorded op by op; History stays here
    let batch = Op::Batch {
        ops: vec![
            Op::SetRating { id, rating: 3 },
            Op::PushHistory { id, step: HistoryStep { label: "x".into(), settings: Arc::default(), at: None, start: false } },
            Op::SetBrowsed { folder: "/x".into(), at: Some("t".into()) },
        ],
    };
    let inv = c.apply(batch.clone()).unwrap();
    out.record(&batch, &inv, &c);
    let (ops, _) = out.take_push(10, &c);
    assert_eq!(ops.len(), 2);
    assert!(matches!(ops[1], Op::SetRating { rating: 3, .. }));
    // a second change to the same value replaces the pending one (and moves it last)
    let op = Op::SetRating { id, rating: 5 };
    let inv = c.apply(op.clone()).unwrap();
    out.record(&op, &inv, &c);
    assert_eq!(out.len(), 2);

    // a Local record isn't shared until it's added to the library, then it goes whole
    let mut local = Photo::new(c.alloc_photo_id(), Source::File { path: "/disk/b.jpg".into() }, "b.jpg", "JPEG", 1, 1, "t");
    local.local = true;
    local.content_hash = Some("00ff".into());
    let lid = local.id;
    let add = Op::AddPhoto { photo: Box::new(local) };
    let inv = c.apply(add.clone()).unwrap();
    out.record(&add, &inv, &c);
    let rate = Op::SetRating { id: lid, rating: 2 };
    let inv = c.apply(rate.clone()).unwrap();
    out.record(&rate, &inv, &c);
    assert_eq!(out.len(), 2);
    let promote = Op::SetLocal { id: lid, local: false };
    let inv = c.apply(promote.clone()).unwrap();
    out.record(&promote, &inv, &c);
    let (ops, _) = out.take_push(10, &c);
    let Some(Op::AddPhoto { photo }) = ops.last() else { panic!("{ops:?}") };
    assert_eq!((photo.rating, photo.local), (2, false));
    assert_eq!(photo.source, Source::File { path: "web/00ff/b.jpg".into() }, "points at its content");
}

#[test]
fn outbox_changes_name_their_record_and_value() {
    let mut c = Catalog::new();
    let add = add_photo(&mut c);
    let mut out = Outbox::default();
    let inv = c.apply(add.clone()).unwrap();
    out.record(&add, &inv, &c);
    let id = PhotoId(1);
    let op = Op::SetRating { id, rating: 4 };
    let inv = c.apply(op.clone()).unwrap();
    out.record(&op, &inv, &c);
    let got: Vec<(Subject, &str)> = out.changes().collect();
    assert_eq!(got, vec![(Subject::Photo(id), "add"), (Subject::Photo(id), "rating")]);

    // every key `key_of` makes reads back, and one that isn't a key reads as `Other` (never a panic)
    assert_eq!(parse_key("a7.name"), (Subject::Album(AlbumId(7)), "name"));
    assert_eq!(parse_key("s3.set"), (Subject::Stack(StackId(3)), "set"));
    assert_eq!(parse_key("label.Red"), (Subject::LabelName("Red".into()), "name"));
    assert_eq!(parse_key("keyword.travel|rome"), (Subject::Keyword("travel|rome".into()), "keyword"));
    for bad in ["", "p", "p.", "pX.rating", "p99999999999999999999.rating", "zz", "é.é"] {
        assert!(matches!(parse_key(bad), (Subject::Other(_), "")), "{bad:?}");
    }
}

#[test]
fn outbox_acks_only_what_did_not_change() {
    let mut c = Catalog::new();
    let add = add_photo(&mut c);
    c.apply(add).unwrap();
    let id = PhotoId(1);
    let mut out = Outbox::default();
    let op = Op::SetRating { id, rating: 1 };
    let inv = c.apply(op.clone()).unwrap();
    out.record(&op, &inv, &c);
    let (_, pushed) = out.take_push(10, &c);
    // changed again while the push was on its way
    let op = Op::SetRating { id, rating: 2 };
    let inv = c.apply(op.clone()).unwrap();
    out.record(&op, &inv, &c);
    out.acked(&pushed);
    assert_eq!(out.len(), 1);
    // our op coming back (its ack was lost) settles it
    assert_eq!(out.merge_remote(&Op::SetRating { id, rating: 2 }), None);
    assert!(out.is_empty());
}

#[test]
fn server_core_orders_validates_and_persists() {
    let store = MemStore::new();
    let mut s = ServerCore::open(Box::new(store.clone())).unwrap();
    let mut c = Catalog::new();
    c.set_id_space(1);
    let add = add_photo(&mut c);
    let Op::AddPhoto { photo } = &add else { panic!("{add:?}") };
    let id = photo.id;
    assert_eq!(s.push(0, std::slice::from_ref(&add)), Ok(1));
    assert_eq!(s.push(0, &[Op::SetRating { id, rating: 1 }]), Err(PushError::Behind { head: 1 }));
    // all or nothing
    let r = s.push(1, &[Op::SetRating { id, rating: 4 }, Op::SetRating { id: PhotoId(77), rating: 1 }]);
    assert!(matches!(r, Err(PushError::Rejected { index: 1, .. })), "{r:?}");
    assert_eq!(s.catalog().photo(id).unwrap().rating, 0);
    // device-local ops and batches aren't accepted
    assert!(matches!(s.push(1, &[Op::SetBrowsed { folder: "/x".into(), at: None }]), Err(PushError::Rejected { index: 0, .. })));
    assert!(matches!(s.push(1, &[Op::Batch { ops: vec![] }]), Err(PushError::Rejected { .. })));
    assert_eq!(s.push(1, &[Op::SetRating { id, rating: 4 }]), Ok(2));
    assert_eq!(s.since(0, 10).unwrap(), Pull::Ops(vec![(1, add), (2, Op::SetRating { id, rating: 4 })]));
    assert_eq!(s.since(1, 10).unwrap(), Pull::Ops(vec![(2, Op::SetRating { id, rating: 4 })]));
    assert_eq!(s.since(2, 10).unwrap(), Pull::Ops(vec![]));
    drop(s);
    let s = ServerCore::open(Box::new(store)).unwrap();
    assert_eq!((s.head(), s.catalog().photo(id).unwrap().rating), (2, 4));
}

/// The library is read in pages, all from the copy taken at the first page however the library
/// changes meanwhile; a copy that is gone is read again, unless nothing changed since.
#[test]
fn snapshot_reads_in_pages_from_one_copy() {
    let store = MemStore::new();
    let mut s = ServerCore::open(Box::new(store.clone())).unwrap();
    let mut c = Catalog::new();
    c.set_id_space(1);
    let mut ids = Vec::new();
    for _ in 0..5 {
        let add = add_photo(&mut c);
        let Op::AddPhoto { photo } = &add else { panic!("{add:?}") };
        ids.push(photo.id);
        s.push(s.head(), &[add]).unwrap();
    }
    s.push(s.head(), &[Op::AddAlbum { album: Album::new(c.alloc_album_id(), "Trip") }]).unwrap();
    let before = s.catalog().to_snapshot();
    let mut read = s.snapshot_page(None, 2).unwrap();
    assert_eq!((read.catalog.len(), read.catalog.albums().count(), read.total), (2, 1, Some(5)));
    // another device changes the library half-way
    s.push(s.head(), &[Op::SetRating { id: ids[4], rating: 5 }, add_photo(&mut c)]).unwrap();
    let mut pages = 1;
    while let Some(next) = read.next.clone() {
        let page = s.snapshot_page(Some(&next), 2).unwrap();
        assert_eq!(page.catalog.albums().count(), 0, "albums come with the first page only");
        assert!(read.add_page(page));
        pages += 1;
    }
    assert_eq!(pages, 3);
    assert_eq!(read.catalog.to_snapshot(), before, "the library as it was at the first page");
    // a page of another copy isn't added
    let other = s.snapshot_page(None, 2).unwrap();
    assert!(!read.add_page(other.clone()));
    // the server restarted: the copy is gone; read again unless nothing changed since
    let at_head = other.next.unwrap();
    let gone = format!("{}.{}", read.seq, ids[1].0);
    let mut s = ServerCore::open(Box::new(store)).unwrap();
    assert!(s.snapshot_page(Some(&gone), 2).is_none());
    assert_eq!(s.snapshot_page(Some(&at_head), 10).unwrap().catalog.len(), 4);
    // only a few copies are kept: the oldest goes
    for _ in 0..4 {
        s.push(s.head(), &[add_photo(&mut c)]).unwrap();
        s.snapshot_page(None, 1).unwrap();
    }
    assert!(s.snapshot_page(Some(&at_head), 10).is_none());
    // a cursor that isn't one
    assert!(s.snapshot_page(Some("x"), 10).is_none() && s.snapshot_page(Some("1.y"), 10).is_none());
}

/// A merge patch turns its base back into what it was made from: changed members, nested
/// objects, members gone (an enum's other variant, a map's key), arrays whole.
#[test]
fn merge_patches_round_trip() {
    let cases = [
        (json!({"a": 1, "b": {"x": 1, "y": 2}}), json!({"a": 1, "b": {"x": 1, "y": 3}})),
        (json!({"shape": {"Radial": {"r": 1}}}), json!({"shape": {"Linear": {"a": 2}}})),
        (json!({"m": {"k1": 1, "k2": 2}}), json!({"m": {"k1": 1}})),
        (json!({"m": {"k1": 1}}), json!({"m": {}})),
        (json!({"list": [1, 2, 3]}), json!({"list": [1, 3]})),
        (json!({"o": null}), json!({"o": {"set": true}})),
        (json!({"o": {"set": true}}), json!({"o": [1]})),
        (json!({"a": 1}), json!(7)),
        (json!({"a": 1}), json!({"a": 1, "new": "x"})),
    ];
    for (base, v) in cases {
        let d = diff(&base, &v);
        assert_eq!(patch(&base, &d), v, "{base} → {v} via {d}");
    }
    assert_eq!(diff(&json!({"a": 1, "b": 2}), &json!({"a": 1, "b": 2})), json!({}), "nothing differs: nothing written");
    // (a member set to null comes back left out, which reads the same into an `Option`)
    assert_eq!(patch(&json!({"o": {"k": 1}}), &diff(&json!({"o": {"k": 1}}), &json!({"o": null}))), json!({}));
}

/// Compact pages hold the same photos, edited or not, in a fraction of the bytes; a page that
/// isn't compact reads as before.
#[test]
fn compact_pages_hold_the_same_photos() {
    use lightcraft_develop::{Mask, MaskComponent, MaskOp, MaskShape, WbMode};
    let mut s = server();
    let mut c = Catalog::new();
    c.set_id_space(1);
    let mut edit = DevelopSettings::default();
    lightcraft_develop::controls::set(&mut edit, "light.exposure", 1.25);
    edit.wb.mode = WbMode::Auto;
    edit.crop.aspect = Some((3, 2));
    edit.disabled_sections.push("effects".into());
    edit.masks.push(Mask {
        id: 1,
        components: vec![
            MaskComponent { name: Some("sky".into()), op: MaskOp::Add, invert: false, shape: MaskShape::Sky, depth: None },
            MaskComponent {
                name: None,
                op: MaskOp::Add,
                invert: true,
                shape: MaskShape::Prompt { text: "the car".into(), seg: None, detail: vec![], edge: 0.0 },
                depth: None,
            },
        ],
        ..Default::default()
    });
    let mut look = DevelopSettings::default();
    lightcraft_develop::controls::set(&mut look, "light.contrast", 20.0);
    for i in 0..20 {
        let Op::AddPhoto { mut photo } = add_photo(&mut c) else { panic!("not a photo") };
        if i == 0 {
            photo.develop = Arc::new(edit.clone());
            photo.import_look = Some(Arc::new(look.clone()));
            photo.versions.push(Version { name: "v1".into(), created: "2026-01-02T00:00:00".into(), settings: Arc::new(edit.clone()), auto: false });
        }
        s.push(s.head(), &[Op::AddPhoto { photo }]).unwrap();
    }
    let page = s.snapshot_page(None, 100).unwrap();
    let full = serde_json::to_string(&page).unwrap();
    let compact = serde_json::to_string(&compact_page(page.clone()).unwrap()).unwrap();
    assert!(compact.starts_with("{\"defaults\":"), "{}", &compact[..40]);
    let back = proto::Snapshot::from_json(&compact).unwrap();
    assert_eq!(back.catalog, page.catalog);
    let untouched: Vec<_> = back.catalog.photos().skip(1).map(|p| p.develop.clone()).collect();
    assert!(untouched.windows(2).all(|w| Arc::ptr_eq(&w[0], &w[1])), "the untouched photos share one copy of their settings");
    assert_eq!((back.seq, back.next, back.total, back.defaults), (page.seq, None, Some(20), None));
    assert!(compact.len() * 3 < full.len(), "{} → {} bytes", full.len(), compact.len());
    assert_eq!(proto::Snapshot::from_json(&full).unwrap().catalog, page.catalog);
}

/// A big log is compacted: devices far behind reload the library, the rest pull as before, and
/// it reopens the same.
#[test]
fn server_log_compacts() {
    let store = MemStore::new();
    let mut s = ServerCore::open(Box::new(store.clone())).unwrap();
    s.set_compact_bytes(2000);
    let mut c = Catalog::new();
    c.set_id_space(1);
    let mut ids = Vec::new();
    while s.since(0, 1).unwrap() != Pull::Gone {
        let add = add_photo(&mut c);
        let Op::AddPhoto { photo } = &add else { panic!("{add:?}") };
        ids.push(photo.id);
        s.push(s.head(), &[add]).unwrap();
        assert!(ids.len() < 100, "never compacted");
    }
    let head = s.head();
    assert_eq!(s.since(head, 10).unwrap(), Pull::Ops(vec![]));
    s.push(head, &[Op::SetRating { id: ids[0], rating: 5 }]).unwrap();
    assert_eq!(s.since(head, 10).unwrap(), Pull::Ops(vec![(head + 1, Op::SetRating { id: ids[0], rating: 5 })]));
    drop(s);
    let s = ServerCore::open(Box::new(store)).unwrap();
    assert_eq!((s.head(), s.catalog().len(), s.catalog().photo(ids[0]).unwrap().rating), (head + 1, ids.len(), 5));
}

/// What a compaction leaves of the log is still served: a device one op behind keeps pulling
/// (before, every compaction made every other device reload), one far behind reloads, across a
/// restart too.
#[test]
fn compaction_keeps_the_newest_ops_for_devices_a_little_behind() {
    let store = MemStore::new();
    let mut s = ServerCore::open(Box::new(store.clone())).unwrap();
    s.set_compact_bytes(30_000);
    let mut c = Catalog::new();
    c.set_id_space(1);
    let mut ops = Vec::new();
    while s.since(0, 1).unwrap() != Pull::Gone {
        let add = add_photo(&mut c);
        ops.push(add.clone());
        s.push(s.head(), &[add]).unwrap();
        assert!(ops.len() < 100, "never compacted");
    }
    // the push that compacted is the newest op: a device that had everything before it pulls it
    let head = s.head();
    assert_eq!(head as usize, ops.len());
    for behind in 1..=2u64 {
        let want: Vec<_> = (head - behind + 1..=head).map(|seq| (seq, ops[seq as usize - 1].clone())).collect();
        assert_eq!(s.since(head - behind, 10).unwrap(), Pull::Ops(want), "{behind} behind");
    }
    assert_eq!(s.since(1, 10).unwrap(), Pull::Gone);
    let floor_known = (1..head).find(|&after| s.since(after, 1).unwrap() != Pull::Gone).unwrap();
    // restarting changes nothing: the kept ops are in the log, the rest in the snapshot
    drop(s);
    let mut s = ServerCore::open(Box::new(store.clone())).unwrap();
    assert_eq!((s.head(), s.since(floor_known - 1, 1).unwrap()), (head, Pull::Gone));
    let Pull::Ops(from_floor) = s.since(floor_known, usize::MAX).unwrap() else { panic!("floor moved") };
    assert_eq!(from_floor.len() as u64, head - floor_known);
    assert_eq!(from_floor.last().map(|(seq, _)| *seq), Some(head));
    // a device that is behind by more than what is kept reloads, and joins the same state
    let mut late = Replica::join(&s, 2);
    late.cursor = 0;
    late.sync(&mut s);
    assert_eq!(late.cursor, head);
    assert_eq!(shared(&late.cat), shared(s.catalog()));
    // and the next compactions go on the same way
    for _ in 0..40 {
        let add = add_photo(&mut c);
        s.push(s.head(), &[add]).unwrap();
    }
    let head = s.head();
    assert!(matches!(s.since(head - 1, 10).unwrap(), Pull::Ops(v) if v.len() == 1));
}

/// Pulling goes through the log's index and reads it in windows: whatever the cursor, limit and
/// window, the answer is what reading the whole log gives, and it survives a restart and a
/// compaction.
#[test]
fn pulls_through_the_index_match_reading_the_whole_log() {
    fn naive(store: &MemStore, after: u64, limit: usize, head: u64) -> Vec<(u64, Op)> {
        let log = String::from_utf8(store.get("catalog.log").unwrap_or_default()).unwrap();
        log.lines().filter_map(crate::journal::decode_record).filter(|(seq, _)| *seq > after && *seq <= head).take(limit).collect()
    }
    let store = MemStore::new();
    let mut s = ServerCore::open(Box::new(store.clone())).unwrap();
    let mut c = Catalog::new();
    c.set_id_space(1);
    let add = add_photo(&mut c);
    let Op::AddPhoto { photo } = &add else { panic!("{add:?}") };
    let id = photo.id;
    s.push(0, &[add]).unwrap();
    // a thousand-odd ops, pushed in batches of different sizes (the index counts records)
    let mut rating = 0u8;
    for batch in (1..=45usize).cycle().take(60) {
        let ops: Vec<_> = (0..batch)
            .map(|_| {
                rating = (rating + 1) % 6;
                Op::SetRating { id, rating }
            })
            .collect();
        s.push(s.head(), &ops).unwrap();
    }
    let check = |s: &mut ServerCore, floor: u64| {
        let head = s.head();
        for after in [floor, floor + 1, floor + 255, floor + 256, floor + 257, head / 2, head - 2, head - 1, head] {
            if after < floor || after > head {
                continue;
            }
            for (limit, window) in [(1, 64), (7, 300), (usize::MAX, 1), (usize::MAX, 1 << 20), (500, 4096)] {
                s.set_pull_window(window);
                assert_eq!(
                    s.since(after, limit).unwrap(),
                    Pull::Ops(naive(&store, after, limit, head)),
                    "after {after}, limit {limit}, window {window}"
                );
            }
        }
    };
    check(&mut s, 0);
    drop(s);
    let mut s = ServerCore::open(Box::new(store.clone())).unwrap();
    check(&mut s, 0);
    // compact, keeping the end: only the kept part is served, from the same index
    s.set_compact_bytes(store.get("catalog.log").unwrap().len() as u64 / 2);
    s.push(s.head(), &[Op::SetRating { id, rating: 1 }]).unwrap();
    let floor = (0..s.head()).find(|&after| s.since(after, 1).unwrap() != Pull::Gone).unwrap();
    assert!(floor > 300, "the log was not trimmed ({floor})");
    check(&mut s, floor);
    drop(s);
    let mut s = ServerCore::open(Box::new(store.clone())).unwrap();
    assert_eq!(s.since(floor - 1, 1).unwrap(), Pull::Gone);
    check(&mut s, floor);
}

/// Photos the server adds from the user's library folders: its own id space, their place on the
/// server synced (and moved), shown by folder.
#[test]
fn server_folder_photos_sync_and_filter() {
    let mut s = server();
    let space = (1 << 21) - 1;
    let id = s.alloc_photo_id(space);
    assert_eq!(id.0 >> ID_SPACE_SHIFT, u64::from(space));
    let mut p = Photo::new(id, Source::File { path: original_path("ab", "IMG_1.jpg") }, "IMG_1.jpg", "JPEG", 60, 40, "2026-01-01T00:00:00");
    p.server_path = Some("Photos/2024/Trip/IMG_1.jpg".into());
    assert_eq!(p.server_folder(), Some("Photos/2024/Trip"));
    let head = s.push(s.head(), &[Op::AddPhoto { photo: Box::new(p) }]).unwrap();
    assert_ne!(s.alloc_photo_id(space), id, "ids are never handed out twice");
    let mut a = Replica::join(&s, 1);
    assert_eq!(a.cursor, head);
    // the file moved on the server: every device follows
    let moved = Op::SetServerPath { id, path: Some("Photos/2025/IMG_1.jpg".into()) };
    assert_eq!(key_of(&moved).as_deref(), Some(&*format!("p{}.serverPath", id.0)));
    s.push(s.head(), &[moved]).unwrap();
    a.local(Op::SetRating { id, rating: 3 });
    a.sync(&mut s);
    let ap = a.cat.photo(id).unwrap();
    assert_eq!((ap.server_path.as_deref(), ap.rating), (Some("Photos/2025/IMG_1.jpg"), 3));
    assert_eq!(s.catalog().photo(id).unwrap().rating, 3);
    // folders, with what's in them or below
    let folders = query::server_folders(&a.cat);
    assert_eq!(folders.into_iter().collect::<Vec<_>>(), [("Photos".to_string(), 1), ("Photos/2025".to_string(), 1)]);
    let only = |dir: &str| Filter { server_folder: Some(dir.into()), ..Default::default() }.matches(ap, &a.cat);
    assert!(only("Photos") && only("Photos/2025/") && only(""));
    assert!(!only("Photos/2024") && !only("Photos/202") && !only("Phot"));
}

/// An album order set by hand on one device reaches the server and another device, which lists
/// the albums the same way.
#[test]
fn album_order_syncs() {
    let mut s = server();
    let mut a = Replica::join(&s, 1);
    let ids: Vec<AlbumId> = ["A", "B", "C"]
        .iter()
        .map(|n| {
            let id = a.cat.alloc_album_id();
            a.local(Op::AddAlbum { album: Album::new(id, *n) });
            id
        })
        .collect();
    a.sync(&mut s);
    let mut b = Replica::join(&s, 2);
    a.local(Op::Batch { ops: vec![Op::SetAlbumOrder { id: ids[2], order: Some(0) }, Op::SetAlbumOrder { id: ids[0], order: Some(1) }] });
    a.sync(&mut s);
    b.sync(&mut s);
    let names = |c: &Catalog| c.album_children(None).iter().map(|x| x.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(&a.cat), ["C", "A", "B"]);
    assert_eq!(names(&b.cat), ["C", "A", "B"]);
    assert_eq!(names(s.catalog()), ["C", "A", "B"]);
}

#[test]
fn concurrent_edits_merge() {
    let mut s = server();
    let mut a = Replica::join(&s, 1);
    let add = add_photo(&mut a.cat);
    a.local(add);
    let id = a.cat.photos().next().unwrap().id;
    let album = a.cat.alloc_album_id();
    a.local(Op::AddAlbum { album: Album::new(album, "Trip") });
    a.sync(&mut s);
    let mut b = Replica::join(&s, 2);
    let p2 = add_photo(&mut b.cat);
    b.local(p2.clone());
    let id2 = b.cat.photos().map(|p| p.id).find(|p| *p != id).unwrap();
    // exposure on one device, contrast on the other; each adds a photo to the album
    a.local(develop(&a.cat, id, |s| s.light.exposure = 1.0));
    b.local(develop(&b.cat, id, |s| s.light.contrast = 20.0));
    a.local(Op::SetAlbumPhotos { id: album, photos: vec![id] });
    b.local(Op::SetAlbumPhotos { id: album, photos: vec![id2] });
    a.sync(&mut s);
    b.sync(&mut s);
    a.sync(&mut s);
    for r in [&a, &b] {
        let d = &r.cat.photo(id).unwrap().develop;
        assert_eq!((d.light.exposure, d.light.contrast), (1.0, 20.0));
        let mut photos = r.cat.album(album).unwrap().photos.clone();
        photos.sort();
        assert_eq!(photos, vec![id, id2]);
        assert_eq!(shared(&r.cat), shared(s.catalog()));
    }
    // a removal beats an edit
    a.local(Op::SetRating { id: id2, rating: 5 });
    b.local(b.cat.delete_permanently_ops(id2));
    b.sync(&mut s);
    a.sync(&mut s);
    b.sync(&mut s);
    assert!(a.cat.photo(id2).is_none() && s.catalog().photo(id2).is_none());
    assert_eq!(shared(&a.cat), shared(&b.cat));
}

#[test]
fn hostile_snapshot_stack_does_not_panic() {
    let s = Stack { id: StackId(1), photos: vec![], collapsed: false };
    assert_eq!(s.top(), PhotoId(0));
}

/// What a step of the convergence test does.
#[derive(Clone, Debug)]
enum Step {
    Rate(usize, u8),
    Flag(usize, u8),
    Develop(usize, u8, i8),
    AlbumAdd(usize, usize),
    AlbumRemove(usize, usize),
    Keyword(usize, u8),
    AddPhoto,
    Delete(usize),
    SoftDelete(usize, bool),
    AddAlbum,
    RemoveAlbum(usize),
    RenameAlbum(usize, u8),
    Sync,
    PushLosingAck,
    Pull,
}

fn step() -> impl proptest::strategy::Strategy<Value = Step> {
    use proptest::prelude::*;
    let i = || 0usize..8;
    prop_oneof![
        (i(), 0u8..6).prop_map(|(p, r)| Step::Rate(p, r)),
        (i(), 0u8..3).prop_map(|(p, f)| Step::Flag(p, f)),
        (i(), 0u8..3, -3i8..4).prop_map(|(p, f, v)| Step::Develop(p, f, v)),
        (i(), i()).prop_map(|(a, p)| Step::AlbumAdd(a, p)),
        (i(), i()).prop_map(|(a, p)| Step::AlbumRemove(a, p)),
        (i(), 0u8..4).prop_map(|(p, k)| Step::Keyword(p, k)),
        Just(Step::AddPhoto),
        i().prop_map(Step::Delete),
        (i(), any::<bool>()).prop_map(|(p, d)| Step::SoftDelete(p, d)),
        Just(Step::AddAlbum),
        i().prop_map(Step::RemoveAlbum),
        (i(), 0u8..3).prop_map(|(a, n)| Step::RenameAlbum(a, n)),
        Just(Step::Sync),
        Just(Step::Sync),
        Just(Step::PushLosingAck),
        Just(Step::Pull),
    ]
}

impl Replica {
    fn nth_photo(&self, i: usize) -> Option<PhotoId> {
        let ids: Vec<PhotoId> = self.cat.photos.keys().copied().collect();
        (!ids.is_empty()).then(|| ids[i % ids.len()])
    }
    fn nth_album(&self, i: usize) -> Option<AlbumId> {
        let ids: Vec<AlbumId> = self.cat.albums.keys().copied().collect();
        (!ids.is_empty()).then(|| ids[i % ids.len()])
    }
    fn run(&mut self, step: &Step, s: &mut ServerCore) {
        match *step {
            Step::Rate(p, r) => {
                if let Some(id) = self.nth_photo(p) {
                    self.local(Op::SetRating { id, rating: r });
                }
            }
            Step::Flag(p, f) => {
                if let Some(id) = self.nth_photo(p) {
                    self.local(Op::SetFlag { id, flag: [Flag::None, Flag::Pick, Flag::Reject][f as usize] });
                }
            }
            Step::Develop(p, f, v) => {
                if let Some(id) = self.nth_photo(p) {
                    let op = develop(&self.cat, id, |s| match f {
                        0 => s.light.exposure = f64::from(v),
                        1 => s.light.contrast = f64::from(v) * 10.0,
                        _ => s.light.highlights = f64::from(v) * 10.0,
                    });
                    self.local(op);
                }
            }
            Step::AlbumAdd(a, p) | Step::AlbumRemove(a, p) => {
                if let (Some(album), Some(id)) = (self.nth_album(a), self.nth_photo(p)) {
                    let mut photos = self.cat.album(album).unwrap().photos.clone();
                    photos.retain(|x| *x != id);
                    if matches!(step, Step::AlbumAdd(..)) {
                        photos.push(id);
                    }
                    self.local(Op::SetAlbumPhotos { id: album, photos });
                }
            }
            Step::Keyword(p, k) => {
                if let Some(id) = self.nth_photo(p) {
                    let mut meta = self.cat.photo(id).unwrap().meta.clone();
                    let kw = format!("k{k}");
                    if !meta.keywords.contains(&kw) {
                        meta.keywords.push(kw);
                        self.local(Op::SetMeta { id, meta: Box::new(meta) });
                    }
                }
            }
            Step::AddPhoto => {
                let op = add_photo(&mut self.cat);
                self.local(op);
            }
            Step::Delete(p) => {
                if let Some(id) = self.nth_photo(p) {
                    let op = self.cat.delete_permanently_ops(id);
                    self.local(op);
                }
            }
            Step::SoftDelete(p, d) => {
                if let Some(id) = self.nth_photo(p) {
                    self.local(Op::SetDeleted { id, deleted: d });
                }
            }
            Step::AddAlbum => {
                let id = self.cat.alloc_album_id();
                self.local(Op::AddAlbum { album: Album::new(id, "new") });
            }
            Step::RemoveAlbum(a) => {
                if let Some(id) = self.nth_album(a) {
                    self.local(Op::RemoveAlbum { id });
                }
            }
            Step::RenameAlbum(a, n) => {
                if let Some(id) = self.nth_album(a) {
                    self.local(Op::RenameAlbum { id, name: format!("n{n}") });
                }
            }
            Step::Sync => self.sync(s),
            Step::PushLosingAck => self.push(s, true),
            Step::Pull => {
                self.pull(s);
                if self.dirty {
                    self.repair(s);
                }
            }
        }
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig { cases: 400, ..Default::default() })]

    /// Three devices doing anything in any interleaving end up with the server's library once
    /// they've all synced.
    #[test]
    fn devices_converge(steps in proptest::collection::vec((0usize..3, step()), 1..60)) {
        let mut s = server();
        let mut seed = Replica::join(&s, 1);
        for _ in 0..3 {
            let op = add_photo(&mut seed.cat);
            seed.local(op);
        }
        let album = seed.cat.alloc_album_id();
        seed.local(Op::AddAlbum { album: Album::new(album, "A") });
        seed.sync(&mut s);
        let mut devices: Vec<Replica> = (2..5).map(|space| Replica::join(&s, space)).collect();
        for (d, st) in &steps {
            devices[*d].run(st, &mut s);
        }
        for _ in 0..4 {
            for d in &mut devices {
                d.sync(&mut s);
            }
        }
        for d in &mut devices {
            d.pull(&mut s);
            proptest::prop_assert!(!d.dirty);
            proptest::prop_assert!(d.out.is_empty(), "pending: {:?}", d.out);
            proptest::prop_assert_eq!(shared(&d.cat), shared(s.catalog()));
        }
    }
}

#[test]
fn seeding_uploads_a_whole_library() {
    let mut c = Catalog::new();
    let ids: Vec<PhotoId> = (0..3)
        .map(|_| {
            let op = add_photo(&mut c);
            c.apply(op).unwrap();
            c.photos().last().unwrap().id
        })
        .collect();
    // the album's id comes first: seeding must still send its folder before it
    let album = c.alloc_album_id();
    let folder = c.alloc_album_id();
    let mut f = Album::new(folder, "Trips");
    f.folder = true;
    c.apply(Op::AddAlbum { album: f }).unwrap();
    c.apply(Op::AddAlbum { album: Album { parent: Some(folder), photos: vec![ids[0], ids[1]], ..Album::new(album, "Rome") } }).unwrap();
    c.apply(Op::AddStack { stack: Stack { id: StackId(1), photos: vec![ids[1], ids[2]], collapsed: true } }).unwrap();
    c.apply(Op::SetLabelName { label: ColorLabel::Red, name: Some("Print".into()) }).unwrap();
    let mut out = Outbox::default();
    out.seed(&c);
    let mut s = server();
    let (ops, _) = out.take_push(usize::MAX, &c);
    assert_eq!(s.push(0, &ops), Ok(ops.len() as u64));
    assert_eq!(shared(s.catalog()), shared(&c));
}

#[test]
fn a_lost_ack_does_not_undo_a_later_change() {
    let mut s = server();
    let mut a = Replica::join(&s, 1);
    let add = add_photo(&mut a.cat);
    a.local(add);
    a.sync(&mut s);
    let id = a.cat.photos().next().unwrap().id;
    a.local(develop(&a.cat, id, |s| s.light.exposure = 1.0));
    a.push(&mut s, true);
    // set back while the acknowledgement was lost: the server's copy of our first change
    // coming back must not win over the newer one
    a.local(develop(&a.cat, id, |s| s.light.exposure = 0.0));
    a.sync(&mut s);
    a.sync(&mut s);
    assert_eq!(a.cat.photo(id).unwrap().develop.light.exposure, 0.0);
    assert_eq!(s.catalog().photo(id).unwrap().develop.light.exposure, 0.0);
    assert!(a.out.is_empty());
}

#[test]
fn rebase_merges_with_the_server_value() {
    let mut s = server();
    let mut a = Replica::join(&s, 1);
    let add = add_photo(&mut a.cat);
    a.local(add);
    a.sync(&mut s);
    let id = a.cat.photos().next().unwrap().id;
    let mut b = Replica::join(&s, 2);
    b.local(develop(&b.cat, id, |s| s.light.contrast = 30.0));
    b.sync(&mut s);
    // A edits exposure, then reloads the server's state (a repair) before pulling B's change
    a.local(develop(&a.cat, id, |s| s.light.exposure = 1.0));
    a.repair(&s);
    let d = &a.cat.photo(id).unwrap().develop;
    assert_eq!((d.light.exposure, d.light.contrast), (1.0, 30.0), "both edits survive the reload");
    a.sync(&mut s);
    b.sync(&mut s);
    assert_eq!(shared(&a.cat), shared(&b.cat));
    assert_eq!(shared(&a.cat), shared(s.catalog()));
}

/// A photo waiting to go is its id (a whole library queued at once is not a copy of it): it goes as
/// the library has it when the push is taken, and its own echo settles it.
#[test]
fn a_queued_photo_goes_as_it_is_when_pushed() {
    let mut s = server();
    let mut a = Replica::join(&s, 1);
    let add = add_photo(&mut a.cat);
    let Op::AddPhoto { photo } = &add else { panic!() };
    let id = photo.id;
    a.local(add);
    a.local(Op::SetRating { id, rating: 3 });
    let file = serde_json::to_value(&a.out).unwrap();
    assert_eq!(file["entries"][0], json!([id.0, 1]), "{file}");
    let (ops, pushed) = a.out.take_push(usize::MAX, &a.cat);
    let Some(Op::AddPhoto { photo }) = ops.first() else { panic!("{ops:?}") };
    assert_eq!(photo.rating, 3, "the photo as it is now");
    // sent: it says so in the file too
    let file = serde_json::to_value(&a.out).unwrap();
    assert_eq!(file["entries"][0], json!([id.0, 1, false, true]), "{file}");
    assert_eq!(serde_json::from_value::<Outbox>(file).unwrap(), a.out);
    // the acknowledgement is lost: the photo and the rating coming back settle both
    assert!(s.push(a.cursor, &ops).is_ok());
    a.pull(&mut s);
    assert!(a.out.is_empty(), "{:?}", a.out);
    a.out.acked(&pushed);
    assert_eq!(shared(s.catalog()), shared(&a.cat));
}

/// A photo removed before its addition went: both go, the addition with the photo as it was.
#[test]
fn a_queued_photo_removed_before_it_went_goes_and_goes_away() {
    let mut s = server();
    let mut a = Replica::join(&s, 1);
    let add = add_photo(&mut a.cat);
    let Op::AddPhoto { photo } = &add else { panic!() };
    let id = photo.id;
    a.local(add.clone());
    a.local(Op::RemovePhoto { id });
    let (ops, _) = a.out.take_push(usize::MAX, &a.cat);
    assert!(matches!(ops.as_slice(), [Op::AddPhoto { .. }, Op::RemovePhoto { .. }]), "{ops:?}");
    a.sync(&mut s);
    assert!(a.out.is_empty() && !a.dirty, "{:?}", a.out);
    assert!(s.catalog().photo(id).is_none());
}

/// What every build until photos went by id wrote (each entry whole, an addition with its photo) still
/// reads, and is sent as it was.
#[test]
fn an_outbox_written_with_whole_photos_still_reads() {
    let mut c = Catalog::new();
    let add = add_photo(&mut c);
    c.apply(add.clone()).unwrap();
    let id = PhotoId(1);
    let rate = Op::SetRating { id, rating: 4 };
    let v = |op: &Op| serde_json::to_value(op).unwrap();
    let old = json!({"entries": [
        {"key": "p1.add", "base": v(&Op::RemovePhoto { id }), "latest": v(&add), "rev": 1, "sent": v(&add)},
        {"key": "p1.rating", "base": v(&Op::SetRating { id, rating: 0 }), "latest": v(&rate), "rev": 2},
    ], "rev": 2});
    let mut out: Outbox = serde_json::from_value(old).unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(out.changes().collect::<Vec<_>>(), vec![(Subject::Photo(id), "add"), (Subject::Photo(id), "rating")]);
    // written again (in the new form), it reads back the same
    let again: Outbox = serde_json::from_slice(&serde_json::to_vec(&out).unwrap()).unwrap();
    assert_eq!(again, out);
    let (ops, _) = out.clone().take_push(10, &c);
    assert_eq!(ops, vec![add.clone(), rate.clone()]);
    // the photo whose push was sent comes back: settled
    assert_eq!(out.merge_remote(&add), None);
    assert_eq!(out.take_push(10, &c).0, vec![rate]);
}

/// A removal pulled from the server drops the pending changes of the record it removes and of no other (photo 1's, not
/// photo 10's, whose keys sort right after them), and our own removal coming back settles it (HB-281).
#[test]
fn a_pulled_removal_drops_only_its_records_changes() {
    let mut c = Catalog::new();
    for _ in 0..10 {
        let op = add_photo(&mut c);
        c.apply(op).unwrap();
    }
    let album = c.alloc_album_id();
    c.apply(Op::AddAlbum { album: Album::new(album, "Trip") }).unwrap();
    let mut out = Outbox::default();
    out.seed(&c);
    let local = |c: &mut Catalog, out: &mut Outbox, op: Op| {
        let inv = c.apply(op.clone()).unwrap();
        out.record(&op, &inv, c);
    };
    for id in [1, 3, 10] {
        local(&mut c, &mut out, Op::SetRating { id: PhotoId(id), rating: 2 });
    }
    local(&mut c, &mut out, Op::RenameAlbum { id: album, name: "Rome".into() });
    local(&mut c, &mut out, Op::RemovePhoto { id: PhotoId(3) });
    let rm = Op::RemovePhoto { id: PhotoId(1) };
    assert_eq!(out.merge_remote(&rm), Some(rm));
    // ours coming back: its addition (kept whole for it), its rating and the removal are done
    assert_eq!(out.merge_remote(&Op::RemovePhoto { id: PhotoId(3) }), None);
    let rm = Op::RemoveAlbum { id: album };
    assert_eq!(out.merge_remote(&rm), Some(rm));
    let left: Vec<(Subject, &str)> = out.changes().collect();
    let mut want: Vec<(Subject, &str)> = [2, 4, 5, 6, 7, 8, 9, 10].map(|id| (Subject::Photo(PhotoId(id)), "add")).into();
    want.push((Subject::Photo(PhotoId(10)), "rating"));
    assert_eq!(left, want);
}

/// Removals pulled from the server find the pending changes of what they remove by key: 40,000 of them against 80,000
/// pending changes. A look at the whole queue for each was quadratic (1.7 s for half as many in a test build, four times
/// that here); by key it takes milliseconds (HB-281).
#[test]
fn pulled_removals_find_their_changes_by_key() {
    let n = 40_000;
    let mut c = Catalog::new();
    for _ in 0..n {
        let op = add_photo(&mut c);
        c.apply(op).unwrap();
    }
    let ids: Vec<PhotoId> = c.photos().map(|p| p.id).collect();
    let mut out = Outbox::default();
    out.seed(&c);
    for &id in &ids {
        let op = Op::SetRating { id, rating: 3 };
        let inv = c.apply(op.clone()).unwrap();
        out.record(&op, &inv, &c);
    }
    assert_eq!(out.len(), 2 * n);
    let t = std::time::Instant::now();
    for &id in &ids {
        let rm = Op::RemovePhoto { id };
        assert_eq!(out.merge_remote(&rm), Some(rm));
    }
    let secs = t.elapsed().as_secs_f64();
    assert!(out.is_empty(), "{} changes left", out.len());
    // (generous for a loaded machine)
    assert!(secs < 1.0, "{n} removals took {secs:.2} s");
}

/// Many changes taken out and moved last (the outbox squeezes its gaps out as it goes) keep their order.
#[test]
fn the_outbox_keeps_its_order_through_many_acknowledgements() {
    let mut c = Catalog::new();
    let ids: Vec<PhotoId> = (0..300)
        .map(|_| {
            let op = add_photo(&mut c);
            c.apply(op).unwrap();
            c.photos().last().unwrap().id
        })
        .collect();
    let mut out = Outbox::default();
    out.seed(&c);
    // a third rated while their additions wait: each rating after every addition
    for id in ids.iter().step_by(3) {
        let op = Op::SetRating { id: *id, rating: 2 };
        let inv = c.apply(op.clone()).unwrap();
        out.record(&op, &inv, &c);
    }
    let mut sent = Vec::new();
    while !out.is_empty() {
        let (ops, pushed) = out.take_push(37, &c);
        assert!(!ops.is_empty());
        out.acked(&pushed);
        sent.extend(ops);
        assert_eq!(out.changes().count(), out.len());
    }
    let adds: Vec<PhotoId> = sent.iter().filter_map(|op| if let Op::AddPhoto { photo } = op { Some(photo.id) } else { None }).collect();
    assert_eq!(adds, ids);
    assert_eq!(sent.len(), 400);
    assert!(sent[..300].iter().all(|op| matches!(op, Op::AddPhoto { .. })));
}

/// Where a photo's History stands is this device's (never synced): a reload or a merge brings it back with the
/// History, so a photo stepped back in its History is still the open copy after a reload (HB-236) and its History
/// still shows the step it is at. When the server's copy has other settings, that step no longer describes them and
/// History stands at its latest step.
#[test]
fn a_reload_keeps_where_history_stands() {
    let mut c = Catalog::default();
    let op = add_photo(&mut c);
    c.apply(op).unwrap();
    let id = c.photos().next().unwrap().id;
    let step = HistoryStep { label: "Exposure".into(), settings: c.photo(id).unwrap().develop.clone(), at: None, start: false };
    c.apply(Op::SetHistory { id, history: vec![step.clone(), step] }).unwrap();
    c.apply(Op::SetHistoryCursor { id, cursor: Some(0) }).unwrap();
    // the server's copy of the photo, under `as_id`
    let server = |as_id: PhotoId| {
        let mut p = portable(c.photo(id).unwrap());
        p.id = as_id;
        let mut page = Catalog::default();
        page.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
        page
    };

    let mut page = server(id);
    assert_eq!(page.photo(id).unwrap().history_cursor, None, "the server never has it");
    share_unchanged(&c, &mut page);
    assert!(Arc::ptr_eq(page.photo(id).unwrap(), c.photo(id).unwrap()), "the open copy");

    let mut page = server(id);
    page.apply(develop(&page, id, |s| s.light.exposure = 1.0)).unwrap();
    carry_local(&c, &mut page);
    let p = page.photo(id).unwrap();
    assert_eq!((p.history.len(), p.history_cursor), (2, None), "edited elsewhere: at the latest step");

    let new = PhotoId(id.0 + 1000);
    let mut merged = server(new);
    crate::merge::carry_local_mapped(&c, &mut merged, &std::collections::HashMap::from([(id, new)]));
    assert_eq!(merged.photo(new).unwrap().history_cursor, Some(0), "a merge keeps it too");
}

/// The raw a stand-in was developed from is on this device alone, which knows it again by its content (card #1105): the server and
/// the other devices are not told, so none of them passes over a raw it never had, and a server of an older format gets the photo. A
/// reload of the library and joining a server's keep it here. A photo converted as it was imported still tells what it was.
#[test]
fn the_raw_of_a_stand_in_is_this_device_s() {
    use crate::ConvertedFrom;
    let mut c = Catalog::default();
    let raw = Some(Box::new(ConvertedFrom { hash: "aa11".into(), size: 30, name: "DSC_1.NEF".into(), format: String::new() }));
    let (mut ids, mut out) = (Vec::new(), Outbox::default());
    for stand_in in [true, false] {
        let Op::AddPhoto { mut photo } = add_photo(&mut c) else { panic!("add_photo() adds a photo") };
        photo.source = Source::File { path: "/lib/Derived/0123456789abcdef/DSC_1.dng".into() };
        photo.converted_from = raw.clone();
        photo.stand_in_for = stand_in.then(|| Box::new("/Trip/DSC_1.NEF".to_string()));
        ids.push(photo.id);
        let add = Op::AddPhoto { photo };
        let inverse = c.apply(add.clone()).unwrap();
        out.record(&add, &inverse, &c);
    }
    let (id, converted) = (ids[0], ids[1]);
    assert_eq!((portable(c.photo(id).unwrap()).converted_from, portable(c.photo(converted).unwrap()).converted_from), (None, raw.clone()));
    let sent = |ops: &[Op]| ops.iter().filter_map(|op| if let Op::AddPhoto { photo } = op { Some(photo.id) } else { None }).collect::<Vec<_>>();
    assert_eq!(sent(&out.clone().take_push_for(10, &c, 27).0), [id], "a server that can't keep the note waits for the converted one alone");
    assert_eq!(sent(&out.take_push_for(10, &c, 28).0), [id, converted]);

    let server = |as_id: PhotoId| {
        let mut p = portable(c.photo(id).unwrap());
        p.id = as_id;
        let mut page = Catalog::default();
        page.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
        page
    };
    let kept = |c: &Catalog, id: PhotoId| c.photo(id).map(|p| (p.converted_from.clone(), p.stand_in_for.as_deref().cloned()));
    let here = kept(&c, id);
    let mut page = server(id);
    share_unchanged(&c, &mut page);
    assert_eq!(kept(&page, id), here, "nothing changed on the server");
    let mut page = server(id);
    page.apply(develop(&page, id, |s| s.light.exposure = 1.0)).unwrap();
    carry_local(&c, &mut page);
    assert_eq!(kept(&page, id), here, "edited elsewhere");
    let new = PhotoId(id.0 + 1000);
    let mut merged = server(new);
    crate::merge::carry_local_mapped(&c, &mut merged, &std::collections::HashMap::from([(id, new)]));
    assert_eq!(kept(&merged, new), here, "joined");
}

/// The queued moves to the latest rendering process go (HB-627); edits, a move to an older process and a photo's
/// addition stay, and so does a move that also changed something else.
#[test]
fn queued_process_moves_are_dropped_and_edits_kept() {
    use lightcraft_develop::ProcessVersion;
    let mut s = server();
    let mut a = Replica::join(&s, 1);
    let ids: Vec<PhotoId> = (0..5)
        .map(|_| {
            let add = add_photo(&mut a.cat);
            a.local(add);
            a.cat.photos().map(|p| p.id).max().unwrap()
        })
        .collect();
    for id in &ids {
        a.local(develop(&a.cat, *id, |d| d.process = ProcessVersion::V1));
    }
    a.sync(&mut s);
    assert!(a.out.is_empty());
    let latest = ProcessVersion::LATEST;
    a.local(develop(&a.cat, ids[0], |d| d.process = latest));
    a.local(develop(&a.cat, ids[1], |d| d.process = latest));
    a.local(develop(&a.cat, ids[2], |d| d.light.exposure = 1.0));
    a.local(develop(&a.cat, ids[3], |d| {
        d.process = latest;
        d.light.contrast = 10.0;
    }));
    let added = add_photo(&mut a.cat);
    a.local(added);
    assert_eq!(a.out.len(), 5);
    assert_eq!(a.out.drop_process_moves(latest), 2, "the two moves alone");
    assert_eq!(a.out.len(), 3);
    assert_eq!(a.out.drop_process_moves(latest), 0, "nothing left to drop");
    // what stays still reaches the server; the moved photos keep the latest process here
    a.sync(&mut s);
    assert!(a.out.is_empty());
    let there = |id: PhotoId| s.catalog().photo(id).unwrap().develop.clone();
    assert_eq!(there(ids[0]).process, ProcessVersion::V1, "the server keeps the process it had");
    assert_eq!(a.cat.photo(ids[0]).unwrap().develop.process, latest);
    assert_eq!(there(ids[2]).light.exposure, 1.0);
    assert_eq!((there(ids[3]).process, there(ids[3]).light.contrast), (latest, 10.0));
}

/// The queue's file as the engine keeps it ([`Outbox::read_file`]): a line appended for each save, the whole queue once
/// the lines outweigh it (`min`: at least this many bytes of lines). Says whether it was written whole.
fn save_queue(out: &mut Outbox, file: &mut Vec<u8>, first: &mut Option<u64>, min: u64) -> bool {
    if !out.unsaved() && first.is_some() {
        return false;
    }
    let line = first.and_then(|w| out.changed_line().filter(|l| file.len() as u64 - w + l.len() as u64 <= w.max(min)));
    let whole = line.is_none();
    match line {
        Some(l) => file.extend_from_slice(&l),
        None => {
            file.clear();
            out.write_whole(file).unwrap();
            *first = Some(file.len() as u64);
        }
    }
    out.saved();
    whole
}

/// Rate `id` here and queue the change.
fn rate(c: &mut Catalog, out: &mut Outbox, id: PhotoId, rating: u8) {
    let op = Op::SetRating { id, rating };
    let inv = c.apply(op.clone()).unwrap();
    out.record(&op, &inv, c);
}

/// Add a photo here and queue it.
fn add_queued(c: &mut Catalog, out: &mut Outbox) -> PhotoId {
    let id = c.alloc_photo_id();
    let op = Op::AddPhoto { photo: Box::new(Photo::new(id, Source::Demo { scene: 1 }, "a.jpg", "JPEG", 60, 40, "2026-01-01T00:00:00")) };
    let inv = c.apply(op.clone()).unwrap();
    out.record(&op, &inv, c);
    id
}

/// The queue's file read back is the queue after every save, through changes, photos added, pushes, acknowledgements,
/// merges, the squeezes that move its changes and restarts; most saves append a line instead of writing it whole
/// (HB-629).
#[test]
fn a_queue_file_reads_back_as_the_queue_after_every_save() {
    let mut c = Catalog::new();
    let mut out = Outbox::default();
    let mut ids: Vec<PhotoId> = (0..40).map(|_| add_queued(&mut c, &mut out)).collect();
    let (mut file, mut first) = (Vec::new(), None);
    let mut pushes: Vec<Pushed> = Vec::new();
    let (mut wholes, mut x) = (0, 7u64);
    for step in 0..3000 {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let r = (x >> 33) as usize;
        let id = ids[r % ids.len()];
        match r / 64 % 10 {
            0..=3 => rate(&mut c, &mut out, id, (r % 5) as u8),
            4 => ids.push(add_queued(&mut c, &mut out)),
            5 => pushes.push(out.take_push(1 + r % 6, &c).1),
            6 | 7 if !pushes.is_empty() => out.acked(&pushes.swap_remove(r % pushes.len())),
            8 => {
                out.merge_remote(&Op::SetRating { id, rating: 5 });
            }
            _ => {}
        }
        wholes += usize::from(save_queue(&mut out, &mut file, &mut first, 512));
        let (back, at) = Outbox::read_file(&file).unwrap();
        assert_eq!(back, out, "step {step}");
        assert_eq!(at, first, "step {step}");
        // a restart: the queue as the file has it, nothing on its way
        if step % 500 == 499 {
            out = back;
            pushes.clear();
        }
    }
    assert!(wholes < 3000 / 4, "{wholes} of 3000 saves wrote the queue whole");
}

/// A save cut short (a crash, a full disk) leaves its line unfinished: the queue reads back as the saves before it left
/// it, and the file is to be written whole before another line goes after it (HB-629).
#[test]
fn a_queue_file_cut_short_reads_as_the_saves_before_it() {
    let mut c = Catalog::new();
    let mut out = Outbox::default();
    let ids: Vec<PhotoId> = (0..5).map(|_| add_queued(&mut c, &mut out)).collect();
    let (mut file, mut first) = (Vec::new(), None);
    save_queue(&mut out, &mut file, &mut first, 512);
    rate(&mut c, &mut out, ids[0], 2);
    assert!(!save_queue(&mut out, &mut file, &mut first, 512), "a line appended");
    let before = out.clone();
    let len = file.len();
    // one save of two changes, one of them to a value already waiting (taken out and queued last)
    rate(&mut c, &mut out, ids[0], 3);
    rate(&mut c, &mut out, ids[1], 4);
    assert!(!save_queue(&mut out, &mut file, &mut first, 512));
    for cut in len + 1..file.len() {
        let (back, at) = Outbox::read_file(&file[..cut]).unwrap();
        assert_eq!(back, before, "cut at {cut} of {}", file.len());
        assert_eq!(at, None, "written whole before another line");
    }
    assert_eq!(Outbox::read_file(&file[..len]).unwrap(), (before, first));
    assert_eq!(Outbox::read_file(&file).unwrap(), (out.clone(), first));
    // a line that isn't one (damaged, or a later version's) is an error, not a queue that lacks changes
    let bad = [&file[..len], b"{\"rev\":9}\n", &file[len..]].concat();
    assert!(Outbox::read_file(&bad).is_err());
    // the queue whole, as builds before HB-629 wrote it, reads as it is, to be written whole
    assert_eq!(Outbox::read_file(&serde_json::to_vec(&out).unwrap()).unwrap(), (out, None));
}

/// Two photos and an album of both in their Custom Order (the second first), on the server and on two devices.
fn ordered_album() -> (ServerCore, Replica, Replica, [PhotoId; 2], AlbumId) {
    let mut s = server();
    let mut a = Replica::join(&s, 1);
    let mut ids = [PhotoId(0); 2];
    for id in &mut ids {
        let add = add_photo(&mut a.cat);
        let Op::AddPhoto { photo } = &add else { panic!("{add:?}") };
        *id = photo.id;
        a.local(add);
    }
    let album = a.cat.alloc_album_id();
    a.local(Op::AddAlbum { album: Album::new(album, "Trip") });
    a.local(Op::SetAlbumPhotos { id: album, photos: ids.to_vec() });
    a.local(Op::SetAlbumPhotoOrder { id: album, order: vec![ids[1], ids[0]] });
    a.sync(&mut s);
    let b = Replica::join(&s, 2);
    (s, a, b, ids, album)
}

/// An album's Custom Order reaches the other devices, and photos taken out of it on one device merge with a photo added
/// on another: taking a photo out also changes the order, so what undoes it is two ops.
#[test]
fn a_custom_order_syncs_and_its_albums_photos_still_merge() {
    let (mut s, mut a, mut b, [one, two], album) = ordered_album();
    assert_eq!(b.cat.album_photo_order(album), vec![two, one]);
    // both change the album's photos without seeing each other
    a.local(Op::SetAlbumPhotos { id: album, photos: vec![one] });
    let add = add_photo(&mut b.cat);
    let Op::AddPhoto { photo } = &add else { panic!("{add:?}") };
    let three = photo.id;
    b.local(add);
    b.local(Op::SetAlbumPhotos { id: album, photos: vec![one, two, three] });
    a.sync(&mut s);
    b.sync(&mut s);
    a.sync(&mut s);
    for (who, c) in [("a", &a.cat), ("b", &b.cat), ("the server", s.catalog())] {
        assert_eq!(c.album(album).unwrap().photos, vec![one, three], "{who}");
        assert_eq!(c.album_photo_order(album), vec![one, three], "{who}");
    }
    assert!(a.out.is_empty() && b.out.is_empty());
}

/// The same when a device reloads the library with the change still waiting: the server's value is found in what undoes
/// this device's, not lost to it.
#[test]
fn a_waiting_album_change_with_a_custom_order_survives_a_reload() {
    let (mut s, mut a, mut b, [one, two], album) = ordered_album();
    a.local(Op::SetAlbumPhotos { id: album, photos: vec![one] });
    let add = add_photo(&mut b.cat);
    let Op::AddPhoto { photo } = &add else { panic!("{add:?}") };
    let three = photo.id;
    b.local(add);
    b.local(Op::SetAlbumPhotos { id: album, photos: vec![one, two, three] });
    b.sync(&mut s);
    a.repair(&s);
    assert_eq!(a.cat.album(album).unwrap().photos, vec![one, three]);
    a.sync(&mut s);
    assert_eq!(s.catalog().album(album).unwrap().photos, vec![one, three]);
    assert!(a.out.is_empty());
}

/// A Custom Order set before another photo joins the album still goes after the album's photos: sent before them, the
/// server would leave out the ones it doesn't have there yet.
#[test]
fn a_custom_order_goes_after_the_photos_it_orders() {
    let mut s = server();
    let mut a = Replica::join(&s, 1);
    let ids: Vec<PhotoId> = (0..3)
        .map(|_| {
            let add = add_photo(&mut a.cat);
            let Op::AddPhoto { photo } = &add else { panic!("{add:?}") };
            let id = photo.id;
            a.local(add);
            id
        })
        .collect();
    let album = a.cat.alloc_album_id();
    a.local(Op::AddAlbum { album: Album::new(album, "Trip") });
    a.sync(&mut s);
    a.local(Op::SetAlbumPhotos { id: album, photos: ids[..2].to_vec() });
    a.local(Op::SetAlbumPhotoOrder { id: album, order: vec![ids[1], ids[0]] });
    a.local(Op::SetAlbumPhotos { id: album, photos: ids.clone() });
    a.sync(&mut s);
    assert_eq!(s.catalog().album_photo_order(album), vec![ids[1], ids[0], ids[2]]);
    assert_eq!(shared(&a.cat), shared(s.catalog()));
}

/// The as-shot white balance and the scale it is on are one value: set alone after both were, it still takes the scale
/// along, and a change of it elsewhere keeps the scale set here.
#[test]
fn the_white_balance_scale_goes_with_a_later_white_balance() {
    let mut s = server();
    let mut a = Replica::join(&s, 1);
    let add = add_photo(&mut a.cat);
    let Op::AddPhoto { photo } = &add else { panic!("{add:?}") };
    let id = photo.id;
    a.local(add);
    a.sync(&mut s);
    let mut b = Replica::join(&s, 2);
    a.local(Op::SetSourceWb { id, wb: Some((1.0, 1.0)), relative: Some(true) });
    a.local(Op::SetAsShotWb { id, wb: Some((2.0, 1.0)) });
    b.local(Op::SetAsShotWb { id, wb: Some((3.0, 1.0)) });
    a.sync(&mut s);
    b.sync(&mut s);
    a.sync(&mut s);
    for (who, c) in [("a", &a.cat), ("b", &b.cat), ("the server", s.catalog())] {
        let p = c.photo(id).unwrap();
        assert_eq!((p.as_shot_wb, p.source_relative_wb), (Some((3.0, 1.0)), Some(true)), "{who}");
    }
}

/// A server of an older format would refuse a push for one op it doesn't know: that change waits, the others go, and it
/// goes once the server is updated.
#[test]
fn a_change_an_older_server_cannot_read_waits_for_its_update() {
    let mut c = Catalog::new();
    let add = add_photo(&mut c);
    c.apply(add).unwrap();
    let id = PhotoId(1);
    let mut out = Outbox::default();
    for op in [Op::SetDngOrigin { id, origin: Some(Box::new(("raw".into(), "dng".into()))) }, Op::SetRating { id, rating: 4 }] {
        let inv = c.apply(op.clone()).unwrap();
        out.record(&op, &inv, &c);
    }
    assert!(out.has_for(24, Some(&c)) && out.has_for(28, Some(&c)));
    let (ops, pushed) = out.take_push_for(10, &c, 24);
    assert_eq!(ops, vec![Op::SetRating { id, rating: 4 }]);
    out.acked(&pushed);
    assert_eq!((out.len(), out.has_for(24, Some(&c)), out.has_for(28, Some(&c))), (1, false, true));
    let (ops, pushed) = out.take_push_for(10, &c, 28);
    assert!(matches!(ops.as_slice(), [Op::SetDngOrigin { .. }]));
    out.acked(&pushed);
    assert!(out.is_empty());
}

/// A server of an older format drops a field it doesn't know without a word, or refuses the push for a value it doesn't
/// know: a change with either waits, and the rest go.
#[test]
fn a_field_an_older_server_would_lose_waits_for_its_update() {
    use lightcraft_develop::{EmbeddedLens, EmbeddedVignette, ExposureLayer, GrainStyle, LensSource, VignettePolynomial};
    let mut c = Catalog::new();
    let add = add_photo(&mut c);
    c.apply(add).unwrap();
    let (id, album) = (PhotoId(1), c.alloc_album_id());
    let Op::AddPhoto { photo: mut converted } = add_photo(&mut c) else { panic!() };
    converted.converted_from = Some(Box::new(ConvertedFrom { hash: "ab".into(), size: 9, ..Default::default() }));
    let faded = |fade: f64| {
        let mut s = DevelopSettings::default();
        s.profile.fade = fade;
        s
    };
    let mut meta = c.photo(id).unwrap().meta.clone();
    meta.edit_details(|d| d.film_camera = "Olympus OM-1".into());
    let shading = EmbeddedVignette { k: VignettePolynomial::Attenuation { attenuation: [-0.3, 0.0, 0.0] }, center: Default::default(), radius: 1.0 };
    let lens = |l: EmbeddedLens| Op::SetEmbeddedLens { id, lens: Some(Box::new(l)) };
    let rank = crate::Analysis { rank: Some(1), ..Default::default() };
    let missing = crate::Filter { missing: Some("title".into()), ..Default::default() };
    let mut smart = Album::new(album, "No title");
    smart.smart = Some(Box::new(missing));
    let newer = [
        develop(&c, id, |s| s.channel_mixer.red.blue = 50.0),
        develop(&c, id, |s| s.film_negative.enabled = true),
        develop(&c, id, |s| s.optics.ai_defringe = 20.0),
        Op::SetMeta { id, meta: Box::new(meta) },
        Op::SetAnalysis { id, analysis: Some(rank) },
        lens(EmbeddedLens { vignette: Some(shading), ..Default::default() }),
        lens(EmbeddedLens { source: LensSource::Chosen, ..Default::default() }),
        Op::AddAlbum { album: smart },
        // (settings that came without a format of their own)
        develop(&c, id, |s| s.grain.style = GrainStyle::Realistic),
        develop(&c, id, |s| s.border.style = "mat".into()),
        develop(&c, id, |s| s.deblur.push(Default::default())),
        develop(&c, id, |s| s.profile.fade = 30.0),
        develop(&c, id, |s| s.masks.push(radial(50.0, None))),
        develop(&c, id, |s| s.masks.push(radial(100.0, Some(Default::default())))),
        develop(&c, id, |s| s.exposure_layers.push(ExposureLayer { edits: Some(Box::new(faded(30.0))), ..ExposureLayer::new(2) })),
        Op::SetVersions { id, versions: vec![version(faded(30.0))] },
        Op::AddPhoto { photo: converted },
    ];
    for op in newer {
        let mut c = c.clone();
        let mut out = Outbox::default();
        for op in [op.clone(), Op::SetRating { id, rating: 4 }] {
            let inv = c.apply(op.clone()).unwrap();
            out.record(&op, &inv, &c);
        }
        assert!(out.has_for(25, Some(&c)), "{op:?}");
        assert_eq!(out.take_push_for(10, &c, 25).0, vec![Op::SetRating { id, rating: 4 }], "{op:?}");
        assert_eq!(out.take_push_for(10, &c, 28).0.len(), 2, "{op:?}");
    }
    // what an older server keeps goes as before
    let mut out = Outbox::default();
    let op = develop(&c, id, |s| s.light.exposure = 1.0);
    let inv = c.apply(op.clone()).unwrap();
    out.record(&op, &inv, &c);
    assert_eq!(out.take_push_for(10, &c, 25).0.len(), 1);
}

/// A gradient map (format 29) waits for a server of format 28, on the photo, in a version, in a layer's own edits and on a
/// photo to add, and the rest go; and a device of format 28 can't take one out, though it may change what loses none.
#[test]
fn a_gradient_map_waits_for_a_server_of_its_format_and_no_older_device_drops_it() {
    use lightcraft_develop::ExposureLayer;
    let mut c = Catalog::new();
    let add = add_photo(&mut c);
    c.apply(add).unwrap();
    let id = PhotoId(1);
    let mut mapped = DevelopSettings::default();
    mapped.gradient_map.enabled = true;
    let Op::AddPhoto { photo: mut added } = add_photo(&mut c) else { panic!() };
    added.develop = Arc::new(mapped.clone());
    for op in [
        develop(&c, id, |s| s.gradient_map.enabled = true),
        develop(&c, id, |s| s.exposure_layers.push(ExposureLayer { edits: Some(Box::new(mapped.clone())), ..ExposureLayer::new(2) })),
        Op::SetVersions { id, versions: vec![version(mapped.clone())] },
        Op::AddPhoto { photo: added },
    ] {
        let mut c = c.clone();
        let mut out = queued(&mut c, [op.clone(), Op::SetRating { id, rating: 4 }]);
        for older in [25, 28] {
            assert_eq!(out.clone().take_push_for(10, &c, older).0, vec![Op::SetRating { id, rating: 4 }], "{older}: {op:?}");
        }
        assert_eq!(out.take_push_for(10, &c, 29).0.len(), 2, "{op:?}");
    }
    // (a photo whose gradient map is off and as it was made is every other photo)
    let plain = develop(&c, id, |s| s.light.exposure = 1.0);
    let mut out = queued(&mut c, [plain]);
    assert_eq!(out.take_push_for(10, &c, 28).0.len(), 1);

    let mut s = server();
    let photo = Op::AddPhoto { photo: Box::new((**c.photo(id).unwrap()).clone()) };
    s.push(0, &[photo, develop(&c, id, |s| s.gradient_map.enabled = true)]).unwrap();
    let edit = [develop(&c, id, |s| s.light.contrast = 20.0)];
    assert!(s.loses_newer(28, &edit) && !s.loses_newer(29, &edit));
    assert!(!s.loses_newer(28, &[Op::SetRating { id, rating: 4 }]));
    s.push(s.head(), &[Op::SetVersions { id, versions: vec![version(mapped)] }]).unwrap();
    assert!(s.loses_newer(28, &[Op::SetVersions { id, versions: vec![] }]));
}

/// A mask of one ellipse, with its Roundness and how it follows the photo's depth.
fn radial(roundness: f64, depth: Option<lightcraft_develop::DepthFollow>) -> lightcraft_develop::Mask {
    use lightcraft_develop::{Mask, MaskComponent, MaskShape};
    let shape = MaskShape::Radial { center: Default::default(), rx: 0.2, ry: 0.1, angle: 0.0, feather: 50.0, invert: false, roundness };
    Mask { components: vec![MaskComponent { name: None, op: Default::default(), invert: false, shape, depth }], ..Default::default() }
}

fn version(settings: DevelopSettings) -> Version {
    Version { name: "Mine".into(), created: "2026-01-01T00:00:00".into(), settings: Arc::new(settings), auto: false }
}

/// The queue of `ops` made one after the other on `c`.
fn queued(c: &mut Catalog, ops: impl IntoIterator<Item = Op>) -> Outbox {
    let mut out = Outbox::default();
    for op in ops {
        let inv = c.apply(op.clone()).unwrap();
        out.record(&op, &inv, c);
    }
    out
}

/// A photo that waits holds back what is about it (its edits, the album and stack it is in and what is about those), a
/// folder that waits the albums put in it, and nothing else: one photo an older server can't keep must not stop the rest.
#[test]
fn a_photo_that_waits_holds_back_only_what_is_about_it() {
    let mut c = Catalog::new();
    for _ in 0..2 {
        let add = add_photo(&mut c);
        c.apply(add).unwrap();
    }
    let (old, other, new) = (PhotoId(1), PhotoId(2), PhotoId(3));
    let (with, without) = (c.alloc_album_id(), c.alloc_album_id());
    let (folder, inside) = (c.alloc_album_id(), c.alloc_album_id());
    let stack = c.alloc_stack_id();
    let add = add_photo(&mut c);
    let mut out = queued(
        &mut c,
        [
            add,
            Op::SetRating { id: new, rating: 2 },
            Op::AddAlbum { album: Album { folder: true, ..Album::new(folder, "Folder") } },
            Op::AddAlbum { album: Album::new(with, "With") },
            Op::SetAlbumPhotos { id: with, photos: vec![old, new] },
            Op::AddAlbum { album: Album::new(without, "Without") },
            Op::SetAlbumPhotos { id: without, photos: vec![old] },
            Op::AddAlbum { album: Album { parent: Some(folder), ..Album::new(inside, "Inside") } },
            Op::MoveAlbum { id: without, parent: Some(folder) },
            Op::AddStack { stack: Stack { id: stack, photos: vec![other, new], collapsed: true } },
            Op::SetRating { id: old, rating: 5 },
        ],
    );
    let film = develop(&c, new, |s| s.film_negative.enabled = true);
    let inv = c.apply(film.clone()).unwrap();
    out.record(&film, &inv, &c);
    // (the server refuses the folder: the first change that can go, as the photo before it waits)
    let (ops, pushed) = out.take_push_for(1, &c, 25);
    assert!(matches!(&ops[..], [Op::AddAlbum { album }] if album.id == folder), "{ops:?}");
    out.refuse(&pushed);

    let keys = |ops: &[Op]| ops.iter().filter_map(key_of).collect::<Vec<_>>();
    let (ops, pushed) = out.take_push_for(100, &c, 25);
    let sent = keys(&ops);
    assert!(sent.contains(&key_of(&Op::SetRating { id: old, rating: 5 }).unwrap()), "{sent:?}");
    assert!(sent.contains(&key_of(&Op::SetAlbumPhotos { id: without, photos: vec![] }).unwrap()), "{sent:?}");
    assert!(ops.iter().all(|op| !serde_json::to_string(op).unwrap().contains(&format!(":[{},{}]", old.0, new.0))), "{ops:?}");
    assert!(!ops.iter().any(|op| matches!(op, Op::AddPhoto { .. } | Op::AddStack { .. })), "{ops:?}");
    for key in [format!("a{}.add", folder.0), format!("a{}.add", inside.0), format!("a{}.parent", without.0)] {
        assert!(!sent.contains(&key), "{key} in {sent:?}");
    }
    // a server takes what was sent, and later the rest
    let mut s = server();
    let first: Vec<Op> = (1..3).map(|n| Op::AddPhoto { photo: Box::new((**c.photo(PhotoId(n)).unwrap()).clone()) }).collect();
    s.push(0, &first).unwrap();
    s.push(s.head(), &ops).unwrap();
    out.acked(&pushed);
    out.try_refused();
    let (ops, pushed) = out.take_push_for(100, &c, 28);
    s.push(s.head(), &ops).unwrap();
    out.acked(&pushed);
    assert!(out.is_empty());
    assert_eq!(s.catalog().album(with).unwrap().photos, vec![old, new]);
    for id in [inside, without] {
        assert_eq!(s.catalog().album(id).unwrap().parent, Some(folder));
    }
    assert_eq!(s.catalog().photo(new).unwrap().develop, c.photo(new).unwrap().develop);
}

/// A change the server refused stays in the queue and out of the pushes, until it changes or is tried again.
#[test]
fn a_refused_change_waits_and_is_never_dropped() {
    let mut c = Catalog::new();
    let add = add_photo(&mut c);
    c.apply(add).unwrap();
    let id = PhotoId(1);
    let mut out = queued(&mut c, [Op::SetRating { id, rating: 4 }, Op::SetFlag { id, flag: Flag::Pick }]);
    let (ops, pushed) = out.take_push_for(1, &c, 28);
    assert_eq!(ops, vec![Op::SetRating { id, rating: 4 }]);
    out.refuse(&pushed);
    assert_eq!((out.len(), out.refused()), (2, 1));
    let (ops, pushed) = out.take_push_for(10, &c, 28);
    assert_eq!(ops, vec![Op::SetFlag { id, flag: Flag::Pick }]);
    out.acked(&pushed);
    assert_eq!((out.len(), out.has_for(28, Some(&c))), (1, false));
    // changed again, it is another change
    let op = Op::SetRating { id, rating: 5 };
    let inv = c.apply(op.clone()).unwrap();
    out.record(&op, &inv, &c);
    assert_eq!(out.refused(), 0);
    let (ops, pushed) = out.take_push_for(10, &c, 28);
    assert_eq!(ops, vec![op.clone()]);
    out.refuse(&pushed);
    assert!(!out.has_for(28, Some(&c)));
    out.try_refused();
    assert_eq!(out.take_push_for(10, &c, 28).0, vec![op]);
}

/// Edits an older server dropped without a word are queued again where it has the photo without them, and nowhere else;
/// one still waiting has what the server kept as what it replaced, so another device's edit is merged with it.
#[test]
fn edits_an_older_server_dropped_are_queued_again() {
    let mut c = Catalog::new();
    for _ in 0..4 {
        let add = add_photo(&mut c);
        c.apply(add).unwrap();
    }
    let (sent, waiting, changed, plain) = (PhotoId(1), PhotoId(2), PhotoId(3), PhotoId(4));
    let new = |s: &mut DevelopSettings| {
        s.light.contrast = 10.0;
        s.border.style = "mat".into();
        s.deblur.push(Default::default());
        s.profile.fade = 30.0;
        s.masks.push(radial(50.0, Some(Default::default())));
    };
    // (what the server has: the same without them)
    let kept = |s: &mut DevelopSettings| {
        s.light.contrast = 10.0;
        s.masks.push(radial(100.0, None));
    };
    let mut there = c.clone();
    for id in [sent, waiting, changed] {
        there.apply(develop(&c, id, kept)).unwrap();
        c.apply(develop(&c, id, new)).unwrap();
    }
    let mut with = DevelopSettings::default();
    with.profile.fade = 30.0;
    c.apply(Op::SetVersions { id: sent, versions: vec![version(with)] }).unwrap();
    there.apply(Op::SetVersions { id: sent, versions: vec![version(DevelopSettings::default())] }).unwrap();
    for c in [&mut c, &mut there] {
        c.apply(develop(c, plain, |s| s.light.contrast = -5.0)).unwrap();
    }
    // another device edited one since, and moved the exposure of the one with a change waiting here
    there.apply(develop(&there, changed, |s| s.light.contrast = 40.0)).unwrap();
    let mut out = queued(&mut c, []);
    let op = develop(&c, waiting, |s| s.light.contrast = 20.0);
    let inv = c.apply(op.clone()).unwrap();
    out.record(&op, &inv, &c);

    assert!(may_have_dropped(&c) && !may_have_dropped(&there));
    let mut blind = out.clone();
    assert_eq!(out.send_dropped(&c, Some(&there)), 3, "the edit and the version of one, the change waiting of the other");
    assert_eq!(out.len(), 3);
    assert_eq!((out.send_dropped(&c, Some(&there)), out.len()), (0, 3), "once");
    there.apply(develop(&there, waiting, |s| s.light.exposure = 1.0)).unwrap();
    out.rebase(&c, &mut there);
    for id in [sent, waiting] {
        let (d, ours) = (&there.photo(id).unwrap().develop, &c.photo(id).unwrap().develop);
        assert_eq!((&d.border, &d.deblur, d.profile.fade, &d.masks), (&ours.border, &ours.deblur, 30.0, &ours.masks), "{id:?}");
        assert_eq!(d.light.contrast, ours.light.contrast);
    }
    assert_eq!(there.photo(waiting).unwrap().develop.light.exposure, 1.0, "the other device's edit is kept");
    assert_eq!(there.photo(sent).unwrap().versions, c.photo(sent).unwrap().versions);
    assert_eq!(there.photo(changed).unwrap().develop.light.contrast, 40.0, "never over what another device changed");
    assert!(there.photo(changed).unwrap().develop.border.is_default());

    // while the server is still old, what it has isn't known: every such edit is queued and waits for its update
    blind.send_dropped(&c, None);
    assert_eq!(blind.len(), 4);
    assert!(!blind.has_for(25, Some(&c)) && blind.has_for(28, Some(&c)));
}

/// Which lens database last looked a photo up, and the profile its sidecar on this disk was read with, are this device's:
/// neither goes to the server, and a reload keeps them.
#[test]
fn lens_lookups_and_sidecar_profiles_stay_on_the_device() {
    let mut s = server();
    let mut a = Replica::join(&s, 1);
    let add = add_photo(&mut a.cat);
    let Op::AddPhoto { photo } = &add else { panic!("{add:?}") };
    let id = photo.id;
    a.local(add);
    a.local(Op::SetLensChecked { id, checked: "1:db".into() });
    a.local(Op::SetSidecarReadProfile { id, profile: Some("lc.color".into()) });
    assert_eq!(a.out.len(), 1, "only the photo");
    a.sync(&mut s);
    let p = s.catalog().photo(id).unwrap();
    assert!(p.lens_checked.is_empty() && p.sidecar_read_profile.is_none());
    a.repair(&s);
    let p = a.cat.photo(id).unwrap();
    assert_eq!((p.lens_checked.as_str(), p.sidecar_read_profile.as_deref().map(String::as_str)), ("1:db", Some("lc.color")));
}
