//! Film rolls (`roll.*`): load a roll, log its frames as they are shot, follow it through development, gather its scans
//! (an album the roll links) and write what was logged into the scans' metadata. The rolls are the shared document
//! `rolls` ([`crate::rolls`]), not the catalog: like `trip.*` these are queries, not undo steps, but for `roll.addPhotos`
//! (it makes or fills an album) and `roll.apply` (it edits the scans), which are.

use std::collections::HashSet;

use lightcraft_catalog::{Album, AlbumId, Meta, Op, PhotoId};
use serde_json::{Map, Value, json};

use super::{CommandSpec, always, bad, bool_or, cmd, str_param};
use crate::rolls::{self as store, DEV_BYTES_MAX, FRAMES_MAX, ISO_MAX, NAME_MAX, ROLLS_LIMIT, STATUSES, TEXT_MAX, frames_of, rank, status_of};
use crate::trips::{Doc, now_ms, readable, refs_of, shown, str_of};
use crate::{EngineError, Result, Session};

/// The folder the rolls' albums are made in.
const FOLDER: &str = "Film rolls";
/// A roll's frames when nothing says.
const FRAMES_DEFAULT: u64 = 36;
/// What a frame takes from the one before with `carry`.
const CARRIED: [&str; 5] = ["aperture", "shutter", "iso", "lens", "focal"];

/// `p[key]`: absent (`None`), cleared (`Some(None)`: null or blank) or a text of at most `max` characters, trimmed.
fn text(p: &Value, key: &str, max: usize, c: &str) -> Result<Option<Option<String>>> {
    match p.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) if s.trim().chars().count() > max => Err(bad(c, format!("`{key}` is at most {max} characters"))),
        Some(Value::String(s)) => Ok(Some(Some(s.trim().to_string()).filter(|s| !s.is_empty()))),
        Some(_) => Err(bad(c, format!("`{key}` is text"))),
    }
}

/// `p[key]`: absent, cleared (null) or a number in `lo..=hi`.
fn num(p: &Value, key: &str, lo: f64, hi: f64, c: &str) -> Result<Option<Option<f64>>> {
    match p.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(v) => match v.as_f64() {
            Some(x) if (lo..=hi).contains(&x) => Ok(Some(Some(x))),
            _ => Err(bad(c, format!("`{key}` is a number from {lo} to {hi}"))),
        },
    }
}

/// `p[key]`: absent, cleared (null) or a film speed (1..100000).
fn speed(p: &Value, key: &str, c: &str) -> Result<Option<Option<u64>>> {
    match p.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(v) => match v.as_u64() {
            Some(n) if (1..=ISO_MAX).contains(&n) => Ok(Some(Some(n))),
            _ => Err(bad(c, format!("`{key}` is a film speed from 1 to {ISO_MAX}"))),
        },
    }
}

fn put(o: &mut Map<String, Value>, key: &str, v: Option<Value>) {
    match v {
        Some(v) => o.insert(key.into(), v),
        None => o.remove(key),
    };
}

fn roll_id<'a>(p: &'a Value, c: &str) -> Result<&'a str> {
    str_param(p, "roll").ok_or_else(|| bad(c, "missing `roll`"))
}

impl Session {
    /// Film roll `id` (as stored), or `no such roll: …`.
    pub(crate) fn roll_item(&self, id: &str) -> Result<&Value> {
        self.trips
            .items(Doc::Rolls)
            .iter()
            .find(|r| str_of(r, "id") == Some(id))
            .ok_or_else(|| EngineError::Other(format!("no such roll: {}", id.chars().take(64).collect::<String>())))
    }

    /// The album roll `r` links its scans in, when it is on this device.
    fn roll_album(&self, r: &Value) -> Option<AlbumId> {
        refs_of(r).first().and_then(|x| self.resolve_album_ref(x))
    }

    /// Roll `r`'s scans: its album's photos that are shown, in the album's order.
    pub(crate) fn roll_photos(&self, r: &Value) -> Vec<PhotoId> {
        let Some(a) = self.roll_album(r).and_then(|a| self.catalog.album(a)) else { return Vec::new() };
        a.photos.iter().copied().filter(|id| self.catalog.photo(*id).is_some_and(|p| shown(&self.catalog, p))).collect()
    }

