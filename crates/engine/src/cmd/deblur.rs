//! Deblur's commands ([`crate::deblur`]).

use lightcraft_develop::{Deblur, DeblurKind, MAX_DEBLUR};
use lightcraft_geom::Point;
use serde_json::{Value, json};

use super::masks::{SPOT_SIZE, bitmap_selection, optional_index};
use super::{CommandSpec, always, bad, bool_or, cmd, f64_or, has_active, ok, str_param};
use crate::deblur::{STEP, area_of, model_of};
use crate::{PhotoId, Result, Session};

fn kind_param(p: &Value, c: &str) -> Result<Option<DeblurKind>> {
    let Some(k) = str_param(p, "kind") else { return Ok(None) };
    DeblurKind::from_id(k).map(Some).ok_or_else(|| bad(c, format!("unknown kind `{k}` (focus, shake)")))
}

fn active(s: &Session, c: &str) -> Result<PhotoId> {
    s.active().ok_or_else(|| bad(c, "no active photo"))
}

fn areas(s: &Session) -> usize {
    s.active().and_then(|id| s.develop_of(id)).map_or(0, |d| d.deblur.len())
}

/// `index` from the params, else the selected area.
fn area_index(s: &Session, p: &Value, c: &str) -> Result<usize> {
    let i = optional_index(p, "index", c)?.or(s.active_deblur).ok_or_else(|| bad(c, "no area selected (give `index`)"))?;
    if i < areas(s) { Ok(i) } else { Err(bad(c, "no such area")) }
}

/// The area `whole`, `points`, `bitmap` or `mask` names.
fn area_param(s: &mut Session, id: PhotoId, p: &Value, c: &str) -> Result<Deblur> {
    if bool_or(p, "whole", false) {
        if s.develop_of(id).is_some_and(|d| d.deblur.iter().any(|a| a.whole)) {
            return Err(bad(c, "the whole photo has Deblur already (`deblur.run` does it again)"));
        }
        return Ok(Deblur { whole: true, ..Default::default() });
    }
    if let Some(m) = p.get("mask").filter(|m| !m.is_null()) {
        let m = m.as_u64().and_then(|m| u32::try_from(m).ok()).ok_or_else(|| bad(c, "`mask` must be a mask's id"))?;
        // (a frontend translates this error: keep the words)
        return s.mask_selection(id, m).map_err(|e| bad(c, e))?.map(area_of).ok_or_else(|| bad(c, "The mask selects nothing here"));
    }
    if let Some(sel) = bitmap_selection(p, c)? {
        return Ok(area_of(sel));
    }
    let point = |q: &Value| Some(Point::new(q.get(0)?.as_f64()?, q.get(1)?.as_f64()?));
    let points: Vec<Point> = p.get("points").and_then(Value::as_array).map(|a| a.iter().filter_map(point).collect()).unwrap_or_default();
    if points.is_empty() {
        return Err(bad(c, "missing points (or a bitmap, a mask, or whole: true)"));
    }
    Ok(Deblur { points, ..Default::default() })
}

fn add(s: &mut Session, p: &Value) -> Result<Value> {
    let c = "deblur.add";
    let id = active(s, c)?;
    let kind = kind_param(p, c)?.unwrap_or_default();
    if areas(s) >= MAX_DEBLUR {
        return Err(bad(c, format!("a photo holds at most {MAX_DEBLUR} Deblur areas")));
    }
    let mut area = area_param(s, id, p, c)?;
    area.kind = kind;
    area.size = f64_or(p, "size", area.size).clamp(SPOT_SIZE.0, SPOT_SIZE.1);
    area.feather = f64_or(p, "feather", area.feather).clamp(0.0, 100.0);
    area.opacity = f64_or(p, "opacity", area.opacity).clamp(0.0, 100.0);
    let mut d = (*s.develop_of(id).unwrap_or_default()).clone();
    let index = d.deblur.len();
    d.deblur.push(area);
    let job = s.deblur_job(id, &d, index, kind).map_err(|e| bad(c, e))?;
    if bool_or(p, "wait", true) {
        s.deblur_now(&job, &mut d, index).map_err(|e| bad(c, e))?;
        s.set_develop(id, d, STEP)?;
        s.active_deblur = Some(index);
        return Ok(json!({"index": index}));
    }
    let row = s.add_deblur(id, d, job).map_err(|e| bad(c, e))?;
    Ok(json!({"index": index, "started": true, "row": row}))
}

fn run(s: &mut Session, p: &Value) -> Result<Value> {
    let c = "deblur.run";
    let (id, i) = (active(s, c)?, area_index(s, p, c)?);
    let mut d = (*s.develop_of(id).unwrap_or_default()).clone();
    let was = d.deblur.get(i).map(|a| a.kind).unwrap_or_default();
    let job = s.deblur_job(id, &d, i, kind_param(p, c)?.unwrap_or(was)).map_err(|e| bad(c, e))?;
    if !bool_or(p, "wait", true) {
        let row = s.spawn_deblur(job).map_err(|e| bad(c, e))?;
        return Ok(json!({"index": i, "started": true, "row": row}));
    }
    s.deblur_now(&job, &mut d, i).map_err(|e| bad(c, e))?;
    s.set_develop(id, d, STEP)?;
    Ok(json!({"index": i}))
}

