//! Smart import: each photo an import adds goes into the album whose photos are nearest it in capture time, within a
//! window the person sets (`library.smartImportPlan` previews it, `library.import {smart}` does it).
//!
//! The library's album photos are put in capture-time order once, when the review or the import starts ([`Index`]),
//! and each new photo looks up only the photos within the window of it. The import keeps the index it started with,
//! so a photo filed by an earlier batch of the same import never pulls later photos after it: what the review showed
//! is what happens.

use std::collections::HashMap;

use lightcraft_catalog::dates::iso_seconds;
use lightcraft_catalog::{Album, AlbumId, Catalog};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cmd::{bad, bool_or};
use crate::{Result, Session};

/// The widest window, in seconds (a month): anything wider is a mistake, not "nearby".
pub const MAX_WINDOW: i64 = 31 * 86_400;
/// Files a plan takes at once (a card holds a few thousand).
pub const MAX_FILES: usize = 200_000;

/// How near a library photo must be, and whether an album must surround the new photo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    /// Seconds either side of the new photo's capture time (inclusive).
    pub window: i64,
    /// Only an album whose first and last photos are either side of the new photo (it was taken during the album's
    /// span), not one whose photos all came before or after it.
    pub surround: bool,
}

/// Where a photo goes: the album, how far its nearest photo is from it (seconds), and how many of the album's
/// photos are within the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pick {
    pub album: AlbumId,
    pub delta: i64,
    pub count: usize,
}

/// The library's photos in albums that can take photos, by capture time.
#[derive(Debug, Default)]
pub struct Index {
    /// (capture time in seconds, album) for each photo of each album, in time order. A photo in two albums is here
    /// twice.
    times: Vec<(i64, AlbumId)>,
    /// Each album's first and last capture time.
    spans: HashMap<AlbumId, (i64, i64)>,
}

/// An album a photo can be filed in: a regular album (not a folder, a smart album or the Quick Collection) that isn't
/// hidden, itself or by a folder above it.
pub fn takes_photos(c: &Catalog, a: &Album) -> bool {
    !a.folder && !a.is_smart() && !a.quick && !c.album_in_hidden(a.id)
}

impl Index {
    pub fn new(c: &Catalog) -> Index {
        let mut times = Vec::new();
        for a in c.albums().filter(|a| takes_photos(c, a)) {
            for id in &a.photos {
                // (photos in Recently Deleted or only browsed are not the library's)
                if let Some(t) = c.photo(*id).filter(|p| p.in_library()).and_then(|p| p.captured.as_deref()).and_then(iso_seconds) {
                    times.push((t, a.id));
                }
            }
        }
        times.sort_unstable();
        let mut spans: HashMap<AlbumId, (i64, i64)> = HashMap::new();
        for &(t, a) in &times {
            spans.entry(a).and_modify(|s| s.1 = t).or_insert((t, t));
        }
        Index { times, spans }
    }

    /// The album for a photo taken at `t`: the one with the photo nearest it within the window; of two as near, the
    /// one with more photos in the window; then the older album.
    pub fn pick(&self, t: i64, rule: Rule) -> Option<Pick> {
        let (lo, hi) = (t.saturating_sub(rule.window), t.saturating_add(rule.window));
        let start = self.times.partition_point(|(x, _)| *x < lo);
        let end = self.times.partition_point(|(x, _)| *x <= hi);
        // ponytail: a linear list of the albums in the window (a handful); a map if a window ever holds hundreds
        let mut seen: Vec<Pick> = Vec::new();
        for &(x, album) in self.times.get(start..end).unwrap_or_default() {
            let delta = x.abs_diff(t).min(i64::MAX as u64) as i64;
            match seen.iter_mut().find(|p| p.album == album) {
                Some(p) => {
                    p.delta = p.delta.min(delta);
                    p.count += 1;
                }
                None => seen.push(Pick { album, delta, count: 1 }),
            }
        }
        seen.into_iter()
            .filter(|p| !rule.surround || self.spans.get(&p.album).is_some_and(|&(first, last)| first <= t && t <= last))
            .min_by(|a, b| a.delta.cmp(&b.delta).then(b.count.cmp(&a.count)).then(a.album.cmp(&b.album)))
    }
}