    /// Change roll `id` (readable) with `f` and save the document.
    fn change_roll(&mut self, id: &str, f: impl FnOnce(&mut Map<String, Value>)) -> Result<()> {
        let r = self.roll_item(id)?;
        if !readable(r) {
            return Err(EngineError::Other("this roll was saved by a newer version of the app: update it to change the roll".into()));
        }
        self.change_doc(Doc::Rolls, true, |rolls| {
            if let Some(o) = rolls.iter_mut().find(|r| str_of(r, "id") == Some(id)).and_then(Value::as_object_mut) {
                f(o);
            }
        })
    }
}

/// Roll `r` as a list shows it: as stored (its frames left out unless `full`), with its status read, the counts and its
/// scans' album; `full` adds the scans themselves.
fn answer(s: &Session, r: &Value, full: bool) -> Value {
    let id = str_of(r, "id").unwrap_or_default();
    if !readable(r) {
        return json!({"id": id, "name": str_of(r, "name").unwrap_or_default(), "unreadable": true});
    }
    let mut o = r.as_object().cloned().unwrap_or_default();
    let frames = frames_of(r);
    let last = frames.iter().filter_map(|f| f.get("tMs").and_then(Value::as_i64)).max();
    let photos = s.roll_photos(r);
    let album = s.roll_album(r);
    if !full {
        o.remove("framesLog");
    }
    for (k, v) in [("stock", json!("")), ("format", json!("35mm")), ("camera", json!("")), ("lenses", json!([])), ("frames", json!(FRAMES_DEFAULT))] {
        o.entry(k).or_insert(v);
    }
    o.insert("status".into(), json!(status_of(r)));
    o.insert("logged".into(), json!(frames.len()));
    o.insert("scanned".into(), json!(photos.len()));
    o.insert("lastMs".into(), json!(last));
    o.insert("cover".into(), json!(photos.first().map(|p| p.0)));
    o.insert("album".into(), json!(album.map(|a| a.0)));
    o.insert("unreadable".into(), json!(false));
    if full {
        o.insert("photos".into(), json!(photos.iter().map(|p| p.0).collect::<Vec<_>>()));
        o.insert("framesLog".into(), Value::Array(frames.into_iter().map(|f| Value::Object(f.clone())).collect()));
    }
    Value::Object(o)
}

fn get_answer(s: &Session, id: &str) -> Result<Value> {
    Ok(answer(s, s.roll_item(id)?, true))
}

/// The roll's own fields `p` gives into `o` (create and update): `null` clears what can be cleared.
fn apply_fields(o: &mut Map<String, Value>, p: &Value, c: &str) -> Result<()> {
    match text(p, "name", NAME_MAX, c)? {
        Some(Some(n)) => put(o, "name", Some(json!(n))),
        Some(None) => return Err(bad(c, "a roll's name can't be empty")),
        None => {}
    }
    for k in ["stock", "format", "camera"] {
        if let Some(v) = text(p, k, NAME_MAX, c)? {
            put(o, k, Some(json!(v.unwrap_or_default())));
        }
    }
    if let Some(v) = text(p, "note", TEXT_MAX, c)? {
        put(o, "note", v.map(Value::from));
    }
    for k in ["iso", "shotAt"] {
        if let Some(v) = speed(p, k, c)? {
            put(o, k, v.map(Value::from));
        }
    }
    match p.get("frames") {
        None => {}
        Some(v) => match v.as_u64() {
            Some(n) if (1..=FRAMES_MAX as u64).contains(&n) => put(o, "frames", Some(json!(n))),
            _ => return Err(bad(c, format!("`frames` is a count from 1 to {FRAMES_MAX}"))),
        },
    }
    match p.get("lenses") {
        None => {}
        Some(Value::Null) => put(o, "lenses", Some(json!([]))),
        Some(Value::Array(a)) if a.len() <= 50 => {
            let mut out: Vec<String> = Vec::new();
            for l in a {
                let l = l.as_str().map(str::trim).filter(|l| l.chars().count() <= NAME_MAX).ok_or_else(|| bad(c, "`lenses` is a list of names"))?;
                if !l.is_empty() && !out.iter().any(|x| x == l) {
                    out.push(l.to_string());
                }
            }
            put(o, "lenses", Some(json!(out)));
        }
        Some(_) => return Err(bad(c, "`lenses` is a list of at most 50 names")),
    }
    if let Some(v) = p.get("dev") {
        if !store::dev_ok(Some(v)) {
            return Err(bad(c, format!("`dev` is an object of texts and numbers ({DEV_BYTES_MAX} bytes at most)")));
        }
        put(o, "dev", (!v.is_null()).then(|| v.clone()));
    }
    if let Some(ms) = p.get("loadedMs") {
        let ms = ms.as_i64().ok_or_else(|| bad(c, "`loadedMs` is milliseconds since 1970"))?;
        put(o, "loadedMs", Some(json!(ms)));
    }
    if let Some(st) = str_param(p, "status") {
        if !STATUSES.contains(&st) {
            return Err(bad(c, format!("`status` is one of {}", STATUSES.join(", "))));
        }
        set_status(o, st);
    }
    Ok(())
}

