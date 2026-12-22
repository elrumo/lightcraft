//! Film rolls: the shared document `rolls` (the commands are `roll.*`, [`crate::cmd`]), kept and synced with the trips'
//! machinery ([`crate::trips`], [`crate::trips::Doc::Rolls`]): its own file in the library (`rolls.json`), merged item by
//! item and field by field with a server, one record per roll through iCloud and a cloud folder.
//!
//! ```text
//! roll  {id: "r…", name, createdMs, stock, iso, shotAt, format, camera, lenses: [name], frames: n, status,
//!        loadedMs, finishedMs?, developingMs?, developedMs?, scannedMs?, appliedMs?, albums: [album reference],
//!        dev?: {developer?, dilution?, minutes?, tempC?, lab?, notes?, …}, note?, framesLog: [frame]}
//! frame {n, tMs, tz?: minutes east of UTC, aperture?, shutter?: seconds, iso?, ev?, lens?, focal?, note?, lat?, lon?}
//! ```
//!
//! `iso` is the film's box speed and `shotAt` the speed it is exposed at (a push or a pull when they differ). A roll's
//! scans are the photos of the album it links (`albums`, at most one, an album reference as a trip keeps them, so the
//! scans also show as an album); `roll.addPhotos` makes that album the first time. Its frames are a list in the roll:
//! a roll is shot with one camera, so two devices logging frames of the same roll at once is not a case to merge
//! (the newer list wins, as for any list field).
//!
//! What is read is hostile until checked, as for the trips: a roll whose id, types or sizes are wrong is left out with a
//! log line and the others are kept; fields this build doesn't know are kept; a roll of a newer `fmt` is kept as it is
//! and listed as unreadable.

use serde_json::{Map, Value};

use crate::trips::{absent, id_ok, list_of, readable_fmt, short};

/// The shared document's name, and where the library keeps it.
pub const DOC: &str = "rolls";
pub const FILE: &str = "rolls.json";
/// A new roll is refused past this many.
pub const ROLLS_LIMIT: usize = 1000;
/// Frames logged on one roll at most (a bulk-loaded half-frame roll stays under it).
pub const FRAMES_MAX: usize = 250;
/// A roll's life, in order.
pub const STATUSES: [&str; 5] = ["loaded", "finished", "developing", "developed", "scanned"];
/// A name, a stock, a camera, a lens or a format at most, in characters.
pub const NAME_MAX: usize = 200;
/// A note at most, in characters.
pub const TEXT_MAX: usize = 4000;
/// The development notes' fields at most, and their size as JSON at most.
pub const DEV_KEYS_MAX: usize = 24;
pub const DEV_BYTES_MAX: usize = 8 << 10;
/// A film speed at most (no film is faster; a hostile number is not a speed).
pub const ISO_MAX: u64 = 100_000;
/// A frame number at most (a counter, not an index: a roll may be bulk loaded past 36).
const FRAME_N_MAX: u64 = 10_000;