/// `library.import`'s `smart` option, checked: the index of the library as the import starts, the rule, and the days
/// the review sent elsewhere (another album, or `None`: none of that day's photos are filed by time).
#[derive(Debug)]
pub struct SmartImport {
    pub index: Index,
    pub rule: Rule,
    pub days: HashMap<String, Option<AlbumId>>,
}

impl SmartImport {
    /// The album a photo taken at `captured` goes to, if any (else the import's own album, if it has one).
    pub fn album_for(&self, captured: Option<&str>) -> Option<AlbumId> {
        let captured = captured?;
        if let Some(day) = crate::devices::capture_day(Some(captured))
            && let Some(choice) = self.days.get(day)
        {
            return *choice;
        }
        self.index.pick(iso_seconds(captured)?, self.rule).map(|p| p.album)
    }
}

/// The rule in `p` (`window` in seconds, `surround`).
fn rule(p: &Value, c: &str) -> Result<Rule> {
    let w = p.get("window").and_then(Value::as_f64).ok_or_else(|| bad(c, "`window` (seconds) is missing"))?;
    if !(w.is_finite() && w >= 0.0 && w <= MAX_WINDOW as f64) {
        return Err(bad(c, format!("`window` must be 0 to {MAX_WINDOW} seconds")));
    }
    Ok(Rule { window: w.round() as i64, surround: bool_or(p, "surround", false) })
}

/// `library.import`'s `smart: {window, surround?, days?: {YYYY-MM-DD: album | null}}`, or `None` without it.
pub fn import_option(s: &Session, p: &Value) -> Result<Option<SmartImport>> {
    const C: &str = "library.import";
    let Some(smart) = p.get("smart").filter(|v| !v.is_null()) else { return Ok(None) };
    let rule = rule(smart, C)?;
    let mut days = HashMap::new();
    if let Some(d) = smart.get("days").filter(|v| !v.is_null()) {
        let d = d.as_object().ok_or_else(|| bad(C, "`smart.days` must be {YYYY-MM-DD: album or null}"))?;
        if d.len() > MAX_FILES {
            return Err(bad(C, "too many `smart.days`"));
        }
        for (day, album) in d {
            if crate::devices::capture_day(Some(day)) != Some(day.as_str()) {
                return Err(bad(C, format!("`smart.days`: `{day}` is not a day (YYYY-MM-DD)")));
            }
            let album = match album {
                Value::Null => None,
                v => {
                    let a = v.as_u64().map(AlbumId).ok_or_else(|| bad(C, format!("`smart.days`: the album of {day} must be an id or null")))?;
                    if s.catalog.album(a).is_none_or(|al| al.folder || al.is_smart()) {
                        return Err(bad(C, format!("`smart.days`: the album of {day} must be a regular album")));
                    }
                    Some(a)
                }
            };
            days.insert(day.clone(), album);
        }
    }
    Ok(Some(SmartImport { index: Index::new(&s.catalog), rule, days }))
}

/// A file a plan is asked about: the caller's handle and its capture time (local, ISO 8601).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PlanFile {
    id: String,
    captured: Option<String>,
}

/// One file's place in a plan (only those that have an album).
#[derive(Debug, Serialize)]
struct Planned<'a> {
    id: &'a str,
    album: u64,
    /// Seconds to the album's nearest photo.
    delta: i64,
    /// The album's photos within the window.
    count: usize,
}