/// The roll moves to status `st`: the moment it got there is noted (once), and those of the steps after it are forgotten.
/// A step it went past without stopping (a roll sent to a lab goes from finished to developed) takes that moment too, as
/// it was done by then at the latest (HB-801).
fn set_status(o: &mut Map<String, Value>, st: &str) {
    let now = now_ms();
    for later in STATUSES.iter().skip(rank(st) + 1) {
        o.remove(&format!("{later}Ms"));
    }
    for step in STATUSES.iter().take(rank(st) + 1) {
        o.entry(format!("{step}Ms")).or_insert(json!(now));
    }
    o.insert("status".into(), json!(st));
}

fn create(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "roll.create";
    s.trips_follow_mode();
    let rolls = s.trips.items(Doc::Rolls);
    if rolls.len() >= ROLLS_LIMIT {
        return Err(EngineError::Other(format!("limit: at most {ROLLS_LIMIT} film rolls; delete some first")));
    }
    let id = crate::trips::new_id('r', rolls);
    let now = now_ms();
    let mut o = Map::new();
    o.insert("id".into(), json!(id));
    o.insert("createdMs".into(), json!(now));
    o.insert("status".into(), json!("loaded"));
    o.insert("loadedMs".into(), json!(now));
    o.insert("albums".into(), json!([]));
    o.insert("framesLog".into(), json!([]));
    apply_fields(&mut o, p, C)?;
    if !o.contains_key("name") {
        let stock = o.get("stock").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("Film roll").to_string();
        o.insert("name".into(), json!(stock));
    }
    if !o.contains_key("shotAt")
        && let Some(iso) = o.get("iso").cloned()
    {
        o.insert("shotAt".into(), iso);
    }
    s.change_doc(Doc::Rolls, true, |rolls| rolls.push(Value::Object(o)))?;
    get_answer(s, &id)
}

fn update(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "roll.update";
    let id = roll_id(p, C)?.to_string();
    let mut o = s.roll_item(&id)?.as_object().cloned().unwrap_or_default();
    apply_fields(&mut o, p, C)?;
    s.change_roll(&id, |r| *r = o)?;
    get_answer(s, &id)
}

fn delete(s: &mut Session, p: &Value) -> Result<Value> {
    let id = roll_id(p, "roll.delete")?.to_string();
    s.roll_item(&id)?;
    s.change_doc(Doc::Rolls, false, |rolls| rolls.retain(|r| str_of(r, "id") != Some(id.as_str())))?;
    Ok(json!({"removed": true}))
}

fn list(s: &mut Session, _: &Value) -> Result<Value> {
    s.trips_follow_mode();
    let mut rolls: Vec<&Value> = s.trips.items(Doc::Rolls).iter().collect();
    let when = |r: &Value| r.get("loadedMs").or(r.get("createdMs")).and_then(Value::as_i64).unwrap_or(0);
    rolls.sort_by_key(|r| std::cmp::Reverse(when(r)));
    Ok(json!({"rolls": rolls.into_iter().map(|r| answer(s, r, false)).collect::<Vec<_>>()}))
}