/// Can roll item `v` be kept? `Ok(true)`: one this build reads; `Ok(false)`: of a newer format, kept as it is; `Err`: why not.
pub(crate) fn check_roll(v: &Value) -> std::result::Result<bool, &'static str> {
    let o = v.as_object().ok_or("not an object")?;
    o.get("id").and_then(Value::as_str).filter(|i| id_ok(i, 'r')).ok_or("no id")?;
    if !readable_fmt(o)? {
        return Ok(false);
    }
    if !short(o.get("name"), NAME_MAX) || o.get("createdMs").and_then(Value::as_i64).is_none() {
        return Err("no name or createdMs");
    }
    let text = |k: &str, max: usize| absent(o.get(k)) || short(o.get(k), max);
    if !["stock", "format", "camera", "status"].iter().all(|k| text(k, NAME_MAX)) || !text("note", TEXT_MAX) {
        return Err("a text that isn't one");
    }
    let speed = |k: &str| absent(o.get(k)) || o.get(k).and_then(Value::as_u64).is_some_and(|n| n <= ISO_MAX);
    let frames_ok = absent(o.get("frames")) || o.get("frames").and_then(Value::as_u64).is_some_and(|n| n <= FRAMES_MAX as u64);
    let times_ok = ["loadedMs", "finishedMs", "developingMs", "developedMs", "scannedMs", "appliedMs"]
        .iter()
        .all(|k| absent(o.get(*k)) || o.get(*k).and_then(Value::as_i64).is_some());
    if !speed("iso") || !speed("shotAt") || !frames_ok || !times_ok {
        return Err("a speed, count or time that isn't one");
    }
    let lenses_ok = list_of(o.get("lenses"), |l| short(Some(l), NAME_MAX));
    let albums_ok = match o.get("albums") {
        None | Some(Value::Null) => true,
        Some(Value::Array(a)) => a.len() <= 1 && a.iter().all(|r| short(Some(r), 80)),
        Some(_) => false,
    };
    if !lenses_ok || !albums_ok || !dev_ok(o.get("dev")) {
        return Err("a list or development notes that aren't ones");
    }
    match o.get("framesLog") {
        None | Some(Value::Null) => {}
        Some(Value::Array(a)) if a.len() <= FRAMES_MAX => {
            if !a.iter().all(frame_ok) {
                return Err("a frame that isn't one");
            }
        }
        Some(_) => return Err("framesLog isn't a list of frames"),
    }
    Ok(true)
}

/// Development notes: an object of at most [`DEV_KEYS_MAX`] texts (each [`NAME_MAX`]; `notes` [`TEXT_MAX`]) and finite
/// numbers, [`DEV_BYTES_MAX`] as JSON at most.
pub(crate) fn dev_ok(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => true,
        Some(Value::Object(o)) => {
            o.len() <= DEV_KEYS_MAX
                && serde_json::to_vec(o).is_ok_and(|b| b.len() <= DEV_BYTES_MAX)
                && o.iter().all(|(k, x)| match x {
                    Value::String(s) => s.chars().count() <= if k == "notes" { TEXT_MAX } else { NAME_MAX },
                    Value::Number(n) => n.as_f64().is_some_and(f64::is_finite),
                    Value::Null | Value::Bool(_) => true,
                    _ => false,
                })
        }
        Some(_) => false,
    }
}

/// A logged frame: a number and a time, and what is known of it.
pub(crate) fn frame_ok(v: &Value) -> bool {
    let Some(o) = v.as_object() else { return false };
    let n_ok = o.get("n").and_then(Value::as_u64).is_some_and(|n| (1..=FRAME_N_MAX).contains(&n));
    let num = |k: &str, lo: f64, hi: f64| absent(o.get(k)) || o.get(k).and_then(Value::as_f64).is_some_and(|x| (lo..=hi).contains(&x));
    let place_ok = match (absent(o.get("lat")), absent(o.get("lon"))) {
        (true, true) => true,
        (false, false) => num("lat", -90.0, 90.0) && num("lon", -180.0, 180.0),
        _ => false,
    };
    n_ok && o.get("tMs").and_then(Value::as_i64).is_some()
        && num("tz", -18.0 * 60.0, 18.0 * 60.0)
        && num("aperture", 0.1, 1000.0)
        && num("shutter", 1e-6, 1e6)
        && num("iso", 1.0, ISO_MAX as f64)
        && num("ev", -30.0, 40.0)
        && num("focal", 0.1, 10_000.0)
        && place_ok
        && (absent(o.get("lens")) || short(o.get("lens"), NAME_MAX))
        && (absent(o.get("note")) || short(o.get("note"), TEXT_MAX))
}

/// A roll's status (one this build doesn't know reads as `loaded`).
pub(crate) fn status_of(r: &Value) -> &'static str {
    let s = r.get("status").and_then(Value::as_str).unwrap_or("loaded");
    STATUSES.iter().copied().find(|x| *x == s).unwrap_or("loaded")
}

