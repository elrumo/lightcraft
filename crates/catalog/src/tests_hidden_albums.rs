//! Hidden albums and albums left out of All Photos: a hidden album's or folder's photos leave every view but
//! Hidden (All Hidden lists them with the photos hidden one by one), a left-out album's photos leave All Photos
//! only, folders pass both down to what is in them, unhiding puts everything back, and both sync and undo.

use super::tests::photo;
use super::*;

fn ids(c: &Catalog, f: &Filter) -> Vec<PhotoId> {
    let mut v = c.query(f, &Sort::default());
    v.sort();
    v
}

fn album(c: &mut Catalog, name: &str, parent: Option<AlbumId>, photos: &[PhotoId]) -> AlbumId {
    let id = c.alloc_album_id();
    c.apply(Op::AddAlbum { album: Album { parent, photos: photos.to_vec(), ..Album::new(id, name) } }).unwrap();
    id
}

fn folder(c: &mut Catalog, name: &str, parent: Option<AlbumId>) -> AlbumId {
    let id = c.alloc_album_id();
    c.apply(Op::AddAlbum { album: Album { parent, folder: true, ..Album::new(id, name) } }).unwrap();
    id
}

fn all_photos() -> Filter {
    Filter { all_photos: true, ..Default::default() }
}

fn all_hidden() -> Filter {
    Filter { hidden: HiddenMode::Only, ..Default::default() }
}

#[test]
fn a_hidden_album_s_photos_are_in_all_hidden_and_nowhere_else() {
    let mut c = Catalog::new();
    let a = photo(&mut c, "a.jpg", "2026-04-01T10:00:00");
    let b = photo(&mut c, "b.jpg", "2026-04-02T10:00:00");
    let one = photo(&mut c, "one.jpg", "2026-04-03T10:00:00");
    let rest = photo(&mut c, "rest.jpg", "2026-04-04T10:00:00");
    let trip = album(&mut c, "Trip", None, &[a, b]);
    // `b` is also in an album that is not hidden: the hidden one wins
    let other = album(&mut c, "Other", None, &[b, rest]);
    c.apply(Op::SetHidden { id: one, hidden: true }).unwrap();
    let undo = c.apply(Op::SetAlbumHidden { id: trip, hidden: true }).unwrap();

    assert!(c.album(trip).unwrap().hidden && c.album_in_hidden(trip) && !c.album_in_hidden(other));
    assert_eq!(ids(&c, &all_photos()), [rest], "All Photos");
    assert_eq!(ids(&c, &Filter::default()), [rest], "any view while Hidden is locked");
    assert_eq!(ids(&c, &all_hidden()), [a, b, one], "All Hidden: hidden one by one and by their album");
    assert_eq!(ids(&c, &Filter { album: Some(other), ..Default::default() }), [rest], "out of the album that is not hidden too");
    assert_eq!((c.album_count(other), c.album_count(trip)), (1, 2), "an album under Hidden counts what it shows when opened");
    assert_eq!(ids(&c, &Filter { album: Some(trip), hidden: HiddenMode::Include, ..Default::default() }), [a, b], "opened from Hidden");
    assert!(c.is_hidden(c.photo(a).unwrap()) && !c.photo(a).unwrap().hidden, "the photo's own flag is untouched");
    assert_eq!(c.date_groups().iter().map(|g| g.count).sum::<usize>(), 1, "tallies leave them out");
    assert_eq!(c.keywords().len(), 0);

    // unhiding puts everything back, the photo hidden on its own stays hidden
    c.apply(undo).unwrap();
    assert!(!c.album(trip).unwrap().hidden && !c.album_in_hidden(trip));
    assert_eq!(ids(&c, &all_photos()), [a, b, rest]);
    assert_eq!(ids(&c, &all_hidden()), [one]);
    assert_eq!(c.album_count(other), 2);
}

#[test]
fn a_hidden_folder_hides_everything_inside_it_and_keeps_its_place() {
    let mut c = Catalog::new();
    let a = photo(&mut c, "a.jpg", "2026-04-01T10:00:00");
    let b = photo(&mut c, "b.jpg", "2026-04-02T10:00:00");
    let rest = photo(&mut c, "rest.jpg", "2026-04-03T10:00:00");
    let trips = folder(&mut c, "Trips", None);
    let y2026 = folder(&mut c, "2026", Some(trips));
    let italy = album(&mut c, "Italy", Some(y2026), &[a]);
    let spain = album(&mut c, "Spain", Some(trips), &[b]);
    c.apply(Op::SetAlbumHidden { id: y2026, hidden: true }).unwrap();

    // the folder and what is in it are under Hidden; the folder above it is not, and is where it was
    assert!(c.album_in_hidden(y2026) && c.album_in_hidden(italy) && !c.album_in_hidden(trips) && !c.album_in_hidden(spain));
    assert_eq!(c.album(y2026).unwrap().parent, Some(trips), "it keeps its place in the tree");
    assert_eq!(ids(&c, &all_photos()), [b, rest]);
    assert_eq!(ids(&c, &all_hidden()), [a]);

    // hiding the folder above it too: everything; unhiding the top leaves the inner one hidden
    c.apply(Op::SetAlbumHidden { id: trips, hidden: true }).unwrap();
    assert_eq!(ids(&c, &all_photos()), [rest]);
    assert_eq!(ids(&c, &all_hidden()), [a, b]);
    c.apply(Op::SetAlbumHidden { id: trips, hidden: false }).unwrap();
    assert_eq!(ids(&c, &all_hidden()), [a]);

    // an album moved out of the hidden folder comes back; added to it, it goes
    c.apply(Op::MoveAlbum { id: italy, parent: None }).unwrap();
    assert_eq!(ids(&c, &all_hidden()), Vec::<PhotoId>::new());
    c.apply(Op::MoveAlbum { id: italy, parent: Some(y2026) }).unwrap();
    c.apply(Op::SetAlbumPhotos { id: italy, photos: vec![a, rest] }).unwrap();
    assert_eq!(ids(&c, &all_hidden()), [a, rest], "a photo added to a hidden album is hidden");
    assert_eq!(ids(&c, &all_photos()), [b]);
}

