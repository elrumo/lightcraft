//! `activity.list` / `activity.cancel` / `activity.external`: the background tasks in flight (see [`crate::activity`]), and
//! `activity.pause` / `activity.stop` / `activity.resume` for the work the device does by itself (see [`crate::work`]).

use serde_json::{Value, json};

use super::{CommandSpec, always, bad, cmd};
use crate::activity::{Cancel, Unit};
use crate::prep::PREP_STOP_WARNING;
use crate::{Result, Session};

/// Most rows an app may hold at once through `activity.external` (it reports few things).
const MAX_EXTERNAL: usize = 8;

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            query "activity.list",
            "Background Tasks",
            [],
            None,
            "{} → {tasks: [{id, kind, label, done, total, unit: count|bytes|percent, detail, cancellable, cancelling, queued, rate, etaMs, ratePerMin, ageMs, photo?, waiting, place, lane, work?}], held: [{work, kind, label, state: paused|stopped|server, done, total}]} — the long-running tasks in flight (imports, exports, preview builds, downloads, finding people…), oldest first, then those waiting in line for a task of their lane (waiting: true, place: 1 = next in its lane, lane: previews; done and total 0); total 0 = not known yet; photo = the id of the photo it works on (AI Remove, Denoise, Expand, depth), when it is on one; work = the device's own work it belongs to, which activity.pause and activity.stop take. held = that work while it is paused or stopped (activity.resume starts it again), or `server`: finding people is the sync server's and it doesn't answer, so this device waits for it (faces.place)",

            always,
            |s, _| Ok(json!({"tasks": s.activity.list(), "held": s.held_work()}))
        ),
        cmd!(
            "activity.cancel",
            "Cancel Background Task",
            [],
            None,
            "{id} | {all: true} → {cancelled: n, warnings?} — ask a task (or every cancellable task) to stop; it stops at its next file or photo (a preview build also stops between a photo's own previews). A task waiting in line is taken out of it and never runs; all also empties the line. An unknown id (it may have just finished) or a task that can't be cancelled is an error. If a stop could not be saved, background preparation may resume when the library reopens",
            always,
            |s, p| {
                const C: &str = "activity.cancel";
                let (cancelled, warned) = if p.get("all").and_then(Value::as_bool) == Some(true) {
                    let cancelled = s.activity.cancel_all();
                    let stop_failed_to_save = s.record_prep_cancellation().is_some();
                    (cancelled, cancelled > 0 && stop_failed_to_save)
                } else {
                    let id = p.get("id").and_then(Value::as_u64).ok_or_else(|| bad(C, "id or all"))?;
                    s.activity.cancel(id).map_err(|e| bad(C, e))?;
                    (1, s.record_prep_cancellation() == Some(id))
                };
                let mut result = json!({"cancelled": cancelled});
                if warned {
                    result["warnings"] = json!([PREP_STOP_WARNING]);
                }
                Ok(result)
            }
        ),
        cmd!(
            "activity.pause",
            "Pause Background Work",
            [],
            None,
            "{id} | {work: people|index|previews|focus|smartPreviews|rebuildPreviews|helper:<part>} → {held} — pause the device's own work: finding people, indexing photos, preparing previews, reading focus points, bringing smart previews up to date, or a kind of work it does for its server (helper:search|text|faces|sensitive|previews); or Rebuild Previews (sync.rebuildPreviews). It ends after the photos in hand, keeps everything it found and stays paused, after a restart too, until activity.resume. A task that isn't such work (no `work` in activity.list) is an error",
            always,
            |s, p| {
                const C: &str = "activity.pause";
                let work = work_param(s, p, C)?.ok_or_else(|| bad(C, "this task can't be paused"))?;
                s.work_hold(&work, false).map_err(|e| bad(C, e))?;
                Ok(json!({"held": s.held_work()}))
            }
        ),
        cmd!(
            "activity.stop",
            "Stop Background Work",
            [],
            None,
            "{id} | {work} → {held} — as activity.pause, but meant to last: the work is listed as stopped and nothing starts it but the person (activity.resume, or asking for it: vision.index, faces.enable). Work done for the server is given back to it (vision.setHelper without the part), and Rebuild Previews is over, its photos forgotten. With the id of any other task it is activity.cancel",
            always,
            |s, p| {
                const C: &str = "activity.stop";
                match work_param(s, p, C)? {
                    Some(work) => s.work_hold(&work, true).map_err(|e| bad(C, e))?,
                    None => s.activity.cancel(p.get("id").and_then(Value::as_u64).unwrap_or_default()).map_err(|e| bad(C, e))?,
                }
                Ok(json!({"held": s.held_work()}))
            }
        ),
        cmd!(
            "activity.resume",
            "Resume Background Work",
            [],
            None,
            "{work} → {held} — take up work that was paused, or start work that was stopped, with the photos still missing. Nothing happens when it is neither",
            always,
            |s, p| {
                const C: &str = "activity.resume";
                let work = work_param(s, p, C)?.ok_or_else(|| bad(C, "missing `work`"))?;
                s.work_resume(&work).map_err(|e| bad(C, e))?;
                Ok(json!({"held": s.held_work()}))
            }
        ),
        cmd!(
            query "activity.external",
            "Report Background Task",
            [],
            None,
            "{action: start, label, cancellable?: bool, kind?: download|ai, unit?: percent|count, total?} → {id} | {action: progress, id, done, total?: 100} | {action: end, id}. A row in the activity stack for work the app does by itself: kind `download` (the default: a native frontend's Apple model download) or `ai` (its own models' work, such as selections it makes again); unit `percent` (the default, of 100) or `count` (`done` of `total` things, such as photos). The app watches `activity.list` for `cancelling` on its id and ends the row when it stops",
            always,
            |s, p| {
                const C: &str = "activity.external";
                let id_of = |p: &Value| p.get("id").and_then(Value::as_u64).ok_or_else(|| bad(C, "missing `id`"));
                match p.get("action").and_then(Value::as_str) {
                    Some("start") => {
                        if s.external_tasks.len() >= MAX_EXTERNAL {
                            return Err(bad(C, "too many tasks are reported at once"));
                        }
                        let label = p.get("label").and_then(Value::as_str).filter(|l| !l.is_empty()).ok_or_else(|| bad(C, "missing `label`"))?;
                        let cancel = if p.get("cancellable").and_then(Value::as_bool) == Some(true) { Cancel::Yes } else { Cancel::No };
                        let kind = match p.get("kind").and_then(Value::as_str) {
                            None | Some("download") => "download",
                            Some("ai") => "ai",
                            Some(k) => return Err(bad(C, format!("unknown kind `{k}` (download|ai)"))),
                        };
                        let unit = match p.get("unit").and_then(Value::as_str) {
                            None | Some("percent") => Unit::Percent,
                            Some("count") => Unit::Count,
                            Some(u) => return Err(bad(C, format!("unknown unit `{u}` (percent|count)"))),
                        };
                        let total = p.get("total").and_then(Value::as_u64).unwrap_or(if unit == Unit::Percent { 100 } else { 0 });
                        let guard = s.activity.start(kind, label, cancel);
                        guard.set_unit(unit);
                        guard.progress(0, total);
                        let id = guard.id();
                        s.external_tasks.insert(id, guard);
                        Ok(json!({"id": id}))
                    }
                    Some("progress") => {
                        let guard = s.external_tasks.get(&id_of(p)?).ok_or_else(|| bad(C, "no such task (it ended)"))?;
                        let done = p.get("done").and_then(Value::as_u64).unwrap_or(0);
                        guard.progress(done, p.get("total").and_then(Value::as_u64).unwrap_or(100));
                        if let Some(detail) = p.get("detail").and_then(Value::as_str) {
                            guard.detail(detail);
                        }
                        Ok(json!({}))
                    }
                    Some("end") => {
                        // (an end for a row that is already gone is fine: the app ended it twice, or the session restarted)
                        s.external_tasks.remove(&id_of(p)?);
                        Ok(json!({}))
                    }
                    _ => Err(bad(C, "`action` is start, progress or end")),
                }
            }
        ),
    ]
}