fn get(s: &mut Session, p: &Value) -> Result<Value> {
    s.trips_follow_mode();
    get_answer(s, roll_id(p, "roll.get")?)
}

/// The frame fields `p` gives into `f` (add and update): `null` clears.
fn frame_fields(f: &mut Map<String, Value>, p: &Value, c: &str) -> Result<()> {
    for (k, lo, hi) in [("aperture", 0.1, 1000.0), ("shutter", 1e-6, 1e6), ("ev", -30.0, 40.0), ("focal", 0.1, 10_000.0)] {
        if let Some(v) = num(p, k, lo, hi, c)? {
            put(f, k, v.map(Value::from));
        }
    }
    if let Some(v) = speed(p, "iso", c)? {
        put(f, "iso", v.map(Value::from));
    }
    for (k, max) in [("lens", NAME_MAX), ("note", TEXT_MAX)] {
        if let Some(v) = text(p, k, max, c)? {
            put(f, k, v.map(Value::from));
        }
    }
    match (num(p, "lat", -90.0, 90.0, c)?, num(p, "lon", -180.0, 180.0, c)?) {
        (None, None) => {}
        (Some(Some(la)), Some(Some(lo))) => {
            put(f, "lat", Some(json!(la)));
            put(f, "lon", Some(json!(lo)));
        }
        (Some(None), Some(None)) => {
            put(f, "lat", None);
            put(f, "lon", None);
        }
        _ => return Err(bad(c, "`lat` and `lon` come together (both null clear the place)")),
    }
    if let Some(t) = str_param(p, "time") {
        let t = chrono::DateTime::parse_from_rfc3339(t)
            .map_err(|_| bad(c, format!("`time` is an RFC 3339 time (2026-12-08T14:05:00+01:00), not `{t}`")))?;
        put(f, "tMs", Some(json!(t.timestamp_millis())));
        put(f, "tz", Some(json!(t.offset().local_minus_utc() / 60)));
    }
    Ok(())
}

fn frame_add(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "roll.frame.add";
    let id = roll_id(p, C)?.to_string();
    let r = s.roll_item(&id)?;
    let frames = frames_of(r);
    if frames.len() >= FRAMES_MAX {
        return Err(EngineError::Other(format!("limit: at most {FRAMES_MAX} frames a roll")));
    }
    let n = frames.iter().filter_map(|f| f.get("n").and_then(Value::as_u64)).max().unwrap_or(0).saturating_add(1);
    let mut f = Map::new();
    f.insert("n".into(), json!(n));
    f.insert("tMs".into(), json!(now_ms()));
    if let Some(tz) = p.get("tz").and_then(Value::as_i64).filter(|m| m.abs() <= 18 * 60) {
        f.insert("tz".into(), json!(tz));
    }
    if bool_or(p, "carry", false)
        && let Some(last) = frames.last()
    {
        for k in CARRIED {
            if let Some(v) = last.get(k) {
                f.insert(k.into(), v.clone());
            }
        }
    }
    frame_fields(&mut f, p, C)?;
    let frame = Value::Object(f);
    if !store::frame_ok(&frame) {
        return Err(bad(C, "a frame's numbers are out of range"));
    }
    let logged = frames.len() + 1;
    s.change_roll(&id, |r| match r.get_mut("framesLog").and_then(Value::as_array_mut) {
        Some(a) => a.push(frame),
        None => {
            r.insert("framesLog".into(), json!([frame]));
        }
    })?;
    Ok(json!({"frame": n, "logged": logged}))
}

