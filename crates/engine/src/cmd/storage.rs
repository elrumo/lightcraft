//! `library.storage`: what the library's originals take, by kind, and the biggest photos
//! (the Free Up Space screen's list). Read only: it never re-sorts the person's view.

use std::collections::HashMap;

use lightcraft_catalog::{Catalog, Flag, MediaKind, Op, OriginKind, Photo, PhotoId, Source};
use serde_json::{Value, json};

use super::{CommandSpec, always, bad, cmd, query::photo_summary};
use crate::{Result, Session};

/// The most photos one answer lists (the call can ask for fewer).
const MOST: usize = 500;
const DEFAULT: usize = 100;

fn kind_key(k: MediaKind) -> &'static str {
    match k {
        MediaKind::Image => "image",
        MediaKind::Raw => "raw",
        MediaKind::Video => "video",
    }
}

/// A photo whose bytes count: in the library, and not a virtual copy (it shares its original's file).
fn counts(p: &Photo) -> bool {
    p.in_library() && p.copy_of.is_none()
}

/// The file a photo's original is (on this device: not a synced photo's placeholder path), `null` for none.
fn file_path(p: &Photo) -> Value {
    match &p.source {
        Source::File { path } if !path.starts_with(lightcraft_catalog::sync::PATH_PREFIX) => json!(path),
        _ => Value::Null,
    }
}

/// `{total: {count, bytes}, byKind: {image, raw, video: {count, bytes}}, largest: [summary + inPhotos]}`,
/// the `limit` biggest first after the first `offset` (ties by id, so the list doesn't shuffle between calls).
pub fn storage(cat: &Catalog, limit: usize, offset: usize, kind: Option<&str>) -> Value {
    let mut totals = [(0u64, 0u64); 3];
    let mut picked: Vec<&Photo> = Vec::new();
    for p in cat.photos().filter(|p| counts(p)) {
        let i = match p.kind {
            MediaKind::Image => 0,
            MediaKind::Raw => 1,
            MediaKind::Video => 2,
        };
        totals[i].0 = totals[i].0.saturating_add(1);
        totals[i].1 = totals[i].1.saturating_add(p.file_size);
        if kind.is_none_or(|k| k == kind_key(p.kind)) {
            picked.push(p);
        }
    }
    picked.sort_by(|a, b| b.file_size.cmp(&a.file_size).then(a.id.0.cmp(&b.id.0)));
    let picked: Vec<&Photo> = picked.into_iter().skip(offset).take(limit.min(MOST)).collect();
    let largest: Vec<Value> = picked
        .into_iter()
        .map(|p| {
            let mut v = photo_summary(p);
            // an original that stays in Apple Photos: this file is a copy, and replacing it is Apple Photos' business
            v["inPhotos"] = json!(p.origin.as_ref().is_some_and(|o| o.kind == OriginKind::Photos));
            // where the original is (a file on this device), for a frontend that replaces it with a smaller one
            v["path"] = file_path(p);
            v
        })
        .collect();
    let entry = |i: usize| json!({"count": totals[i].0, "bytes": totals[i].1});
    json!({
        "total": {"count": totals.iter().map(|t| t.0).sum::<u64>(), "bytes": totals.iter().fold(0u64, |a, t| a.saturating_add(t.1))},
        "byKind": {"image": entry(0), "raw": entry(1), "video": entry(2)},
        "largest": largest,
    })
}

/// The most groups one answer lists.
const MOST_GROUPS: usize = 1000;
const DEFAULT_GROUPS: usize = 200;

/// The content hash of a photo that can be an exact copy of another: a library photo with a file of its own that was
/// not made on purpose (Photo > Duplicate gives a `:dupN` hash) and does not stay in Apple Photos.
fn candidate(p: &Photo) -> Option<&str> {
    if !counts(p) || !matches!(p.source, Source::File { .. }) {
        return None;
    }
    if p.origin.as_ref().is_some_and(|o| o.kind == OriginKind::Photos) {
        return None;
    }
    p.content_hash.as_deref().filter(|h| !h.is_empty() && !h.contains(':'))
}