/// The work `p` names: by `work`, or by the `id` of its row (`None`: that row isn't the device's own work).
fn work_param(s: &Session, p: &Value, c: &str) -> Result<Option<String>> {
    if let Some(work) = p.get("work").and_then(Value::as_str) {
        return Ok(Some(work.to_string()));
    }
    let id = p.get("id").and_then(Value::as_u64).ok_or_else(|| bad(c, "id or work"))?;
    let task = s.activity.task(id).ok_or_else(|| bad(c, format!("no task {id}")))?;
    Ok(task.work.map(str::to_string))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::Session;
    use crate::activity::Cancel;

    /// A native frontend's own AI work counts what it is through (photos), under its own kind: not a download's percent
    /// (#908). An unknown kind or unit is refused.
    #[test]
    fn an_external_row_takes_a_kind_and_a_count() {
        let mut s = Session::new();
        let start = json!({"action": "start", "label": "Processing pasted AI edits", "kind": "ai", "unit": "count", "total": 3});
        let id = s.execute("activity.external", &start).unwrap()["id"].clone();
        s.execute("activity.external", &json!({"action": "progress", "id": id, "done": 1, "total": 3})).unwrap();
        let row = s.execute("activity.list", &json!({})).unwrap()["tasks"][0].clone();
        assert_eq!((&row["kind"], &row["unit"], &row["done"], &row["total"]), (&json!("ai"), &json!("count"), &json!(1), &json!(3)));
        let plain = s.execute("activity.external", &json!({"action": "start", "label": "Downloading"})).unwrap()["id"].clone();
        let rows = s.execute("activity.list", &json!({})).unwrap()["tasks"].clone();
        let row = rows.as_array().unwrap().iter().find(|r| r["id"] == plain).unwrap().clone();
        assert_eq!((&row["kind"], &row["unit"], &row["total"]), (&json!("download"), &json!("percent"), &json!(100)), "the default, as before");
        for bad in [json!({"action": "start", "label": "x", "kind": "export"}), json!({"action": "start", "label": "x", "unit": "bytes"})] {
            assert!(s.execute("activity.external", &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn list_and_cancel_through_execute() {
        let mut s = Session::new();
        let g = s.activity.start("export", "Exporting", Cancel::Yes);
        let r = s.execute("activity.list", &json!({})).unwrap();
        assert_eq!(r["tasks"][0]["kind"], "export");
        assert_eq!(r["tasks"][0]["cancellable"], true);
        let r = s.execute("activity.cancel", &json!({"id": g.id()})).unwrap();
        assert_eq!(r["cancelled"], 1);
        assert!(g.is_cancelled());
    }

    #[test]
    fn an_external_row_shows_progresses_is_cancelled_and_ends() {
        let mut s = Session::new();
        let id = s
            .execute("activity.external", &json!({"action": "start", "label": "Downloading Apple's selection model", "cancellable": true}))
            .unwrap()["id"]
            .as_u64()
            .unwrap();
        let row = |s: &mut Session| s.execute("activity.list", &json!({})).unwrap()["tasks"][0].clone();
        assert_eq!(
            (row(&mut s)["kind"].as_str(), row(&mut s)["unit"].as_str(), row(&mut s)["total"].as_u64()),
            (Some("download"), Some("percent"), Some(100))
        );
        s.execute("activity.external", &json!({"action": "progress", "id": id, "done": 40})).unwrap();
        assert_eq!(row(&mut s)["done"], 40);
        // ✕ in the stack: the app sees `cancelling` and stops
        s.execute("activity.cancel", &json!({"id": id})).unwrap();
        assert_eq!(row(&mut s)["cancelling"], true);
        s.execute("activity.external", &json!({"action": "end", "id": id})).unwrap();
        assert!(s.activity.list().is_empty());
        // ending again, or a row that never was, is not an error; progress on it is
        s.execute("activity.external", &json!({"action": "end", "id": id})).unwrap();
        assert!(s.execute("activity.external", &json!({"action": "progress", "id": id})).is_err());
    }

    #[test]
    fn external_rows_are_capped_and_need_a_label() {
        let mut s = Session::new();
        assert!(s.execute("activity.external", &json!({"action": "start"})).is_err());
        assert!(s.execute("activity.external", &json!({"action": "nonsense"})).is_err());
        for _ in 0..super::MAX_EXTERNAL {
            s.execute("activity.external", &json!({"action": "start", "label": "x"})).unwrap();
        }
        assert!(s.execute("activity.external", &json!({"action": "start", "label": "x"})).is_err());
        drop(s);
    }

    #[test]
    fn cancel_all_and_errors() {
        let mut s = Session::new();
        let (_a, _b) = (s.activity.start("export", "E", Cancel::Yes), s.activity.start("faces", "F", Cancel::No));
        assert_eq!(s.execute("activity.cancel", &json!({"all": true})).unwrap()["cancelled"], 1);
        assert!(s.execute("activity.cancel", &json!({"id": 999})).is_err());
        assert!(s.execute("activity.cancel", &json!({})).is_err());
    }
}