/// Frame `n` of roll `id`, changed by `f` (`None` removes it). Refused when the roll has no such frame.
fn change_frame(s: &mut Session, id: &str, n: u64, c: &str, f: impl FnOnce(&mut Map<String, Value>) -> Result<bool>) -> Result<()> {
    let r = s.roll_item(id)?;
    let mut frames: Vec<Value> = r.get("framesLog").and_then(Value::as_array).cloned().unwrap_or_default();
    let at = frames.iter().position(|x| x.get("n").and_then(Value::as_u64) == Some(n)).ok_or_else(|| bad(c, format!("the roll has no frame {n}")))?;
    let keep = match frames.get_mut(at).and_then(Value::as_object_mut) {
        Some(o) => f(o)?,
        None => false,
    };
    if keep {
        if !frames.get(at).is_some_and(store::frame_ok) {
            return Err(bad(c, "a frame's numbers are out of range"));
        }
    } else {
        frames.remove(at);
    }
    s.change_roll(id, |r| {
        r.insert("framesLog".into(), Value::Array(frames));
    })
}

fn frame_n(p: &Value, c: &str) -> Result<u64> {
    p.get("frame").and_then(Value::as_u64).ok_or_else(|| bad(c, "`frame` is a frame number"))
}

fn frame_update(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "roll.frame.update";
    let (id, n) = (roll_id(p, C)?.to_string(), frame_n(p, C)?);
    change_frame(s, &id, n, C, |f| frame_fields(f, p, C).map(|()| true))?;
    let frame = frames_of(s.roll_item(&id)?).into_iter().find(|f| f.get("n").and_then(Value::as_u64) == Some(n)).cloned();
    Ok(json!({"frame": frame}))
}

fn frame_delete(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "roll.frame.delete";
    let (id, n) = (roll_id(p, C)?.to_string(), frame_n(p, C)?);
    change_frame(s, &id, n, C, |_| Ok(false))?;
    Ok(json!({"removed": true}))
}

/// The top-level folder the rolls' albums go in (`None`: there is none yet).
fn rolls_folder(s: &Session) -> Option<AlbumId> {
    s.catalog.albums().find(|a| a.folder && a.parent.is_none() && !a.hidden && a.name == FOLDER).map(|a| a.id)
}

fn add_photos(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "roll.addPhotos";
    s.trips_follow_mode();
    let id = roll_id(p, C)?.to_string();
    let r = s.roll_item(&id)?;
    let ids = super::photo_ids(p, C)?.ok_or_else(|| bad(C, "missing `ids`"))?;
    let name = str_of(r, "name").filter(|n| !n.trim().is_empty()).unwrap_or("Film roll").to_string();
    let mut seen = HashSet::new();
    let photos: Vec<PhotoId> =
        ids.into_iter().filter(|i| s.catalog.photo(*i).is_some_and(|ph| !ph.local && !ph.deleted) && seen.insert(*i)).collect();
    if photos.is_empty() {
        return Err(bad(C, "no photos of the library to add (Local photos stay out of albums)"));
    }
    let (added, album) = match s.roll_album(r) {
        Some(a) => {
            let out = s.execute("album.addPhotos", &json!({"id": a.0, "ids": photos.iter().map(|i| i.0).collect::<Vec<_>>()}))?;
            (out.get("added").and_then(Value::as_u64).unwrap_or(0) as usize, a)
        }
        None => {
            let mut ops = Vec::new();
            let folder = match rolls_folder(s) {
                Some(f) => f,
                None => {
                    let f = s.catalog.alloc_album_id();
                    ops.push(Op::AddAlbum { album: Album { folder: true, ..Album::new(f, FOLDER) } });
                    f
                }
            };
            let a = s.catalog.alloc_album_id();
            let n = photos.len();
            ops.push(Op::AddAlbum { album: Album { parent: Some(folder), cover: photos.first().copied(), photos, ..Album::new(a, name) } });
            s.commit("New Album", Op::Batch { ops })?;
            let link = s.album_ref(a)?;
            s.change_roll(&id, |r| {
                r.insert("albums".into(), json!([link]));
            })?;
            (n, a)
        }
    };
    if added > 0 && rank(status_of(s.roll_item(&id)?)) < rank("scanned") {
        s.change_roll(&id, |r| set_status(r, "scanned"))?;
    }
    Ok(json!({"added": added, "album": album.0, "roll": get_answer(s, &id)?}))
}