fn edit(s: &mut Session, c: &str, label: &str, f: impl FnOnce(&mut Vec<Deblur>)) -> Result<()> {
    let id = active(s, c)?;
    let mut d = (*s.develop_of(id).unwrap_or_default()).clone();
    f(&mut d.deblur);
    s.set_develop(id, d, label)
}

fn status(s: &mut Session, p: &Value) -> Result<Value> {
    let of = |s: &Session, k: DeblurKind| {
        let m = model_of(k);
        json!({"model": m.id, "available": s.deblur_available(k), "ready": s.deblur_ready(k), "bytes": m.bytes, "licence": m.licence})
    };
    let mut out = json!({
        "focus": of(s, DeblurKind::Focus),
        "shake": of(s, DeblurKind::Shake),
        "maxSide": lightcraft_pipeline::deblur::MAX_AREA,
    });
    if bool_or(p, "masks", false)
        && let Some(o) = out.as_object_mut()
    {
        let sides = s.active().map(|id| s.mask_area_sides(id)).unwrap_or_default();
        o.insert("masks".into(), sides.iter().map(|(id, side)| json!({"id": id, "side": side})).collect());
    }
    Ok(out)
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            query "deblur.status",
            "Deblur Status",
            [],
            None,
            "{masks?: bool} → {focus: {model, available: this device can run it, ready: downloaded and on, bytes, licence}, shake: {…}, maxSide: the longest side of an area, in pixels of the original, masks (only with `masks: true`; each is drawn): [{id, side: the longer side of what the active photo's mask selects, in the same pixels; 0 when nothing}]}",
            always,
            status
        ),
        cmd!(
            "deblur.add",
            "Deblur Area",
            [],
            None,
            "{kind?: focus (missed focus, default) | shake (camera shake), points: [[x,y],…] | bitmap: {width, height, data} (a selection, as spot.add's) | mask: id (what that mask selects now) | whole: true (the whole photo, whatever its size: size and feather say nothing; a photo has one), size?: brush radius as a fraction of the long edge (0.05; with a bitmap or a mask only the feather's width comes from it), feather?: 0..100 (50), opacity?: 0..100 (100), wait?: bool (default true: the area is restored before the command answers; false: on a worker, with a row in the activity stack whose cancel takes the area back)}: restores slight blur in an area of the active photo, or in all of it, from its original, with a model the app runs (`deblur.status`), and selects it; one undo step. Refused when the area is over `deblur.status`' `maxSide`, the original can't be read or the model isn't here. Returns {index} (and started: true and row: its id in the activity stack with wait: false)",
            has_active,
            add
        ),
        cmd!(
            "deblur.run",
            "Deblur Area Again",
            [],
            None,
            "{index? (the selected area), kind?: focus | shake (default its own), wait?: bool (as deblur.add; a cancel leaves the area as it was)}: restores an area again from the original, never from the last result",
            has_active,
            run
        ),
        cmd!(
            "deblur.update",
            "Edit Deblur Area",
            [],
            None,
            "{index? (the selected area), feather?: 0..100, opacity?: 0..100}: no model runs",
            has_active,
            |s, p| {
                let c = "deblur.update";
                let i = area_index(s, p, c)?;
                edit(s, c, STEP, |areas| {
                    let Some(a) = areas.get_mut(i) else { return };
                    a.feather = f64_or(p, "feather", a.feather).clamp(0.0, 100.0);
                    a.opacity = f64_or(p, "opacity", a.opacity).clamp(0.0, 100.0);
                })?;
                Ok(json!({"index": i}))
            }
        ),
        cmd!("deblur.select", "Select Deblur Area", [], None, "{index|null}", has_active, |s, p| {
            let c = "deblur.select";
            let i = optional_index(p, "index", c)?;
            if i.is_some_and(|i| i >= areas(s)) {
                return Err(bad(c, "no such area"));
            }
            s.active_deblur = i;
            Ok(json!({"activeDeblur": i}))
        }),
        cmd!("deblur.delete", "Delete Deblur Area", [], None, "{index? (the selected area)}", has_active, |s, p| {
            let c = "deblur.delete";
            let i = area_index(s, p, c)?;
            edit(s, c, "Delete Deblur", |areas| {
                areas.remove(i);
            })?;
            s.active_deblur = match s.active_deblur {
                Some(a) if a == i => None,
                Some(a) if a > i => Some(a - 1),
                a => a,
            };
            ok()
        }),
        cmd!("deblur.clear", "Delete All Deblur Areas", [], None, "{}: one undo step", has_active, |s, _| {
            if areas(s) > 0 {
                edit(s, "deblur.clear", "Delete Deblur", Vec::clear)?;
            }
            s.active_deblur = None;
            ok()
        }),
    ]
}