/// Where status `s` stands in a roll's life.
pub(crate) fn rank(s: &str) -> usize {
    STATUSES.iter().position(|x| *x == s).unwrap_or(0)
}

/// A roll's frames as stored, by number.
pub(crate) fn frames_of(r: &Value) -> Vec<&Map<String, Value>> {
    let mut f: Vec<&Map<String, Value>> =
        r.get("framesLog").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_object).collect()).unwrap_or_default();
    f.sort_by_key(|f| f.get("n").and_then(Value::as_u64).unwrap_or(0));
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn roll() -> Value {
        json!({"id": "r0123456789abcdef", "name": "Summer", "createdMs": 1, "stock": "Portra 400", "iso": 400, "shotAt": 800,
               "format": "35mm", "camera": "Nikon FM2", "lenses": ["50mm f/1.8"], "frames": 36, "status": "developing",
               "loadedMs": 1, "albums": ["a:3"], "dev": {"developer": "HC-110", "dilution": "B", "minutes": 7.5, "tempC": 20},
               "framesLog": [{"n": 1, "tMs": 5, "tz": 60, "aperture": 8.0, "shutter": 0.004, "lat": 46.0, "lon": 7.0, "note": "Lake"}]})
    }

    fn with(v: &Value, k: &str, x: Value) -> Value {
        let mut v = v.clone();
        v[k] = x;
        v
    }

    #[test]
    fn rolls_from_elsewhere_are_checked_item_by_item() {
        let good = roll();
        assert_eq!(check_roll(&good), Ok(true));
        assert_eq!(check_roll(&json!({"id": "rA", "name": "", "createdMs": 0})), Ok(true), "a lean roll");
        assert_eq!(check_roll(&with(&good, "future", json!([1]))), Ok(true), "fields this build doesn't know are kept");
        assert_eq!(check_roll(&json!({"id": "r9", "fmt": 2, "name": 5})), Ok(false), "a newer format is kept unread");
        let frame = |k: &str, x: Value| with(&good, "framesLog", json!([with(&good["framesLog"][0], k, x)]));
        let bad = [
            with(&good, "id", json!("t0123")),
            with(&good, "id", json!("r/../x")),
            with(&good, "name", json!(1)),
            with(&good, "iso", json!(-400)),
            with(&good, "iso", json!(ISO_MAX + 1)),
            with(&good, "shotAt", json!("800")),
            with(&good, "frames", json!(FRAMES_MAX + 1)),
            with(&good, "loadedMs", json!("now")),
            with(&good, "albums", json!(["a:1", "a:2"])),
            with(&good, "lenses", json!([5])),
            with(&good, "dev", json!("HC-110")),
            with(&good, "dev", json!({"minutes": [7]})),
            with(&good, "dev", json!({"notes": "x".repeat(TEXT_MAX + 1)})),
            with(&good, "framesLog", json!({"n": 1})),
            with(&good, "framesLog", json!(vec![good["framesLog"][0].clone(); FRAMES_MAX + 1])),
            frame("n", json!(0)),
            frame("tMs", json!(null)),
            frame("aperture", json!(0.0)),
            frame("shutter", json!(-1.0)),
            frame("lat", json!(91.0)),
            frame("lon", json!(null)),
            frame("note", json!(["x"])),
            json!("a roll"),
        ];
        for v in &bad {
            assert!(check_roll(v).is_err(), "{}", v.to_string().chars().take(200).collect::<String>());
        }
    }

    #[test]
    fn a_status_this_build_doesnt_know_reads_as_loaded() {
        assert_eq!(status_of(&roll()), "developing");
        assert_eq!(status_of(&with(&roll(), "status", json!("archived"))), "loaded");
        assert!(rank("scanned") > rank("developed") && rank("finished") > rank("loaded"));
    }
}