/// The camera fields of a photo to set: `None` leaves one as it is; `Some(None)` clears it.
#[derive(Default)]
pub(crate) struct Shot {
    pub camera: Option<String>,
    pub lens: Option<String>,
    pub focal: Option<Option<f32>>,
    pub aperture: Option<Option<f32>>,
    /// Seconds.
    pub shutter: Option<Option<f64>>,
    pub iso: Option<Option<u32>>,
}

/// The camera fields `p` gives (`photo.setMeta`): camera and lens as text (null or blank clears), focal (mm), aperture
/// (f-number), shutter (seconds) and iso as numbers (null clears).
pub(crate) fn shot_param(p: &Value, c: &str) -> Result<Shot> {
    let f32_of = |v: Option<Option<f64>>| v.map(|v| v.map(|x| x as f32));
    Ok(Shot {
        camera: text(p, "camera", NAME_MAX, c)?.map(Option::unwrap_or_default),
        lens: text(p, "lens", NAME_MAX, c)?.map(Option::unwrap_or_default),
        focal: f32_of(num(p, "focal", 0.1, 10_000.0, c)?),
        aperture: f32_of(num(p, "aperture", 0.1, 1000.0, c)?),
        shutter: num(p, "shutter", 1e-6, 1e6, c)?,
        iso: speed(p, "iso", c)?.map(|v| v.and_then(|n| u32::try_from(n).ok())),
    })
}

/// `shot` into `m`. A new camera replaces the details of the file's own (its maker, serial number, flash and exposure
/// bias belong to the camera that made the file: a scanner or a phone, for a film scan), and a new lens its maker.
pub(crate) fn set_shot(m: &mut Meta, shot: &Shot) {
    if let Some(c) = &shot.camera {
        m.camera = c.clone();
        let make = lightcraft_catalog::camera_make_model(c).0.to_string();
        m.edit_details(|d| {
            d.make = make;
            d.serial_number.clear();
            d.flash = None;
            d.exposure_bias = None;
        });
    }
    if let Some(l) = &shot.lens {
        m.lens = l.clone();
        m.edit_details(|d| d.lens_make.clear());
    }
    if let Some(f) = shot.focal {
        m.focal_mm = f;
    }
    if let Some(a) = shot.aperture {
        m.aperture = a;
    }
    if let Some(i) = shot.iso {
        m.iso = i;
    }
    if let Some(t) = shot.shutter {
        m.shutter = t.and_then(lightcraft_meta::format_exposure_time).unwrap_or_default();
        m.edit_details(|d| d.exposure_time = t);
    }
}

/// The capture time of a frame logged at `ms` (UTC) in a zone `tz` minutes east of UTC, as a catalog keeps it.
fn local_iso(ms: i64, tz: i64) -> Option<String> {
    let off = chrono::FixedOffset::east_opt(i32::try_from(tz.checked_mul(60)?).ok()?)?;
    Some(chrono::DateTime::from_timestamp_millis(ms)?.with_timezone(&off).format("%Y-%m-%dT%H:%M:%S%:z").to_string())
}

/// Roll `r`'s scans, each with the frame it takes: photo `i` (in the album's order) takes the `i + offset`-th frame logged.
fn matched<'a>(s: &Session, r: &'a Value, offset: i64) -> Vec<(PhotoId, Option<&'a Map<String, Value>>)> {
    let frames = frames_of(r);
    s.roll_photos(r)
        .into_iter()
        .enumerate()
        .map(|(i, ph)| {
            let j = i64::try_from(i).unwrap_or(i64::MAX).saturating_add(offset);
            (ph, usize::try_from(j).ok().and_then(|j| frames.get(j).copied()))
        })
        .collect()
}

fn offset_param(p: &Value, c: &str) -> Result<i64> {
    match p.get("offset") {
        None | Some(Value::Null) => Ok(0),
        Some(v) => v
            .as_i64()
            .filter(|o| o.unsigned_abs() <= FRAMES_MAX as u64)
            .ok_or_else(|| bad(c, format!("`offset` is a whole number of frames, at most {FRAMES_MAX} either way"))),
    }
}