/// The content that makes `p` a copy of another photo ([`candidate`]): its file's, or, shown from a DNG that a device's decoder
/// developed from a raw, that raw's (card #1127: the same raw imported on another device was a second photo). 16 digits when only
/// the beginning of the raw's hash is known.
fn picture(p: &Photo) -> Option<&str> {
    candidate(p).map(|own| p.raw_hash().or_else(|| p.raw_elsewhere()).unwrap_or(own))
}

/// Whether two [`picture`]s are one, as far as both are known.
fn same_picture(a: &str, b: &str) -> bool {
    let start = |whole: &str, start: &str| start.len() == START && whole.starts_with(start);
    a == b || start(a, b) || start(b, a)
}

/// The digits of a raw's hash that a photo developed by an older build has ([`Photo::original_hash_start`]).
const START: usize = 16;

/// Which of a group to keep: an edited photo first (of several, the one edited last), then the better rating, a pick,
/// and the older photo.
fn keeper(group: &[&Photo]) -> PhotoId {
    group
        .iter()
        .max_by_key(|p| {
            let edited = p.is_edited();
            // ponytail: edit times compare as text, right while every writer stamps the clock's `YYYY-MM-DDTHH:MM:SS`
            (edited, p.edited.clone().filter(|_| edited), p.rating, p.flag == Flag::Pick, std::cmp::Reverse(p.id.0))
        })
        .map_or(PhotoId(0), |p| p.id)
}

/// `{groups: [{hash, keep, bytes, reclaimable, photos}], groupCount, extraCopies, reclaimable}`: library photos whose
/// files have the same content hash (a developed raw's is the raw's, [`picture`]), the groups that would free the most first. `bytes` is what each copy takes and
/// `reclaimable` counts every copy but the one to keep. Each photo is its summary with `path` (its file) and `albums`
/// (the names of the regular albums it is in, which the kept photo joins when the group is merged). Photos hashed by
/// different algorithms (a library from before the content hash changed) are not matched: a file's hash is whatever the
/// library stored for it.
pub fn duplicates(cat: &Catalog, limit: usize) -> Value {
    let mut by_hash: HashMap<&str, Vec<&Photo>> = HashMap::new();
    for p in cat.photos() {
        if let Some(h) = picture(p) {
            by_hash.entry(h).or_default().push(p);
        }
    }
    // (the photos that only know how their raw's hash begins are with the raw it is, if any has it)
    let whole: HashMap<&str, &str> = by_hash.keys().filter(|h| h.len() > START).filter_map(|h| Some((h.get(..START)?, *h))).collect();
    let begun: Vec<&str> = by_hash.keys().filter(|h| h.len() == START && whole.contains_key(*h)).copied().collect();
    for start in begun {
        if let (Some(photos), Some(hash)) = (by_hash.remove(start), whole.get(start)) {
            by_hash.entry(hash).or_default().extend(photos);
        }
    }
    // the regular albums each photo is in (smart albums and folders list no photos of their own)
    let mut albums: HashMap<PhotoId, Vec<&str>> = HashMap::new();
    for a in cat.albums().filter(|a| !a.is_smart() && !a.folder) {
        for id in &a.photos {
            albums.entry(*id).or_default().push(&a.name);
        }
    }
    // (reclaimable bytes, copies, group)
    let mut groups: Vec<(u64, u64, Value)> = by_hash
        .into_iter()
        .filter(|(_, g)| g.len() > 1)
        .map(|(hash, mut g)| {
            g.sort_by_key(|p| p.id.0);
            let keep = keeper(&g);
            let each = g.iter().map(|p| p.file_size).max().unwrap_or(0);
            let reclaim = g.iter().filter(|p| p.id != keep).fold(0u64, |a, p| a.saturating_add(p.file_size));
            let photos: Vec<Value> = g
                .iter()
                .map(|p| {
                    let mut v = photo_summary(p);
                    v["path"] = file_path(p);
                    v["albums"] = json!(albums.get(&p.id).map_or(&[][..], Vec::as_slice));
                    v
                })
                .collect();
            (reclaim, g.len() as u64 - 1, json!({"hash": hash, "keep": keep.0, "bytes": each, "reclaimable": reclaim, "photos": photos}))
        })
        .collect();
    groups.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2["keep"].as_u64().cmp(&b.2["keep"].as_u64())));
    let group_count = groups.len();
    let extra: u64 = groups.iter().map(|g| g.1).sum();
    let reclaimable = groups.iter().fold(0u64, |a, g| a.saturating_add(g.0));
    groups.truncate(limit.min(MOST_GROUPS));
    json!({
        "groups": groups.into_iter().map(|g| g.2).collect::<Vec<_>>(),
        "groupCount": group_count,
        "extraCopies": extra,
        "reclaimable": reclaimable,
    })
}