/// `library.smartImportPlan {files: [{id, captured?}], window, surround?}` → where each file would go.
pub fn plan(s: &Session, p: &Value) -> Result<Value> {
    const C: &str = "library.smartImportPlan";
    let rule = rule(p, C)?;
    let files = p.get("files").and_then(Value::as_array).ok_or_else(|| bad(C, "`files` must be [{id, captured?}]"))?;
    if files.len() > MAX_FILES {
        return Err(bad(C, format!("at most {MAX_FILES} files")));
    }
    let files: Vec<PlanFile> = files.iter().map(|f| PlanFile::deserialize(f).unwrap_or_default()).collect();
    let index = Index::new(&s.catalog);
    let mut out = Vec::new();
    let mut albums: HashMap<AlbumId, usize> = HashMap::new();
    for f in &files {
        if let Some(pick) = f.captured.as_deref().and_then(iso_seconds).and_then(|t| index.pick(t, rule)) {
            *albums.entry(pick.album).or_default() += 1;
            out.push(Planned { id: &f.id, album: pick.album.0, delta: pick.delta, count: pick.count });
        }
    }
    let mut albums: Vec<(AlbumId, usize)> = albums.into_iter().collect();
    albums.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let albums: Vec<Value> =
        albums.iter().map(|(a, n)| json!({"id": a.0, "name": s.catalog.album(*a).map(|al| al.name.as_str()).unwrap_or(""), "files": n})).collect();
    Ok(json!({"files": out, "albums": albums, "matched": out.len(), "unmatched": files.len() - out.len()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_catalog::{Op, Photo, PhotoId, Source};

    fn photo(c: &mut Catalog, id: u64, captured: Option<&str>) -> PhotoId {
        let mut p = Photo::new(PhotoId(id), Source::File { path: format!("/lib/{id}.jpg") }, &format!("{id}.jpg"), "JPG", 60, 40, "2026-01-01");
        p.captured = captured.map(str::to_string);
        c.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
        PhotoId(id)
    }

    fn album(c: &mut Catalog, name: &str, photos: &[PhotoId], edit: impl FnOnce(&mut Album)) -> AlbumId {
        let id = c.alloc_album_id();
        let mut a = Album::new(id, name);
        a.photos = photos.to_vec();
        edit(&mut a);
        c.apply(Op::AddAlbum { album: a }).unwrap();
        id
    }

    fn t(iso: &str) -> i64 {
        iso_seconds(iso).unwrap()
    }

    const HOUR: Rule = Rule { window: 3600, surround: false };

    #[test]
    fn the_album_with_the_nearest_photo_is_picked() {
        let mut c = Catalog::new();
        let (a1, a2, b1) = (
            photo(&mut c, 1, Some("2026-08-12T10:00:00")),
            photo(&mut c, 2, Some("2026-08-12T10:30:00")),
            photo(&mut c, 3, Some("2026-08-12T10:50:00")),
        );
        let hike = album(&mut c, "Hike", &[a1, a2], |_| {});
        let dinner = album(&mut c, "Dinner", &[b1], |_| {});
        let ix = Index::new(&c);
        assert_eq!(ix.pick(t("2026-08-12T10:35:00"), HOUR), Some(Pick { album: hike, delta: 300, count: 2 }));
        assert_eq!(ix.pick(t("2026-08-12T10:45:00"), HOUR), Some(Pick { album: dinner, delta: 300, count: 1 }), "Hike's nearest is 15 minutes away");
        assert_eq!(ix.pick(t("2026-08-12T10:48:00"), HOUR).map(|p| p.album), Some(dinner), "two minutes from Dinner's photo");
        assert_eq!(ix.pick(t("2026-08-13T10:00:00"), HOUR), None, "nothing within the hour");
    }

    #[test]
    fn of_two_as_near_the_album_with_more_photos_in_the_window_wins() {
        let mut c = Catalog::new();
        let (a, b, b2) = (
            photo(&mut c, 1, Some("2026-08-12T09:50:00")),
            photo(&mut c, 2, Some("2026-08-12T10:10:00")),
            photo(&mut c, 3, Some("2026-08-12T10:20:00")),
        );
        let one = album(&mut c, "One", &[a], |_| {});
        let two = album(&mut c, "Two", &[b, b2], |_| {});
        let ix = Index::new(&c);
        assert_eq!(ix.pick(t("2026-08-12T10:00:00"), HOUR), Some(Pick { album: two, delta: 600, count: 2 }));
        // only one of Two's photos within ten minutes: a tie on count too, and the older album wins
        let near = Rule { window: 600, surround: false };
        assert_eq!(ix.pick(t("2026-08-12T10:00:00"), near).map(|p| p.album), Some(one));
    }

    #[test]
    fn the_window_includes_its_edge_and_not_a_second_past_it() {
        let mut c = Catalog::new();
        let p = photo(&mut c, 1, Some("2026-08-12T10:00:00"));
        let a = album(&mut c, "A", &[p], |_| {});
        let ix = Index::new(&c);
        assert_eq!(ix.pick(t("2026-08-12T11:00:00"), HOUR).map(|p| p.album), Some(a), "just inside, after");
        assert_eq!(ix.pick(t("2026-08-12T09:00:00"), HOUR).map(|p| p.album), Some(a), "just inside, before");
        assert_eq!(ix.pick(t("2026-08-12T11:00:01"), HOUR), None, "just outside, after");
        assert_eq!(ix.pick(t("2026-08-12T08:59:59"), HOUR), None, "just outside, before");
        assert_eq!(ix.pick(i64::MAX, HOUR), None, "no overflow");
        assert_eq!(ix.pick(i64::MIN, Rule { window: MAX_WINDOW, surround: true }), None);
    }

    #[test]
    fn smart_hidden_quick_and_folder_albums_and_deleted_photos_take_no_photos() {
        let mut c = Catalog::new();
        let ps: Vec<PhotoId> = (1..=5).map(|i| photo(&mut c, i, Some("2026-08-12T10:00:00"))).collect();
        album(&mut c, "Hidden", &[ps[0]], |a| a.hidden = true);
        album(&mut c, "Quick", &[ps[1]], |a| a.quick = true);
        album(&mut c, "Smart", &[], |a| a.smart = Some(Box::default()));
        let folder = album(&mut c, "Folder", &[], |a| {
            a.folder = true;
            a.hidden = true;
        });
        album(&mut c, "In a hidden folder", &[ps[2]], |a| a.parent = Some(folder));
        let mut gone = Photo::new(PhotoId(9), Source::File { path: "/lib/9.jpg".into() }, "9.jpg", "JPG", 60, 40, "2026-01-01");
        gone.captured = Some("2026-08-12T10:00:00".into());
        gone.deleted = true;
        c.apply(Op::AddPhoto { photo: Box::new(gone) }).unwrap();
        album(&mut c, "Only deleted", &[PhotoId(9)], |_| {});
        let ix = Index::new(&c);
        assert!(ix.times.is_empty(), "{:?}", ix.times);
        assert_eq!(ix.pick(t("2026-08-12T10:00:00"), HOUR), None);
        let open = album(&mut c, "Open", &[ps[3]], |_| {});
        assert_eq!(Index::new(&c).pick(t("2026-08-12T10:00:00"), HOUR).map(|p| p.album), Some(open));
    }

    #[test]
    fn surround_wants_the_new_photo_within_the_albums_span() {
        let mut c = Catalog::new();
        let (a, b) = (photo(&mut c, 1, Some("2026-08-12T10:00:00")), photo(&mut c, 2, Some("2026-08-12T12:00:00")));
        let trip = album(&mut c, "Trip", &[a, b], |_| {});
        let ix = Index::new(&c);
        let surround = Rule { window: 3600, surround: true };
        assert_eq!(ix.pick(t("2026-08-12T11:30:00"), surround).map(|p| p.album), Some(trip), "between its first and last");
        assert_eq!(ix.pick(t("2026-08-12T12:30:00"), surround), None, "after its last");
        assert_eq!(ix.pick(t("2026-08-12T12:30:00"), HOUR).map(|p| p.album), Some(trip), "nearest, even just outside");
    }

    #[test]
    fn a_day_the_review_chose_overrides_the_time_and_no_capture_time_is_no_album() {
        let mut c = Catalog::new();
        let p = photo(&mut c, 1, Some("2026-08-12T10:00:00"));
        let a = album(&mut c, "A", &[p], |_| {});
        let b = album(&mut c, "B", &[], |_| {});
        let mut smart = SmartImport { index: Index::new(&c), rule: HOUR, days: HashMap::new() };
        assert_eq!(smart.album_for(Some("2026-08-12T10:10:00")), Some(a));
        assert_eq!(smart.album_for(None), None);
        assert_eq!(smart.album_for(Some("not a date")), None);
        smart.days.insert("2026-08-12".into(), Some(b));
        assert_eq!(smart.album_for(Some("2026-08-12T10:10:00")), Some(b));
        smart.days.insert("2026-08-12".into(), None);
        assert_eq!(smart.album_for(Some("2026-08-12T10:10:00")), None, "cleared");
    }

    /// 1,000 new photos against 200,000 in albums: the index is made once, each look-up is a binary search.
    #[test]
    fn a_plan_against_a_big_library_is_quick() {
        let mut c = Catalog::new();
        let base = t("2020-01-01T00:00:00");
        let mut members = Vec::new();
        for i in 0..200_000u64 {
            // a photo every 15 minutes for about five and a half years
            let at = lightcraft_catalog::dates::civil(base + i as i64 * 900);
            members.push(photo(&mut c, i + 1, Some(&at)));
        }
        // an album a week
        for (n, week) in members.chunks(672).enumerate() {
            album(&mut c, &format!("Week {n}"), week, |_| {});
        }
        let mut s = Session::new();
        s.catalog = c;
        let files: Vec<Value> =
            (0..1000).map(|i| json!({"id": format!("f{i}"), "captured": lightcraft_catalog::dates::civil(base + i * 170_000 + 450)})).collect();
        let started = std::time::Instant::now();
        let r = plan(&s, &json!({"files": files, "window": 3600})).unwrap();
        let took = started.elapsed();
        eprintln!("smart import plan: 1,000 files against 200,000 album photos in {took:?}");
        assert_eq!(r["matched"], 1000, "{}", r["unmatched"]);
        assert_eq!(r["files"][0]["delta"], 450);
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    }

    /// A 16×12 PNG `name.png` in `dir` with an XMP sidecar saying it was taken at `taken`.
    pub(crate) fn dated_png(dir: &std::path::Path, name: &str, seed: u8, taken: &str) {
        let (w, h) = (16usize, 12usize);
        let data: Vec<[u8; 4]> = (0..w * h).map(|i| [(i % w * 9) as u8, seed, (i / w * 11) as u8, 255]).collect();
        let img = lightcraft_raster::Rgba8 { width: w, height: h, data };
        let png = lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&img), &lightcraft_codecs::EncodeMeta::default()).unwrap();
        std::fs::write(dir.join(format!("{name}.png")), png).unwrap();
        let xmp = format!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:exif="http://ns.adobe.com/exif/1.0/" exif:DateTimeOriginal="{taken}"/></rdf:RDF></x:xmpmeta>"#
        );
        std::fs::write(dir.join(format!("{name}.xmp")), xmp).unwrap();
    }

    fn names(s: &Session, a: AlbumId) -> Vec<String> {
        let mut v: Vec<String> = s.catalog.album(a).unwrap().photos.iter().map(|id| s.catalog.photo(*id).unwrap().file_name.clone()).collect();
        v.sort();
        v
    }

    /// The import files each photo by its own capture time against the library as it began (a photo it filed doesn't
    /// pull the next one in after it), a day the review chose goes there, the rest to the import's album, and one undo
    /// takes back the photos and every album they went into.
    #[test]
    fn an_import_files_photos_by_time_and_one_undo_takes_it_all_back() {
        let src = std::env::temp_dir().join(format!("lc-smart-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src);
        std::fs::create_dir_all(&src).unwrap();
        dated_png(&src, "near", 1, "2026-08-12T10:20:00");
        // 55 minutes after `near`, 75 after the album's photo
        dated_png(&src, "chained", 2, "2026-08-12T11:15:00");
        dated_png(&src, "sent", 3, "2026-08-12T09:50:00");
        dated_png(&src, "far", 4, "2026-09-01T10:00:00");
        let mut s = Session::new().with_fs();
        let p = photo(&mut s.catalog, 100, Some("2026-08-12T10:00:00"));
        let hike = album(&mut s.catalog, "Hike", &[p], |_| {});
        let dinner = album(&mut s.catalog, "Dinner", &[], |_| {});
        let imports = album(&mut s.catalog, "Imports", &[], |_| {});
        let undo0 = s.undo.len();
        let r = s
            .execute("library.import", &json!({"paths": [src.join("near.png"), src.join("chained.png"), src.join("far.png")], "album": imports.0, "smart": {"window": 3600}}))
            .unwrap();
        assert_eq!(r["smart"], json!({"filed": 1, "albums": [hike.0]}), "{r}");
        assert_eq!(names(&s, hike), ["100.jpg", "near.png"]);
        assert_eq!(names(&s, imports), ["chained.png", "far.png"]);
        assert_eq!(s.undo.len(), undo0 + 1);
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!(s.catalog.len(), 1, "the photos are gone");
        assert_eq!((names(&s, hike), names(&s, imports)), (vec!["100.jpg".to_string()], vec![]), "and so are the album additions");
        // a day the review sent to another album
        let r = s
            .execute("library.import", &json!({"paths": [src.join("sent.png")], "smart": {"window": 3600, "days": {"2026-08-12": dinner.0}}}))
            .unwrap();
        assert_eq!(r["smart"]["albums"], json!([dinner.0]), "{r}");
        assert_eq!(names(&s, dinner), ["sent.png"]);
        let mut bad = |smart: Value| s.execute("library.import", &json!({"paths": [src.join("far.png")], "smart": smart})).is_err();
        assert!(bad(json!({"window": 60, "days": {"2026-08-12": p.0}})), "not an album");
        assert!(bad(json!({"window": 60, "days": {"12 August": null}})), "not a day");
        assert!(bad(json!({"days": {}})), "no window");
        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn the_plan_command_checks_its_params() {
        let mut s = Session::new();
        let p = photo(&mut s.catalog, 1, Some("2026-08-12T10:00:00"));
        let a = album(&mut s.catalog, "Hike", &[p], |_| {});
        let r = s
            .execute(
                "library.smartImportPlan",
                &json!({"window": 3600, "files": [{"id": "x", "captured": "2026-08-12T10:20:00", "name": "IMG_1.CR3"}, {"id": "y"}, {"id": "z", "captured": "2026-08-14T10:00:00"}]}),
            )
            .unwrap();
        assert_eq!(r["files"], json!([{"id": "x", "album": a.0, "delta": 1200, "count": 1}]));
        assert_eq!(r["albums"], json!([{"id": a.0, "name": "Hike", "files": 1}]));
        assert_eq!((r["matched"].as_u64(), r["unmatched"].as_u64()), (Some(1), Some(2)));
        assert!(s.execute("library.smartImportPlan", &json!({"files": []})).is_err(), "no window");
        assert!(s.execute("library.smartImportPlan", &json!({"files": [], "window": -1})).is_err());
        assert!(s.execute("library.smartImportPlan", &json!({"files": [], "window": MAX_WINDOW + 1})).is_err());
        assert!(s.execute("library.smartImportPlan", &json!({"files": "nope", "window": 60})).is_err());
    }
}