#[test]
fn a_left_out_album_s_photos_leave_all_photos_only() {
    let mut c = Catalog::new();
    let a = photo(&mut c, "a.jpg", "2026-04-01T10:00:00");
    let b = photo(&mut c, "b.jpg", "2026-04-02T10:00:00");
    let rest = photo(&mut c, "rest.jpg", "2026-04-03T10:00:00");
    let screenshots = folder(&mut c, "Screenshots", None);
    let receipts = album(&mut c, "Receipts", Some(screenshots), &[a]);
    // `b` is in a left-out album and in one that is not: left out wins
    let taxes = album(&mut c, "Taxes", None, &[b]);
    let scans = album(&mut c, "Scans", None, &[b]);
    c.apply(Op::SetAlbumLeftOut { id: screenshots, left_out: true }).unwrap();
    let undo = c.apply(Op::SetAlbumLeftOut { id: scans, left_out: true }).unwrap();

    assert_eq!(ids(&c, &all_photos()), [rest], "All Photos");
    assert_eq!(ids(&c, &Filter::default()), [a, b, rest], "every other view still has them");
    assert_eq!(ids(&c, &Filter { album: Some(receipts), ..Default::default() }), [a]);
    assert_eq!(ids(&c, &Filter { album: Some(taxes), ..Default::default() }), [b]);
    assert_eq!((c.album_count(receipts), c.album_count(taxes)), (1, 1));
    assert!(!c.album_in_hidden(receipts), "left out is not hidden");
    assert_eq!(ids(&c, &all_hidden()), Vec::<PhotoId>::new());
    assert_eq!(c.date_groups().iter().map(|g| g.count).sum::<usize>(), 3, "tallies still count them");

    c.apply(undo).unwrap();
    assert_eq!(ids(&c, &all_photos()), [b, rest]);
    c.apply(Op::SetAlbumLeftOut { id: screenshots, left_out: false }).unwrap();
    assert_eq!(ids(&c, &all_photos()), [a, b, rest]);
}

#[test]
fn a_filter_from_outside_can_t_ask_for_all_photos() {
    let f: Filter = serde_json::from_value(serde_json::json!({"allPhotos": true})).unwrap();
    assert!(!f.all_photos);
    assert!(serde_json::to_value(all_photos()).unwrap().get("allPhotos").is_none());
}

#[test]
fn the_settings_sync_as_their_own_keys_and_are_written_only_when_on() {
    let hide = Op::SetAlbumHidden { id: AlbumId(7), hidden: true };
    let out = Op::SetAlbumLeftOut { id: AlbumId(7), left_out: true };
    assert_eq!(sync::key_of(&hide).as_deref(), Some("a7.hidden"));
    assert_eq!(sync::key_of(&out).as_deref(), Some("a7.leftOut"));
    assert_eq!(serde_json::to_value(&hide).unwrap(), serde_json::json!({"op": "setAlbumHidden", "id": 7, "hidden": true}));
    assert_eq!(serde_json::to_value(&out).unwrap(), serde_json::json!({"op": "setAlbumLeftOut", "id": 7, "left_out": true}));
    let plain = serde_json::to_value(Album::new(AlbumId(1), "a")).unwrap();
    assert!(plain.get("hidden").is_none() && plain.get("left_out").is_none(), "{plain}");
    let veiled = serde_json::to_value(Album { hidden: true, left_out: true, ..Album::new(AlbumId(1), "a") }).unwrap();
    assert_eq!((veiled["hidden"].clone(), veiled["left_out"].clone()), (serde_json::json!(true), serde_json::json!(true)));
    // an older album record reads as shown
    let old: Album = serde_json::from_value(serde_json::json!({"id": 1, "name": "a"})).unwrap();
    assert!(!old.hidden && !old.left_out);
}

#[test]
fn the_settings_replay_from_the_log_and_an_outbox_knows_them() {
    let mut c = Catalog::new();
    let a = photo(&mut c, "a.jpg", "2026-04-01T10:00:00");
    let trip = album(&mut c, "Trip", None, &[a]);
    let base = c.clone();
    let ops = [Op::SetAlbumHidden { id: trip, hidden: true }, Op::SetAlbumLeftOut { id: trip, left_out: true }];
    let mut outbox = sync::Outbox::default();
    for op in &ops {
        let inv = c.apply(op.clone()).unwrap();
        outbox.record(op, &inv, &c);
    }
    assert!(outbox.carries_album_veils() && !outbox.carries_hidden());
    // what the log replays is what was applied
    let mut replayed = base.clone();
    for op in ops {
        let line = serde_json::to_string(&op).unwrap();
        replayed.apply(serde_json::from_str(&line).unwrap()).unwrap();
    }
    assert_eq!(replayed.to_snapshot(), c.to_snapshot());
    assert_eq!(ids(&replayed, &all_hidden()), [a]);
}