fn match_frames(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "roll.match";
    s.trips_follow_mode();
    let offset = offset_param(p, C)?;
    let r = s.roll_item(roll_id(p, C)?)?;
    let rows = matched(s, r, offset);
    let used: HashSet<u64> = rows.iter().filter_map(|(_, f)| f.and_then(|f| f.get("n")?.as_u64())).collect();
    let unmatched: Vec<u64> = frames_of(r).iter().filter_map(|f| f.get("n")?.as_u64()).filter(|n| !used.contains(n)).collect();
    let rows: Vec<Value> = rows.iter().map(|(ph, f)| json!({"photo": ph.0, "frame": f.and_then(|f| f.get("n").cloned())})).collect();
    Ok(json!({"offset": offset, "rows": rows, "unmatchedFrames": unmatched}))
}

fn apply(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "roll.apply";
    s.trips_follow_mode();
    let offset = offset_param(p, C)?;
    let id = roll_id(p, C)?.to_string();
    let r = s.roll_item(&id)?;
    if !readable(r) {
        return Err(EngineError::Other("this roll was saved by a newer version of the app: update it to use the roll".into()));
    }
    let stock = str_of(r, "stock").map(str::trim).filter(|x| !x.is_empty()).map(str::to_string);
    let camera = str_of(r, "camera").map(str::trim).filter(|x| !x.is_empty()).map(str::to_string);
    let roll_lens = r.get("lenses").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str).map(str::to_string);
    let speed = r.get("shotAt").or(r.get("iso")).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
    let mut ops = Vec::new();
    let mut matched_n = 0usize;
    for (ph, frame) in matched(s, r, offset) {
        let Some(photo) = s.catalog.photo(ph) else { continue };
        let fnum = |k: &str| frame.and_then(|f| f.get(k)).and_then(Value::as_f64);
        let ftext = |k: &str| frame.and_then(|f| f.get(k)).and_then(Value::as_str).map(str::trim).filter(|x| !x.is_empty()).map(str::to_string);
        let mut m = photo.meta.clone();
        let shot = Shot {
            camera: camera.clone(),
            lens: ftext("lens").or_else(|| roll_lens.clone()),
            focal: fnum("focal").map(|f| Some(f as f32)),
            aperture: fnum("aperture").map(|a| Some(a as f32)),
            shutter: fnum("shutter").map(Some),
            iso: frame.and_then(|f| f.get("iso")).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).or(speed).map(Some),
        };
        set_shot(&mut m, &shot);
        if let (Some(la), Some(lo)) = (fnum("lat"), fnum("lon")) {
            m.gps = Some((la, lo));
        }
        if let Some(k) = &stock {
            m.set_film_stock(k);
        }
        if let Some(note) = ftext("note")
            && m.caption.trim().is_empty()
        {
            m.caption = note;
        }
        if m != photo.meta {
            ops.push(Op::SetMeta { id: ph, meta: Box::new(m) });
        }
        if let Some(f) = frame {
            matched_n += 1;
            let when = f.get("tMs").and_then(Value::as_i64).and_then(|ms| local_iso(ms, f.get("tz").and_then(Value::as_i64).unwrap_or(0)));
            if let Some(when) = when
                && photo.captured.as_deref() != Some(when.as_str())
            {
                ops.push(Op::SetCaptured { id: ph, captured: Some(when) });
            }
        }
    }
    let changed: HashSet<PhotoId> = ops
        .iter()
        .filter_map(|o| match o {
            Op::SetMeta { id, .. } | Op::SetCaptured { id, .. } => Some(*id),
            _ => None,
        })
        .collect();
    if !ops.is_empty() {
        s.commit("Apply Roll Notes", Op::Batch { ops })?;
    }
    let now = now_ms();
    s.change_roll(&id, |r| {
        r.insert("appliedMs".into(), json!(now));
        r.insert("appliedOffset".into(), json!(offset));
    })?;
    Ok(json!({"changed": changed.len(), "matched": matched_n}))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(query "roll.create", "Load Film Roll", [], None,
            "{name? (the stock's), stock?, iso? (box speed), shotAt? (the speed it is exposed at; the box speed), format? (\"35mm\"), camera?, lenses?: [name], frames? (36), note?, dev?: {..}, loadedMs?} → as roll.get. A roll of the shared `rolls` document, loaded now. Refused with `limit: …` past 1000 rolls. Not an undo step",
            always, create),
        cmd!(query "roll.update", "Edit Film Roll", [], None,
            "{roll, name?, stock?, iso?, shotAt?, format?, camera?, lenses?, frames?, note?, status?: loaded|finished|developing|developed|scanned (notes when it got there as <status>Ms, and when a step it skips got there with the same moment, and forgets the steps after it), dev?: {developer?, dilution?, minutes?, tempC?, lab?, notes?, ..} | null, loadedMs?} → as roll.get. Only what is given changes; null clears",
            always, update),
        cmd!(query "roll.delete", "Delete Film Roll", [], None,
            "{roll} → {removed: true}: the roll and its logged frames, on this device and, through the sync, the others. Its album and scans stay. Not an undo step: ask first",
            always, delete),
        cmd!(query "roll.list", "Film Rolls", [], None,
            "{} → {rolls: [{id, name, createdMs, stock, iso, shotAt, format, camera, lenses, frames, status, loadedMs, finishedMs?, developingMs?, developedMs?, scannedMs?, appliedMs?, dev?, note?, logged: frames logged, scanned: scans in its album, lastMs: the last frame's time | null, cover: photo id | null (its first scan), album: album id | null, unreadable}]}, the latest loaded first. unreadable: saved by a newer version (kept, not read)",
            always, list),
        cmd!(query "roll.get", "Film Roll", [], None,
            "{roll} → as a roll.list row, with framesLog: [{n, tMs, tz?: minutes east of UTC, aperture?, shutter?: seconds, iso?, ev?, lens?, focal?: mm, note?, lat?, lon?}] by number and photos: [photo id] (its scans, in the album's order)",
            always, get),
        cmd!(query "roll.frame.add", "Log Frame", [], None,
            "{roll, aperture?, shutter?: seconds, iso?, ev?, lens?, focal?: mm, note?, lat?, lon? (together), time?: RFC 3339 (now), tz?: minutes east of UTC (with no time), carry?: bool (what is not given of aperture, shutter, iso, lens and focal comes from the last frame)} → {frame: its number (the last one's plus one), logged: n}. Refused with `limit: …` past 250 frames",
            always, frame_add),
        cmd!(query "roll.frame.update", "Edit Logged Frame", [], None,
            "{roll, frame: n, aperture?, shutter?, iso?, ev?, lens?, focal?, note?, lat?, lon? (both null clear the place), time?} → {frame}; null clears",
            always, frame_update),
        cmd!(query "roll.frame.delete", "Delete Logged Frame", [], None,
            "{roll, frame: n} → {removed: true}. The other frames keep their numbers (they are the camera's counter)",
            always, frame_delete),
        cmd!(
            "roll.addPhotos",
            "Add Scans to Film Roll",
            [],
            None,
            "{roll, ids: [photo id]} → {added, album: album id, roll: as roll.get}: the scans join the album the roll links, made the first time in the folder \"Film rolls\" (Local photos left out). A roll not yet scanned is now. One undo step for the album",
            always,
            add_photos
        ),
        cmd!(query "roll.match", "Match Frames to Scans", [], None,
            "{roll, offset? (0)} → {offset, rows: [{photo, frame: n | null}], unmatchedFrames: [n]}: the scans in the album's order, scan i with the (i + offset)-th frame logged; what roll.apply would write to",
            always, match_frames),
        cmd!(
            "roll.apply",
            "Apply Roll Notes to Scans",
            [],
            None,
            "{roll, offset? (0)} → {changed, matched}: each scan gets, as roll.match pairs them, its frame's time (capture time), aperture, shutter, focal length, lens, ISO (the frame's, else the speed the roll was shot at), place and note (as the caption when it has none), and every scan the roll's camera, first lens and film stock (photo.setMeta's filmStock). One undo step",
            always,
            apply
        ),
    ]
}