/// `library.mergeDuplicates`: the copies `ids` go to Recently Deleted and the photo `id` takes their place: it joins the
/// albums they were in, becomes the cover where a copy was, and keeps the best rating among them. One undo step. Every
/// copy must have the same stored content hash as the kept photo (a call that names an unrelated photo is refused and
/// nothing changes). A kept photo that another device developed from a raw this one has as a copy gets that raw as its original
/// ([`Photo::raw_elsewhere`]). The files stay where they are, as with any deletion from the library.
fn merge(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "library.mergeDuplicates";
    let keep = super::photo_id(p, C)?.ok_or_else(|| bad(C, "missing `id`, the photo to keep"))?;
    let mut copies = super::photo_ids(p, C)?.ok_or_else(|| bad(C, "missing `ids`, the copies to remove"))?;
    copies.sort_by_key(|c| c.0);
    copies.dedup();
    if copies.is_empty() {
        return Err(bad(C, "`ids` is empty"));
    }
    if copies.contains(&keep) {
        return Err(bad(C, "the photo to keep is also in `ids`"));
    }
    let kept = s.catalog.photo(keep).ok_or_else(|| bad(C, "no such photo to keep"))?;
    let hash = picture(kept).ok_or_else(|| bad(C, "the photo to keep has no content hash of its own"))?.to_string();
    let kept_rating = kept.rating;
    let mut rating = kept_rating;
    let mut raw = None;
    for c in &copies {
        let copy = s.catalog.photo(*c).ok_or_else(|| bad(C, format!("no photo {}", c.0)))?;
        if !picture(copy).is_some_and(|h| same_picture(h, &hash)) {
            return Err(bad(C, format!("photo {} is not an exact copy of photo {}", c.0, keep.0)));
        }
        raw = raw.or_else(|| super::stand_in::raw_here(copy).filter(|(_, from)| kept.raw_elsewhere().is_some_and(|h| from.hash.starts_with(h))));
        rating = rating.max(copy.rating);
    }
    let mut ops: Vec<Op> = Vec::new();
    if rating != kept_rating {
        ops.push(Op::SetRating { id: keep, rating });
    }
    if let Some((path, from)) = raw {
        ops.extend(super::stand_in::raw_joins(&s.catalog, keep, path, &from));
    }
    // the kept photo joins the regular albums its copies were in, and is the cover where a copy was
    let mut joined = 0usize;
    let mut albums: Vec<_> = copies.iter().flat_map(|c| s.catalog.albums_of(*c)).collect();
    albums.sort_by_key(|a| a.0);
    albums.dedup();
    for id in albums {
        let Some(al) = s.catalog.album(id) else { continue };
        if al.is_smart() || al.folder {
            continue;
        }
        let was_copy = al.cover.is_some_and(|c| copies.contains(&c));
        if al.photos.contains(&keep) {
            if was_copy {
                ops.push(Op::SetAlbumCover { id, cover: Some(keep) });
            }
            continue;
        }
        let mut photos = al.photos.clone();
        photos.push(keep);
        let cover = if was_copy { Some(keep) } else { al.cover.or(photos.first().copied()) };
        ops.push(Op::SetAlbumPhotos { id, photos });
        ops.push(Op::SetAlbumCover { id, cover });
        joined += 1;
    }
    ops.extend(copies.iter().map(|c| Op::SetDeleted { id: *c, deleted: true }));
    ops.extend(s.catalog.remove_from_stacks_ops(&copies));
    s.commit("Merge Duplicates", Op::Batch { ops })?;
    Ok(json!({"removed": copies.len(), "albumsJoined": joined, "rating": rating}))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(query "library.storage", "Library Storage", [], None,
        "{limit?: 100 (at most 500), offset?: 0, kind?: image|raw|video} → {total, byKind: {image, raw, video: {count, bytes}}, largest: [photo summary + inPhotos + path]} — what the library's originals take and its biggest photos (virtual copies and Recently Deleted are not counted)",
        always, |s: &mut Session, p: &Value| -> Result<Value> {
            let limit = p.get("limit").and_then(Value::as_u64).map_or(DEFAULT, |n| usize::try_from(n).unwrap_or(MOST));
            let offset = p.get("offset").and_then(Value::as_u64).map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX));
            Ok(storage(&s.catalog, limit, offset, super::str_param(p, "kind")))
        }),
        cmd!(query "library.findDuplicates", "Find Duplicates", [], None,
        "{limit?: 200 (at most 1000 groups)} → {groups: [{hash, keep, bytes, reclaimable, photos: [photo summary + path + albums]}], groupCount, extraCopies, reclaimable} — library photos whose files have the same content hash; a raw shown from a DNG that a device's decoder developed counts by the raw (copies made with Duplicate, virtual copies, Recently Deleted and photos kept in Apple Photos are left out); `keep` is the photo to keep: edited first (the one edited last), then rating, pick, older; `albums` names the regular albums a photo is in",
        always, |s: &mut Session, p: &Value| -> Result<Value> {
            let limit = p.get("limit").and_then(Value::as_u64).map_or(DEFAULT_GROUPS, |n| usize::try_from(n).unwrap_or(MOST_GROUPS));
            Ok(duplicates(&s.catalog, limit))
        }),
        cmd!(
            "library.mergeDuplicates",
            "Merge Duplicates",
            [],
            None,
            "{id: photoToKeep, ids: [exact copies]} → {removed, albumsJoined, rating} — moves the copies to Recently Deleted (the files stay), adds the kept photo to their albums (it becomes the cover where a copy was) and gives it their best rating; every copy must have the kept photo's content hash; a kept photo that another device developed from the raw gets a copy's raw as its original",
            always,
            merge
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(s: &mut Session, id: u64, format: &str, kind: MediaKind, size: u64) {
        let mut p = Photo::new(PhotoId(id), Source::File { path: format!("/lc-storage/{id}") }, &format!("{id}.x"), format, 4, 3, "2026-11-26");
        p.kind = kind;
        p.file_size = size;
        s.catalog.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    }

    #[test]
    fn totals_by_kind_and_the_biggest_first() {
        let mut s = Session::new();
        add(&mut s, 1, "DNG", MediaKind::Raw, 75);
        add(&mut s, 2, "JPEG", MediaKind::Image, 5);
        add(&mut s, 3, "MOV", MediaKind::Video, 300);
        add(&mut s, 4, "DNG", MediaKind::Raw, 75);
        let r = storage(&s.catalog, 3, 0, None);
        assert_eq!(r["total"], json!({"count": 4, "bytes": 455}));
        assert_eq!(r["byKind"]["raw"], json!({"count": 2, "bytes": 150}));
        let ids: Vec<u64> = r["largest"].as_array().unwrap().iter().map(|v| v["id"].as_u64().unwrap()).collect();
        assert_eq!(ids, [3, 1, 4], "biggest first, a tie by id, cut at the limit");
        let r = storage(&s.catalog, 10, 0, Some("raw"));
        assert_eq!(r["largest"].as_array().unwrap().len(), 2, "one kind's list");
        assert_eq!(r["total"]["count"], json!(4), "the totals still cover every kind");
        assert_eq!(storage(&s.catalog, 1, 0, None)["largest"][0]["path"], json!("/lc-storage/3"), "the file a photo is at");
        let page = storage(&s.catalog, 2, 1, None);
        let ids: Vec<u64> = page["largest"].as_array().unwrap().iter().map(|v| v["id"].as_u64().unwrap()).collect();
        assert_eq!(ids, [1, 4], "the second page starts after the first biggest");
        assert_eq!(storage(&s.catalog, 10, 99, None)["largest"].as_array().unwrap().len(), 0, "past the end is empty");
    }

    #[test]
    fn copies_and_deleted_photos_do_not_count_and_a_huge_limit_is_cut() {
        let mut s = Session::new();
        add(&mut s, 1, "DNG", MediaKind::Raw, 10);
        add(&mut s, 2, "DNG", MediaKind::Raw, 10);
        let mut copy = (**s.catalog.photo(PhotoId(1)).unwrap()).clone();
        copy.id = PhotoId(3);
        copy.copy_of = Some(PhotoId(1));
        s.catalog.apply(Op::AddPhoto { photo: Box::new(copy) }).unwrap();
        s.catalog.apply(Op::SetDeleted { id: PhotoId(2), deleted: true }).unwrap();
        let r = storage(&s.catalog, usize::MAX, 0, None);
        assert_eq!(r["total"], json!({"count": 1, "bytes": 10}));
        let r = s.execute("library.storage", &json!({"limit": u64::MAX})).unwrap();
        assert_eq!(r["largest"].as_array().unwrap().len(), 1);
    }

    fn hashed(s: &mut Session, id: u64, hash: &str, rating: u8) {
        let mut p = Photo::new(PhotoId(id), Source::File { path: format!("/lc-storage/{id}") }, &format!("{id}.x"), "JPEG", 4, 3, "2026-11-26");
        p.file_size = 10 * id;
        p.content_hash = Some(hash.to_string());
        p.rating = rating;
        s.catalog.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    }

    #[test]
    fn exact_copies_are_grouped_and_the_better_rated_one_is_kept() {
        let mut s = Session::new();
        hashed(&mut s, 1, "aa", 0);
        hashed(&mut s, 2, "aa", 4);
        hashed(&mut s, 3, "aa", 4);
        hashed(&mut s, 4, "bb", 0);
        hashed(&mut s, 5, "bb", 0);
        hashed(&mut s, 6, "cc", 0);
        let r = duplicates(&s.catalog, 10);
        assert_eq!(r["groupCount"], json!(2));
        assert_eq!(r["extraCopies"], json!(3));
        let first = &r["groups"][0];
        assert_eq!(first["hash"], json!("bb"), "the group that frees the most comes first (50 against 40)");
        assert_eq!(first["keep"], json!(4), "nothing tells them apart, so the older photo");
        assert_eq!(first["reclaimable"], json!(50));
        let second = &r["groups"][1];
        assert_eq!((second["hash"].clone(), second["keep"].clone()), (json!("aa"), json!(2)), "the best rating, then the older photo");
        assert_eq!(second["reclaimable"], json!(10 + 30), "every copy but the kept one");
        assert_eq!(r["reclaimable"], json!(40 + 50), "both groups");
        assert_eq!(duplicates(&s.catalog, 1)["groups"].as_array().unwrap().len(), 1, "cut at the limit, the totals still count all");
    }

    #[test]
    fn the_copy_edited_last_is_kept_and_each_copy_says_where_it_is_and_its_albums() {
        let mut s = Session::new();
        hashed(&mut s, 1, "aa", 5);
        hashed(&mut s, 2, "aa", 0);
        hashed(&mut s, 3, "aa", 0);
        hashed(&mut s, 4, "aa", 0);
        // 1 has the best rating but no edit; 2, 3 and 4 are edited, 3 last (4 carries an edit time but its settings
        // are back at the defaults, so it is not edited)
        for (id, at, exposure) in [(2, "2026-12-01T10:00:00", 1.0), (3, "2026-12-05T10:00:00", 0.5), (4, "2026-12-09T10:00:00", 0.0)] {
            let mut d = (*s.catalog.photo(PhotoId(id)).unwrap().develop).clone();
            d.light.exposure = exposure;
            let settings = std::sync::Arc::new(d);
            s.catalog.apply(Op::SetDevelop { id: PhotoId(id), settings, label: "Exposure".into(), edited: Some(at.into()) }).unwrap();
        }
        let trip = s.execute("album.create", &json!({"name": "Trip"})).unwrap()["id"].as_u64().unwrap();
        s.execute("album.addPhotos", &json!({"id": trip, "ids": [1, 2]})).unwrap();
        let group = &duplicates(&s.catalog, 10)["groups"][0];
        assert_eq!(group["keep"], json!(3), "edited beats a better rating, and of the edited the one edited last");
        let photos = group["photos"].as_array().unwrap();
        assert_eq!(photos[0]["path"], json!("/lc-storage/1"), "the file each copy is");
        assert_eq!(photos[0]["albums"], json!(["Trip"]));
        assert_eq!(photos[2]["albums"], json!([]), "in no album");
        assert_eq!(photos.iter().map(|p| p["edited"].clone()).collect::<Vec<_>>(), [json!(false), json!(true), json!(true), json!(false)]);
    }

    #[test]
    fn a_copy_made_on_purpose_and_a_deleted_photo_are_not_duplicates() {
        let mut s = Session::new();
        hashed(&mut s, 1, "aa", 0);
        hashed(&mut s, 2, "aa:dup1", 0);
        hashed(&mut s, 3, "aa", 0);
        s.catalog.apply(Op::SetDeleted { id: PhotoId(3), deleted: true }).unwrap();
        assert_eq!(duplicates(&s.catalog, 10)["groupCount"], json!(0));
    }

    #[test]
    fn merging_deletes_the_copies_adds_the_kept_photo_to_their_albums_and_keeps_the_best_rating() {
        let mut s = Session::new();
        hashed(&mut s, 1, "aa", 0);
        hashed(&mut s, 2, "aa", 5);
        let album = s.execute("album.create", &json!({"name": "Trip"})).unwrap()["id"].as_u64().unwrap();
        s.execute("album.addPhotos", &json!({"id": album, "ids": [2]})).unwrap();
        let r = s.execute("library.mergeDuplicates", &json!({"id": 1, "ids": [2]})).unwrap();
        assert_eq!(r, json!({"removed": 1, "albumsJoined": 1, "rating": 5}));
        assert!(s.catalog.photo(PhotoId(2)).unwrap().deleted, "the copy is in Recently Deleted");
        assert_eq!(s.catalog.photo(PhotoId(1)).unwrap().rating, 5);
        assert!(s.catalog.album(lightcraft_catalog::AlbumId(album)).unwrap().photos.contains(&PhotoId(1)));
        // one undo step brings everything back
        s.execute("edit.undo", &json!({})).unwrap();
        assert!(!s.catalog.photo(PhotoId(2)).unwrap().deleted);
        assert_eq!(s.catalog.photo(PhotoId(1)).unwrap().rating, 0);
    }

    /// A merged copy stays in Recently Deleted when its file is imported again: the kept photo is what that file is, whichever of the
    /// two came later, and in the import review too.
    #[test]
    fn a_merged_copy_does_not_come_back_with_its_file() {
        let dir = crate::tests_xmp::temp_dir("storage-merged-again");
        let mut s = Session::new().with_fs();
        s.open_library(dir.join("lib"), false).unwrap();
        let write = |name: &str| {
            let path = dir.join(name);
            let img = lightcraft_raster::Rgba8::from_fn(16, 12, |x, y| [(x * 9) as u8, (y * 11) as u8, 7, 255]);
            let o = crate::export::ExportOptions { format: crate::export::ExportFormat::Png, ..Default::default() };
            std::fs::write(&path, crate::export::encode_image(&img, &o).unwrap()).unwrap();
            path.to_string_lossy().to_string()
        };
        let file = write("a.png");
        let r = s.execute("library.import", &json!({"paths": [file], "mode": "copy"})).unwrap();
        let first = r["imported"][0].as_u64().unwrap();
        let mut copy = (**s.catalog.photo(PhotoId(first)).unwrap()).clone();
        copy.id = s.catalog.alloc_photo_id();
        copy.source = Source::File { path: write("b.png") };
        let later = copy.id.0;
        s.catalog.apply(Op::AddPhoto { photo: Box::new(copy) }).unwrap();
        for (keep, merged) in [(first, later), (later, first)] {
            s.execute("library.mergeDuplicates", &json!({"id": keep, "ids": [merged]})).unwrap();
            for mode in ["copy", "add"] {
                let r = s.execute("library.import", &json!({"paths": [file], "mode": mode})).unwrap();
                assert_eq!(
                    (&r["imported"], &r["restored"], &r["duplicates"][0]["existing"]),
                    (&json!([]), &Value::Null, &json!(keep)),
                    "{mode}: {r}"
                );
            }
            let r = s.execute("library.importPreview", &json!({"paths": [file]})).unwrap();
            assert_eq!((&r["candidates"][0]["duplicate"], &r["candidates"][0]["existing"]), (&json!("content"), &json!(keep)), "{r}");
            s.execute("edit.undo", &json!({})).unwrap();
        }
        // with no photo of it left in the library, it is restored as ever
        for id in [first, later] {
            s.catalog.apply(Op::SetDeleted { id: PhotoId(id), deleted: true }).unwrap();
        }
        let r = s.execute("library.import", &json!({"paths": [file], "mode": "copy"})).unwrap();
        assert_eq!(r["restored"], json!([later]), "{r}");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_kept_photo_becomes_the_cover_where_a_copy_was() {
        let mut s = Session::new();
        hashed(&mut s, 1, "aa", 0);
        hashed(&mut s, 2, "aa", 0);
        hashed(&mut s, 3, "bb", 0);
        let album = |s: &mut Session, name: &str, ids: Value| {
            let id = s.execute("album.create", &json!({ "name": name })).unwrap()["id"].as_u64().unwrap();
            s.execute("album.addPhotos", &json!({"id": id, "ids": ids})).unwrap();
            lightcraft_catalog::AlbumId(id)
        };
        // the copy is the cover: of an album the kept photo joins, of one it is in already, and of neither
        let (trip, both, other) = (album(&mut s, "Trip", json!([2])), album(&mut s, "Both", json!([2, 1])), album(&mut s, "Other", json!([3, 2])));
        let cover = |s: &Session, a| s.catalog.album(a).unwrap().cover;
        assert_eq!((cover(&s, trip), cover(&s, both), cover(&s, other)), (Some(PhotoId(2)), Some(PhotoId(2)), Some(PhotoId(3))));
        s.execute("library.mergeDuplicates", &json!({"id": 1, "ids": [2]})).unwrap();
        assert_eq!((cover(&s, trip), cover(&s, both), cover(&s, other)), (Some(PhotoId(1)), Some(PhotoId(1)), Some(PhotoId(3))));
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!((cover(&s, trip), cover(&s, both)), (Some(PhotoId(2)), Some(PhotoId(2))));
    }

    #[test]
    fn merging_refuses_a_photo_that_is_not_an_exact_copy() {
        let mut s = Session::new();
        hashed(&mut s, 1, "aa", 0);
        hashed(&mut s, 2, "bb", 0);
        for params in [
            json!({"id": 1, "ids": [2]}),
            json!({"id": 1, "ids": [1]}),
            json!({"id": 1, "ids": []}),
            json!({"id": 1}),
            json!({"ids": [2]}),
            json!({"id": 9, "ids": [2]}),
        ] {
            assert!(s.execute("library.mergeDuplicates", &params).is_err(), "{params}");
        }
        assert!(!s.catalog.photo(PhotoId(2)).unwrap().deleted, "nothing changed");
    }
}
