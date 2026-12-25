//! Masking and Remove (spot) commands on the active photo.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use lightcraft_codecs::{EncodeImage, EncodeMeta};
use lightcraft_develop::depth_follow::{DepthFollow, can_follow};
use lightcraft_develop::{
    BrushStroke, LocalAdjustments, MAX_COLOR_RANGE_SAMPLES, MAX_RED_EYES, Mask, MaskComponent, MaskOp, MaskShape, PeopleSource, RedEye, Spot,
    SpotMode, controls, mask_handles,
};
use lightcraft_geom::Point;
use serde_json::{Value, json};

use super::{CommandSpec, bad, bool_or, cmd, f64_or, has_active, ok, photo_or_active, point, str_param};
use crate::erase::FillFor;
use crate::segment::{Click, INPUT_EDGE, MAX_CLICKS};
use crate::{Result, Session};

/// Side of the grid a bitmap from a system segmenter is stored on (SAM 3's own is 288): the largest a
/// stored selection takes, about one cell per pixel of the picture the segmenter saw
/// (`mask.inputImage`, at most [`INPUT_EDGE`] across), so a thin part of it (a strand of hair, a
/// railing) is kept rather than averaged away. Mostly fully in or out, it deflates to a few kilobytes.
const BITMAP_SIDE: usize = lightcraft_develop::segmask::MAX_SIDE;

/// Caps a colour-range shape's sample list at [`MAX_COLOR_RANGE_SAMPLES`] (render cost is pixels x samples).
fn cap_color_range_samples(shape: &mut MaskShape) {
    if let MaskShape::ColorRange { samples, .. } = shape {
        samples.truncate(MAX_COLOR_RANGE_SAMPLES);
    }
}

/// The picture the active photo shows (its crop, flips and turns), for placing a new gradient in it.
struct Shown {
    to_norm: lightcraft_geom::Affine,
    /// The shown picture's size in the units `to_norm` takes.
    size: (f64, f64),
    /// The shown picture's long edge over the whole photo's.
    long: f64,
}

impl Shown {
    fn of(s: &Session) -> Option<Shown> {
        let id = s.active()?;
        let photo = s.catalog.photo(id)?;
        let d = s.develop_of(id)?;
        let frame = lightcraft_pipeline::geometry::Frame::with_lens(photo.width.max(1) as usize, photo.height.max(1) as usize, &d, true, None);
        let (w, h) = frame.fit(1000, 1000);
        let (nw, nh) = frame.native_size();
        let long = nw.max(nh) / frame.ow.max(frame.oh).max(1e-9);
        (long.is_finite() && long > 0.0).then(|| Shown { to_norm: frame.out_to_norm(w, h), size: (w as f64, h as f64), long })
    }

    /// The point `(u, v)` across the shown picture (0..1, top left first) in the photo's normalized coordinates.
    fn at(&self, u: f64, v: f64) -> Point {
        let q = self.to_norm.apply(Point::new(u * self.size.0, v * self.size.1));
        // (no float dust on a photo that is shown whole)
        Point::new((q.x * 1e9).round() / 1e9, (q.y * 1e9).round() / 1e9)
    }
}

fn shape_from(kind: &str, p: &Value, c: &str, shown: Option<&Shown>) -> Result<MaskShape> {
    // a gradient the caller does not place goes in the middle of what is shown, sized to it
    let here = |u: f64, v: f64| shown.map_or(Point::new(u, v), |sh| sh.at(u, v));
    let k = shown.map_or(1.0, |sh| sh.long);
    Ok(match kind {
        "brush" => MaskShape::Brush { strokes: vec![] },
        "linear" => {
            MaskShape::Linear { start: point(p, "start").unwrap_or_else(|| here(0.5, 0.25)), end: point(p, "end").unwrap_or_else(|| here(0.5, 0.6)) }
        }
        "radial" => MaskShape::Radial {
            center: point(p, "center").unwrap_or_else(|| here(0.5, 0.5)),
            rx: f64_or(p, "rx", 0.22 * k),
            ry: f64_or(p, "ry", 0.16 * k),
            angle: f64_or(p, "angle", 0.0),
            feather: f64_or(p, "feather", 50.0),
            invert: bool_or(p, "invert", false),
            roundness: f64_or(p, "roundness", 100.0).clamp(0.0, 100.0),
        },
        // a soft-edged strip: a radial with the corners of a rectangle, long and thin
        "line" => MaskShape::Radial {
            center: point(p, "center").unwrap_or_else(|| here(0.5, 0.5)),
            rx: f64_or(p, "rx", 0.34 * k),
            ry: f64_or(p, "ry", 0.07 * k),
            angle: f64_or(p, "angle", 0.0),
            feather: f64_or(p, "feather", 60.0),
            invert: bool_or(p, "invert", false),
            roundness: f64_or(p, "roundness", 0.0).clamp(0.0, 100.0),
        },
        // New sky selections use SAM 3's concept mask. Keep MaskShape::Sky's legacy
        // renderer unchanged so opening an existing edit never changes its appearance.
        "sky" => MaskShape::Prompt { text: "sky".into(), seg: seg_param(p, c)?, detail: vec![], edge: 0.0 },
        "subject" => MaskShape::Subject,
        "background" => MaskShape::Background,
        "luminanceRange" => MaskShape::LuminanceRange {
            lo: f64_or(p, "lo", 0.6),
            hi: f64_or(p, "hi", 1.0),
            lo_feather: f64_or(p, "loFeather", 0.1),
            hi_feather: f64_or(p, "hiFeather", 0.1),
        },
        "depthRange" => MaskShape::DepthRange { lo: f64_or(p, "lo", 0.0), hi: f64_or(p, "hi", 0.5), feather: f64_or(p, "feather", 0.1) },
        "colorRange" => {
            let samples: Vec<[f64; 3]> = p
                .get("samples")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|s| Some([s.get(0)?.as_f64()?, s.get(1)?.as_f64()?, s.get(2)?.as_f64()?]))
                        .take(MAX_COLOR_RANGE_SAMPLES)
                        .collect()
                })
                .unwrap_or_default();
            MaskShape::ColorRange { samples, refine: f64_or(p, "refine", 50.0) }
        }
        "object" => MaskShape::Object {
            hint: points(p, "points"),
            exclude: points(p, "exclude"),
            seg: seg_param(p, c)?,
            detail: vec![],
            edge: 0.0,
            people: people_param(p),
        },
        "prompt" => {
            MaskShape::Prompt { text: str_param(p, "text").unwrap_or_default().trim().to_string(), seg: seg_param(p, c)?, detail: vec![], edge: 0.0 }
        }
        other => {
            return Err(bad(
                c,
                format!(
                    "unknown mask kind `{other}` (brush|linear|radial|line|sky|subject|background|luminanceRange|depthRange|colorRange|object|prompt)"
                ),
            ));
        }
    })
}

/// Sky works without installing a model. Stored segmentations still replay as-is,
/// and a configured remote worker can supply SAM 3 without local weights.
fn new_shape(s: &Session, kind: &str, p: &Value, c: &str, shown: Option<&Shown>) -> Result<MaskShape> {
    let shape = shape_from(kind, p, c, shown)?;
    if kind == "sky" && matches!(shape, MaskShape::Prompt { seg: None, .. }) && !s.segmenter.installed() && s.segmenter.remote_endpoint().is_none() {
        return Ok(MaskShape::Sky);
    }
    Ok(shape)
}

/// The result key telling the caller a Sky, Subject or Background selection used legacy detection
/// (`legacySky` / `legacySubject`), so it can say so: the mask itself is not marked, and redoing
/// it once SAM 3 is available can give a different selection.
fn legacy_key(shape: &MaskShape) -> Option<&'static str> {
    match shape {
        MaskShape::Sky => Some("legacySky"),
        MaskShape::Subject | MaskShape::Background => Some("legacySubject"),
        _ => None,
    }
}

fn with_legacy(mut out: Value, key: Option<&str>) -> Value {
    if let (Some(key), Some(o)) = (key, out.as_object_mut()) {
        o.insert(key.into(), json!(true));
    }
    out
}

fn is_subject(kind: &str) -> bool {
    matches!(kind, "subject" | "background")
}

/// SAM 3 can run: installed locally, or a remote worker configured.
fn sam_available(s: &Session) -> bool {
    s.segmenter.installed() || s.segmenter.remote_endpoint().is_some()
}

/// Subject / Background with SAM 3: a new mask (or, with `into`, a component of mask `into.0`
/// combined by `into.1`) holding an Object that waits for the photo's subject, found as Lens
/// Blur's Find Subject finds it (`develop::subject_point`, `Session::segment_subject_later`: the
/// people / animals at the camera's focus point or the likeliest subject, else the object there).
/// Background is the same selection inverted, so its edge is the subject's. The selection is
/// stored with the mask, so renders and exports never need the model.
fn add_sam_subject(s: &mut Session, kind: &str, p: &Value, into: Option<(u32, MaskOp)>, c: &str) -> Result<Value> {
    let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
    let (point, from) = super::develop::subject_point(s, id, c)?;
    let invert = (kind == "background") != bool_or(p, "invert", false);
    // (not inverted while it waits: an inverted empty component would select the whole photo;
    // the result sets it)
    let waiting = MaskComponent {
        name: None,
        op: into.map_or(MaskOp::Add, |(_, op)| op),
        invert: false,
        shape: MaskShape::Object { hint: vec![], exclude: vec![], seg: None, detail: vec![], edge: 0.0, people: None },
        depth: None,
    };
    let (mask, comp, mut out) = match into {
        None => {
            let next = s.develop_of(id).map(|d| d.next_mask_id()).unwrap_or(1);
            let name = str_param(p, "name").map_or_else(|| format!("Mask {next}"), str::to_string);
            let adjust = super::mask_effects::new_mask_adjust(s, kind);
            let out = masks_edit(s, c, "Add Mask", |masks, active| {
                masks.push(Mask { id: next, name, components: vec![waiting], adjust, ..Default::default() });
                *active = Some(next);
                Ok(())
            })?;
            (next, 0, out)
        }
        Some((mid, _)) => {
            let mut comp = 0;
            let out = masks_edit(s, c, "Edit Mask", |masks, _| {
                let i = find(masks, mid, c)?;
                // (as below: the new part acts on what the photo shows)
                masks[i].fold_invert();
                masks[i].components.push(waiting);
                comp = masks[i].components.len() - 1;
                Ok(())
            })?;
            (mid, comp, out)
        }
    };
    let focus = (from == "camera").then_some(point);
    if let Err(e) = s.segment_subject_later(id, mask, comp, point, focus, Some(invert)) {
        // nothing half-made: the waiting component goes again
        let _ = s.execute("edit.undo", &json!({}));
        return Err(ai_err(e));
    }
    out["pending"] = json!(s.segmenter.background);
    out["subject"] = json!(from);
    Ok(out)
}

/// `depth` of a new part of `shape`: `true` for a new part's own settings ([`DepthFollow::for_new`]), or an object of the
/// ones to change (`at: [x, y]`, `reach`, `wrap`, `shading`, `angle`); absent, `null` or `false`: the plain shape.
fn depth_param(p: &Value, shape: &MaskShape, c: &str) -> Result<Option<DepthFollow>> {
    let v = match p.get("depth") {
        None | Some(Value::Null | Value::Bool(false)) => return Ok(None),
        Some(v) => v,
    };
    if !can_follow(shape) {
        return Err(bad(c, "only a brush, linear or radial part can follow depth"));
    }
    let mut d = DepthFollow::for_new(shape);
    if v.is_object() {
        set_depth(&mut d, v, c)?;
    } else if v.as_bool() != Some(true) {
        return Err(bad(c, "`depth` is true or {at?, reach?, wrap?, shading?, angle?}"));
    }
    Ok(Some(d))
}

/// The fields of `v` onto `d` (`at: null` goes back to the part's own pin), each clamped.
fn set_depth(d: &mut DepthFollow, v: &Value, c: &str) -> Result<()> {
    if let Some(at) = v.get("at") {
        d.at = match at {
            Value::Null => None,
            _ => Some(point(v, "at").map(on_photo).ok_or_else(|| bad(c, "`at` is [x, y] or null"))?),
        };
    }
    for (key, field, lo, hi) in [
        ("reach", &mut d.reach, 0.0, 100.0),
        ("wrap", &mut d.wrap, 0.0, 100.0),
        ("shading", &mut d.shading, 0.0, 100.0),
        ("angle", &mut d.angle, -180.0, 180.0),
    ] {
        if let Some(x) = v.get(key) {
            *field = x.as_f64().filter(|x| x.is_finite()).ok_or_else(|| bad(c, format!("`{key}` is a number")))?.clamp(lo, hi);
        }
    }
    Ok(())
}

/// `p` held on the photo: a depth point off it has no depth.
fn on_photo(p: Point) -> Point {
    Point::new(p.x.clamp(0.0, 1.0), p.y.clamp(0.0, 1.0))
}

/// `[[x, y], …]` normalized points under `key`.
fn points(p: &Value, key: &str) -> Vec<Point> {
    p.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|q| Some(Point::new(q.get(0)?.as_f64()?, q.get(1)?.as_f64()?))).collect())
        .unwrap_or_default()
}

/// `people: {person?, parts: [name, …]}`: what a native frontend's people models selected, kept on the Object part so
/// a paste can have it made again (`MaskShape::Object`'s `people`). At most `PeopleSource::MAX_PARTS` names, each short.
fn people_param(p: &Value) -> Option<PeopleSource> {
    let mut src: PeopleSource = serde_json::from_value(p.get("people")?.clone()).ok()?;
    src.parts.retain(|n| !n.is_empty() && n.len() <= 64);
    src.parts.truncate(PeopleSource::MAX_PARTS);
    (!src.parts.is_empty()).then_some(src)
}

/// A segmentation passed in (`seg`: a stored or replayed AI mask; or `bitmap`, see [`bitmap_seg`]);
/// the model isn't needed.
fn seg_param(p: &Value, c: &str) -> Result<Option<lightcraft_develop::SegMask>> {
    match p.get("seg").and_then(|v| serde_json::from_value(v.clone()).ok()) {
        Some(seg) => Ok(Some(seg)),
        None => bitmap_seg(p, c),
    }
}

/// `bitmap: {width, height, data}`: coverage (base64 of `width × height` bytes, 0 = out … 255 =
/// in) over the whole uncropped photo as `mask.inputImage` shows it. It is what a system segmenter
/// (Apple Vision in a native frontend) answers with.
fn bitmap_param(p: &Value, c: &str) -> Result<Option<(usize, usize, Vec<u8>)>> {
    let Some(b) = p.get("bitmap") else { return Ok(None) };
    let dim = |k: &str| {
        b.get(k).and_then(Value::as_u64).and_then(|v| usize::try_from(v).ok()).ok_or_else(|| bad(c, format!("bitmap needs a whole number `{k}`")))
    };
    let (w, h) = (dim("width")?, dim("height")?);
    let data = b.get("data").and_then(Value::as_str).ok_or_else(|| bad(c, "bitmap needs base64 `data`"))?;
    let cov = STANDARD.decode(data.as_bytes()).map_err(|e| bad(c, format!("bitmap `data` isn't base64: {e}")))?;
    Ok(Some((w, h, cov)))
}

/// A rectangle `[x0, y0, x1, y1]` of the photo (normalized, uncropped and oriented) under `k`, held to the photo; an
/// error when it isn't four numbers or is under 1 % across.
fn rect_param(p: &Value, k: &str, c: &str) -> Result<Option<[f64; 4]>> {
    let Some(v) = p.get(k).filter(|v| !v.is_null()) else { return Ok(None) };
    let a: Vec<f64> = v.as_array().map(|a| a.iter().filter_map(Value::as_f64).collect()).unwrap_or_default();
    let [x0, y0, x1, y1] = a.as_slice() else { return Err(bad(c, format!("`{k}` is [x0, y0, x1, y1]"))) };
    let r = [x0, y0, x1, y1].map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { f64::NAN });
    if r.iter().any(|v| v.is_nan()) || r[2] - r[0] < 0.01 || r[3] - r[1] < 0.01 {
        return Err(bad(c, format!("`{k}` is no part of the photo")));
    }
    Ok(Some(r))
}

/// The component an Object selection's command is about: `component`, else the mask's last Object component.
fn object_component(m: &Mask, p: &Value, c: &str) -> Result<usize> {
    match p.get("component").and_then(Value::as_u64).and_then(|k| usize::try_from(k).ok()) {
        Some(k) => Ok(k),
        None => {
            m.components.iter().rposition(|x| matches!(x.shape, MaskShape::Object { .. })).ok_or_else(|| bad(c, "the mask has no Object selection"))
        }
    }
}

/// What a stored selection is, in a few characters: a detail pass computed for it is refused once it changed.
fn seg_key(seg: &lightcraft_develop::SegMask) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    (seg.side, &*seg.data, seg.rect.map(|r| r.map(f64::to_bits))).hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Whether `patch` (a zoomed-in pass over `rect`) selects the same thing as `seg` there: their insides overlap by at
/// least half their union, on a 48 × 48 grid over `rect`. A pass that found another object (or nothing) does not.
fn detail_agrees(seg: &lightcraft_develop::SegMask, patch: &lightcraft_develop::SegMask, rect: [f64; 4]) -> bool {
    let inside = |m: &lightcraft_develop::SegMask| {
        let (Some(l), Some(b)) = (m.logits(), m.bounds()) else { return None };
        let side = m.side as usize;
        Some(move |x: f64, y: f64| {
            let (u, v) = ((x - b[0]) / (b[2] - b[0]), (y - b[1]) / (b[3] - b[1]));
            if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                return false;
            }
            let (cx, cy) = ((u * side as f64) as usize, (v * side as f64) as usize);
            l.get(cy * side + cx).is_some_and(|l| *l > 0.0)
        })
    };
    let (Some(a), Some(b)) = (inside(seg), inside(patch)) else { return false };
    let (mut both, mut either) = (0u32, 0u32);
    const N: usize = 48;
    for j in 0..N {
        for i in 0..N {
            let x = rect[0] + (rect[2] - rect[0]) * (i as f64 + 0.5) / N as f64;
            let y = rect[1] + (rect[3] - rect[1]) * (j as f64 + 0.5) / N as f64;
            let (p, q) = (a(x, y), b(x, y));
            both += u32::from(p && q);
            either += u32::from(p || q);
        }
    }
    either > 0 && both * 2 >= either
}

/// A `bitmap` as a stored segmentation of the whole photo (an Object mask's `seg`).
fn bitmap_seg(p: &Value, c: &str) -> Result<Option<lightcraft_develop::SegMask>> {
    let Some((w, h, cov)) = bitmap_param(p, c)? else { return Ok(None) };
    lightcraft_develop::SegMask::from_coverage(BITMAP_SIDE, w, h, &cov)
        .map(Some)
        .ok_or_else(|| bad(c, "bitmap `data` doesn't match its width × height"))
}

/// A `bitmap` as what Tap to Remove stores: the selection cropped to its own box.
pub(super) fn bitmap_selection(p: &Value, c: &str) -> Result<Option<lightcraft_develop::segmask::CroppedSelection>> {
    let Some((w, h, cov)) = bitmap_param(p, c)? else { return Ok(None) };
    lightcraft_develop::SegMask::from_coverage_cropped(BITMAP_SIDE, w, h, &cov)
        .map(Some)
        .ok_or_else(|| bad(c, "bitmap selects nothing, or its `data` doesn't match its width × height"))
}

/// What a new AI shape still needs once it is added.
enum Later {
    Nothing,
    /// Background mode: these Object clicks are segmented on the worker.
    Clicks(Vec<Point>, Vec<Point>),
    /// Background mode: the Describe selection is computed first; the mask is added when found.
    Text(String),
}

/// Compute the segmentation of a new AI shape (Object with clicks, Prompt) — or, in background
/// mode, say what to queue. An Object without clicks stays empty until the photo is clicked
/// (the photo is analyzed meanwhile); a Prompt that matches nothing is an error. Shapes given
/// with their `seg` need no model.
fn resolve_ai(s: &mut Session, shape: &mut MaskShape, c: &str) -> Result<Later> {
    let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
    let background = s.segmenter.background;
    match shape {
        MaskShape::Object { seg: Some(_), .. } | MaskShape::Prompt { seg: Some(_), .. } => {}
        MaskShape::Object { hint, exclude, .. } if !hint.is_empty() && background => {
            // refused here, not when the worker later fails at the model's limit after "pending"
            if hint.len() + exclude.len() > crate::segment::MAX_CLICKS {
                return Err(ai_err(format!("an Object selection takes at most {} clicks", crate::segment::MAX_CLICKS)));
            }
            s.segmenter.require_model()?;
            return Ok(Later::Clicks(std::mem::take(hint), std::mem::take(exclude)));
        }
        MaskShape::Object { hint, exclude, seg, .. } if !hint.is_empty() => {
            *seg = Some(segment(s, |s| s.segment_clicks(id, &clicks_of(hint, exclude)))?);
        }
        MaskShape::Object { .. } => {
            // the clicks come later: refuse an Object mask that could never be computed (no
            // model) rather than leave an empty one; in the app, analyze the photo meanwhile
            s.segmenter.require_model()?;
            if background {
                segment(s, |s| s.segment_prepare(id))?;
            }
        }
        MaskShape::Prompt { text, .. } if background => {
            s.segmenter.require_model()?;
            if text.trim().is_empty() {
                return Err(ai_err("describe what to select"));
            }
            return Ok(Later::Text(text.clone()));
        }
        MaskShape::Prompt { text, seg, .. } => {
            let found = segment(s, |s| s.segment_text(id, text))?;
            *seg = Some(found.ok_or_else(|| ai_err(format!("nothing matching “{text}” was found in this photo")))?);
        }
        _ => {}
    }
    Ok(Later::Nothing)
}

/// Queue what a new AI component (component `comp` of mask `mask`) still needs.
fn queue_later(s: &mut Session, later: Later, mask: u32, comp: usize, mut out: Value) -> Result<Value> {
    if let Later::Clicks(hint, exclude) = later {
        let id = s.active().ok_or_else(|| ai_err("no active photo"))?;
        segment(s, |s| s.segment_clicks_later(id, mask, comp, hint, exclude))?;
        out["pending"] = json!(true);
    }
    Ok(out)
}

/// AI mask failures are shown as they are (not as "invalid parameters").
fn ai_err(msg: impl Into<String>) -> crate::EngineError {
    crate::EngineError::Other(msg.into())
}

/// A segmentation call: the model is checked first, so a missing one is [`crate::EngineError::ModelMissing`]
/// (the segmenter's own errors are text).
fn segment<T>(s: &mut Session, f: impl FnOnce(&mut Session) -> std::result::Result<T, String>) -> Result<T> {
    s.segmenter.require_model()?;
    f(s).map_err(ai_err)
}

pub(crate) fn clicks_of(include: &[Point], exclude: &[Point]) -> Vec<Click> {
    include.iter().map(|p| Click { at: *p, include: true }).chain(exclude.iter().map(|p| Click { at: *p, include: false })).collect()
}

fn masks_edit(s: &mut Session, c: &str, label: &str, f: impl FnOnce(&mut Vec<Mask>, &mut Option<u32>) -> Result<()>) -> Result<Value> {
    let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
    masks_edit_on(s, id, label, f)
}

/// [`masks_edit`] on photo `id`, which need not be the active one (its selected mask then stays as it is).
fn masks_edit_on(s: &mut Session, id: crate::PhotoId, label: &str, f: impl FnOnce(&mut Vec<Mask>, &mut Option<u32>) -> Result<()>) -> Result<Value> {
    let shown = s.active() == Some(id);
    let mut d = (*s.develop_of(id).unwrap_or_default()).clone();
    let mut active = if shown { s.active_mask } else { None };
    // the Lens Blur focus follows its mask: a deleted one stops being the focus, so a new mask
    // that gets its id (the next id is the highest + 1) doesn't turn into it
    let focus = d.lens_blur.focus_mask.filter(|f| d.masks.iter().any(|m| m.id == *f));
    f(&mut d.masks, &mut active)?;
    d.lens_blur.focus_mask = focus.filter(|f| d.masks.iter().any(|m| m.id == *f));
    s.set_develop(id, d, label)?;
    if shown {
        s.active_mask = active;
    }
    // (a deleted mask's Find Subject request must not fill a later mask that takes its id)
    s.forget_stale_subject_requests();
    Ok(json!({"activeMask": active}))
}

/// Most pieces a tapered ⇧-click segment is cut into.
const MAX_TAPER_STEPS: usize = 64;

/// The strokes a ⇧-click adds: `to` drawn on from point `from`, the last point of stroke `last` (a straight segment
/// to `to`'s first point, then the rest of `to`). When the brush's size, feather or flow changed since `last`, the
/// segment is cut into pieces whose values step from `last`'s to `to`'s, so the line tapers; strokes combine by their
/// maximum, so the pieces join without building up.
fn connected_strokes(from: Point, last: &BrushStroke, to: BrushStroke) -> Vec<BrushStroke> {
    let Some(&first) = to.points.first() else { return vec![to] };
    let same = |a: f64, b: f64| (a - b).abs() <= 1e-9;
    // pen pressure along the line: the last dab's at its start, the click's at its end (none when neither has any)
    let pressured = !last.pressure.is_empty() || !to.pressure.is_empty();
    let (p_from, p_to) = (last.pressure_at(0), to.pressure_at(0));
    // and the click's tilt along all of it
    let tilted = !to.tilt.is_empty();
    let t_first = to.tilt_at(0);
    if same(last.size, to.size) && same(last.feather, to.feather) && same(last.flow, to.flow) {
        let mut points = Vec::with_capacity(to.points.len() + 1);
        points.push(from);
        points.extend(to.points.iter().copied());
        let pressure = if pressured { std::iter::once(p_from).chain((0..to.points.len()).map(|i| to.pressure_at(i))).collect() } else { Vec::new() };
        let tilt = if tilted { std::iter::once(t_first).chain((0..to.points.len()).map(|i| to.tilt_at(i))).collect() } else { Vec::new() };
        return vec![BrushStroke { points, pressure, tilt, ..to }];
    }
    // about 5% of size, or 2 points of feather or flow, per piece
    let ratio = if last.size > 0.0 && to.size > 0.0 { (to.size / last.size).ln().abs() / 1.05f64.ln() } else { 0.0 };
    let needed = [ratio, (to.feather - last.feather).abs() / 2.0, (to.flow - last.flow).abs() / 2.0]
        .into_iter()
        .filter(|v| v.is_finite())
        .fold(1.0f64, f64::max);
    let steps = (needed.ceil() as usize).clamp(1, MAX_TAPER_STEPS);
    let lerp = |a: f64, b: f64, t: f64| a + (b - a) * t;
    let at = |t: f64| Point::new(lerp(from.x, first.x, t), lerp(from.y, first.y, t));
    let mut out: Vec<BrushStroke> = (0..steps)
        .map(|i| {
            let (t0, t1) = (i as f64 / steps as f64, (i + 1) as f64 / steps as f64);
            let p = |t: f64| (f64::from(p_from) + (f64::from(p_to) - f64::from(p_from)) * t) as f32;
            BrushStroke {
                points: vec![at(t0), at(t1)],
                size: lerp(last.size, to.size, t1),
                feather: lerp(last.feather, to.feather, t1),
                flow: lerp(last.flow, to.flow, t1),
                pressure: if pressured { vec![p(t0), p(t1)] } else { Vec::new() },
                tilt: if tilted { vec![t_first; 2] } else { Vec::new() },
                ..to.clone()
            }
        })
        .collect();
    if to.points.len() > 1 {
        out.push(to);
    }
    out
}

pub(super) fn parse_mask_id(v: &Value, c: &str) -> Result<u32> {
    v.as_u64().and_then(|v| u32::try_from(v).ok()).ok_or_else(|| bad(c, "`id` must be a non-negative integer that fits in u32"))
}

/// Omitted or null targets keep the command's default; malformed explicit targets never do.
fn optional_mask_id(p: &Value, c: &str) -> Result<Option<u32>> {
    p.get("id").filter(|v| !v.is_null()).map(|v| parse_mask_id(v, c)).transpose()
}

pub(super) fn mask_id(p: &Value, active: Option<u32>, c: &str) -> Result<u32> {
    optional_mask_id(p, c)?.or(active).ok_or_else(|| bad(c, "no mask selected (give `id`)"))
}

pub(super) fn optional_index(p: &Value, key: &str, c: &str) -> Result<Option<usize>> {
    p.get(key)
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| bad(c, format!("`{key}` must be a non-negative integer that fits in usize")))
        })
        .transpose()
}

fn find(masks: &mut [Mask], id: u32, c: &str) -> Result<usize> {
    masks.iter().position(|m| m.id == id).ok_or_else(|| bad(c, format!("no mask {id}")))
}

/// Normalized units per long-edge unit of the active photo, as oriented (`mask_handles::long_units`).
fn long_of(s: &Session, c: &str) -> Result<(f64, f64)> {
    let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
    let photo = s.catalog.photo(id).ok_or_else(|| bad(c, format!("no photo {}", id.0)))?;
    let d = s.develop_of(id).unwrap_or_default();
    let frame = lightcraft_pipeline::geometry::Frame::with_lens(photo.width.max(1) as usize, photo.height.max(1) as usize, &d, true, None);
    Ok(mask_handles::long_units(frame.ow, frame.oh))
}

fn pt(p: Point) -> Value {
    json!([p.x, p.y])
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "mask.add",
            "Create New Mask",
            [],
            None,
            "{kind: brush|linear|radial|line (a soft strip: a radial of roundness 0, long and thin)|sky|subject|background|luminanceRange|depthRange|colorRange|object|prompt, invert?: bool (the part is taken inverted: Select Background from an object selection), ...shape params (start/end, center/rx/ry/angle/feather/roundness (0 a rectangle … 100 an ellipse), lo/hi…; depthRange: lo/hi 0 near … 1 far, feather, needs the photo's depth (its own or Lens Blur's estimate); object: points/exclude [[x,y],…]; prompt: text; sky/object/prompt: seg? a stored segmentation, or bitmap? {width, height, data} a system segmenter's coverage picture, no model needed; object: people? {person?, parts: [name, …]}, what a native frontend's people models selected, kept so a paste can make it again), depth?: true | {at?, reach?, wrap?, shading?, angle?} (brush, linear, radial, line: the part follows the photo's depth, see mask.setDepth), name?, interaction?: number} — sky uses SAM 3 when installed or configured remotely, otherwise legacy sky detection and the result has legacySky: true; subject / background (the same selection, inverted) find the photo's subject with SAM 3 as lensBlur.findSubject does (→ {pending, subject: camera|photo}), otherwise the legacy estimate and legacySubject: true; object/prompt need the model; in the app a text selection returns {pending} and the mask appears when found",
            has_active,
            |s, p| {
                let kind = str_param(p, "kind").unwrap_or("radial").to_string();
                if is_subject(&kind) && sam_available(s) {
                    return add_sam_subject(s, &kind, p, None, "mask.add");
                }
                let mut shape = new_shape(s, &kind, p, "mask.add", Shown::of(s).as_ref())?;
                let legacy = legacy_key(&shape);
                let depth = depth_param(p, &shape, "mask.add")?;
                let later = resolve_ai(s, &mut shape, "mask.add")?;
                let name = str_param(p, "name").map(str::to_string);
                if let Later::Text(text) = &later {
                    let id = s.active().ok_or_else(|| bad("mask.add", "no active photo"))?;
                    segment(s, |s| s.segment_text_later(id, None, "add", name, text, bool_or(p, "invert", false)))?;
                    return Ok(json!({"pending": true}));
                }
                let next = s.active().and_then(|id| s.develop_of(id)).map(|d| d.next_mask_id()).unwrap_or(1);
                // the effect last applied to a mask of this kind
                let tool = match &shape {
                    MaskShape::Prompt { text, .. } if text == "sky" => "sky",
                    _ => &kind,
                };
                let adjust = super::mask_effects::new_mask_adjust(s, tool);
                let out = masks_edit(s, "mask.add", "Add Mask", |masks, active| {
                    masks.push(Mask {
                        id: next,
                        name: name.unwrap_or_else(|| format!("Mask {next}")),
                        components: vec![MaskComponent { name: None, op: MaskOp::Add, invert: bool_or(p, "invert", false), shape, depth }],
                        adjust,
                        ..Default::default()
                    });
                    *active = Some(next);
                    Ok(())
                })?;
                queue_later(s, later, next, 0, out).map(|out| with_legacy(out, legacy))
            }
        ),
        cmd!(
            "mask.addComponent",
            "Add/Subtract/Intersect Mask",
            [],
            None,
            "{id?: maskId, op: add|subtract|intersect, kind, ...shape params, depth? as mask.add, interaction?: number}",
            has_active,
            |s, p| {
                let kind = str_param(p, "kind").unwrap_or("brush").to_string();
                let op: MaskOp =
                    serde_json::from_value(p.get("op").cloned().unwrap_or(json!("add"))).map_err(|e| bad("mask.addComponent", e.to_string()))?;
                let active = s.active_mask;
                let mid = mask_id(p, active, "mask.addComponent")?;
                let id = s.active().ok_or_else(|| bad("mask.addComponent", "no active photo"))?;
                if !s.develop_of(id).is_some_and(|d| d.masks.iter().any(|m| m.id == mid)) {
                    return Err(bad("mask.addComponent", format!("no mask {mid}")));
                }
                if is_subject(&kind) && sam_available(s) {
                    return add_sam_subject(s, &kind, p, Some((mid, op)), "mask.addComponent");
                }
                let mut shape = new_shape(s, &kind, p, "mask.addComponent", Shown::of(s).as_ref())?;
                let legacy = legacy_key(&shape);
                let depth = depth_param(p, &shape, "mask.addComponent")?;
                let later = resolve_ai(s, &mut shape, "mask.addComponent")?;
                if let Later::Text(text) = &later {
                    let op = p.get("op").and_then(Value::as_str).unwrap_or("add");
                    segment(s, |s| s.segment_text_later(id, Some(mid), op, None, text, bool_or(p, "invert", false)))?;
                    return Ok(json!({"pending": true}));
                }
                let mut comp = 0;
                let out = masks_edit(s, "mask.addComponent", "Edit Mask", |masks, _| {
                    let i = find(masks, mid, "mask.addComponent")?;
                    // (the new part acts on what the photo shows: an inverted mask's parts carry the inversion)
                    masks[i].fold_invert();
                    masks[i].components.push(MaskComponent { name: None, op, invert: bool_or(p, "invert", false), shape, depth });
                    comp = masks[i].components.len() - 1;
                    Ok(())
                })?;
                queue_later(s, later, mid, comp, out).map(|out| with_legacy(out, legacy))
            }
        ),
        cmd!(
            "mask.brushStroke",
            "Brush Stroke",
            [],
            None,
            "{id?: maskId, component?: index of the brush part to paint into (the last brush part), points: [[x,y],…] normalized, size?: fraction of long edge (0.03), feather?, flow?, density?, erase?: bool (with no paint to erase it does nothing), autoMask?: bool, pressure?: [p,…] pen pressure 0..1 per point (scales each dab's size and flow; omitted: full), tilt?: [t,…] pen tilt 0..1 per point (0 upright, 1 flat: wider, softer, lighter dabs; omitted: upright), connect?: bool — start from the last point of the mask's last stroke (⇧-click), size / feather / flow tapering from that stroke's to these, continue?: bool — the stroke being painted, sent again as it grows: it replaces the mask's last stroke, so its effect shows while painting, interaction?: number} → {activeMask, connected}",
            has_active,
            |s, p| {
                let pts: Vec<Point> = p
                    .get("points")
                    .and_then(Value::as_array)
                    .ok_or_else(|| bad("mask.brushStroke", "missing points"))?
                    .iter()
                    .filter_map(|q| Some(Point::new(q.get(0)?.as_f64()?, q.get(1)?.as_f64()?)))
                    .collect();
                let pts_len = pts.len();
                let d = BrushStroke::default();
                let mut stroke = BrushStroke {
                    points: pts,
                    size: f64_or(p, "size", d.size),
                    feather: f64_or(p, "feather", d.feather),
                    flow: f64_or(p, "flow", d.flow),
                    density: f64_or(p, "density", d.density),
                    erase: bool_or(p, "erase", false),
                    auto_mask: bool_or(p, "autoMask", false),
                    pressure: unit_list("pressure", p.get("pressure"), pts_len)?,
                    tilt: unit_list("tilt", p.get("tilt"), pts_len)?,
                };
                let connect = bool_or(p, "connect", false);
                let again = bool_or(p, "continue", false);
                let mut connected = false;
                let next = s.active().and_then(|id| s.develop_of(id)).map(|d| d.next_mask_id()).unwrap_or(1);
                let want = optional_mask_id(p, "mask.brushStroke")?.or(s.active_mask);
                let part = optional_index(p, "component", "mask.brushStroke")?;
                // erasing takes paint away: with none to take, it makes no mask and adds no stroke
                if stroke.erase {
                    let painted = s.active().and_then(|id| s.develop_of(id)).is_some_and(|d| {
                        d.masks
                            .iter()
                            .filter(|m| Some(m.id) == want)
                            .flat_map(|m| m.components.iter())
                            // (an inverted brush part shows where it has no paint: erasing there paints into it)
                            .any(|c| matches!(&c.shape, MaskShape::Brush { strokes } if c.invert || strokes.iter().any(|st| !st.erase)))
                    });
                    if !painted {
                        return Ok(json!({"activeMask": s.active_mask, "connected": false}));
                    }
                }
                let adjust = super::mask_effects::new_mask_adjust(s, "brush");
                let mut out = masks_edit(s, "mask.brushStroke", "Brush", |masks, active| {
                    let i = match want.and_then(|m| masks.iter().position(|x| x.id == m)) {
                        Some(i) => i,
                        None => {
                            masks.push(Mask { id: next, name: format!("Mask {next}"), adjust, ..Default::default() });
                            *active = Some(next);
                            masks.len() - 1
                        }
                    };
                    let m = &mut masks[i];
                    // (painting adds to what the photo shows: an inverted mask's parts carry the inversion)
                    m.fold_invert();
                    // the brush part asked for, else the last one (the one a new Add / Subtract Brush made)
                    let target = match part {
                        Some(k) if matches!(m.components.get(k).map(|c| &c.shape), Some(MaskShape::Brush { .. })) => Some(k),
                        Some(_) => return Err(bad("mask.brushStroke", "`component` is not a brush part of the mask")),
                        None => m.components.iter().rposition(|c| matches!(c.shape, MaskShape::Brush { .. })),
                    };
                    if let Some(MaskComponent { shape: MaskShape::Brush { strokes }, invert, .. }) = target.and_then(|k| m.components.get_mut(k)) {
                        // an inverted part shows where it has no paint: painting the photo takes paint from it
                        stroke.erase ^= *invert;
                        // the previous stroke's end and its brush values (not its points)
                        let anchor = strokes.last().filter(|_| connect).and_then(|l| {
                            Some((
                                *l.points.last()?,
                                BrushStroke {
                                    points: Vec::new(),
                                    size: l.size,
                                    feather: l.feather,
                                    flow: l.flow,
                                    // the pressure the last dab was painted with, when the stroke recorded any
                                    pressure: if l.pressure.is_empty() { Vec::new() } else { vec![l.pressure_at(l.points.len().saturating_sub(1))] },
                                    ..BrushStroke::default()
                                },
                            ))
                        });
                        match anchor {
                            Some((from, last)) => {
                                strokes.extend(connected_strokes(from, &last, stroke));
                                connected = true;
                            }
                            // the stroke being painted, sent again as it grew: it replaces itself
                            None => match strokes.last_mut() {
                                Some(last) if again => *last = stroke,
                                _ => strokes.push(stroke),
                            },
                        }
                    } else {
                        m.components.push(MaskComponent {
                            name: None,
                            op: MaskOp::Add,
                            invert: false,
                            shape: MaskShape::Brush { strokes: vec![stroke] },
                            depth: None,
                        });
                    }
                    Ok(())
                })?;
                if let Some(o) = out.as_object_mut() {
                    o.insert("connected".into(), json!(connected));
                }
                Ok(out)
            }
        ),
        cmd!(
            query "mask.handles",
            "Mask Handles",
            [],
            None,
            "{} → {long: [x, y] (normalized units per long-edge unit), grips: [{mask, component, handle, kind: radial|linear|brush|…, at: [x,y]}], outlines: [[[x,y]…]]} what the photo shows of the masks: every component's pin (handle 0), the selected mask's handles (a radial's edges 1–4 and rotation grip 5, a linear gradient's start 1 and end 2, a part's own depth point 6 with kind `depth`) and its radials' outlines",
            has_active,
            |s, _| {
                let c = "mask.handles";
                let long = long_of(s, c)?;
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let d = s.develop_of(id).unwrap_or_default();
                let kind = |shape: &MaskShape| serde_json::to_value(shape).ok().and_then(|v| v.get("kind").cloned()).unwrap_or(Value::Null);
                let grips: Vec<Value> = mask_handles::all_grips(&d.masks, s.active_mask, long, true)
                    .into_iter()
                    .chain(mask_handles::depth_grips(&d.masks, s.active_mask))
                    .map(|g| {
                        if g.handle == mask_handles::DEPTH_POINT {
                            return json!({"mask": g.mask, "component": g.component, "handle": g.handle, "kind": "depth", "at": pt(g.at)});
                        }
                        let shape = d.masks.iter().find(|m| m.id == g.mask).and_then(|m| m.components.get(g.component)).map(|c| kind(&c.shape));
                        json!({"mask": g.mask, "component": g.component, "handle": g.handle, "kind": shape, "at": pt(g.at)})
                    })
                    .collect();
                let outlines: Vec<Value> = d
                    .masks
                    .iter()
                    .filter(|m| Some(m.id) == s.active_mask)
                    .flat_map(|m| m.components.iter())
                    .map(|c| mask_handles::outline(&c.shape, long, 64))
                    .filter(|o| !o.is_empty())
                    .map(|o| Value::Array(o.into_iter().map(pt).collect()))
                    .collect();
                Ok(json!({"long": [long.0, long.1], "grips": grips, "outlines": outlines}))
            }
        ),
        cmd!(
            query "mask.grab",
            "Grab Mask",
            [],
            None,
            "{at: [x,y], reach: long-edge units, pins?: true, body?: true} → {mask, component, handle, at: where that handle is, shape} | null what a drag starting at `at` takes: a grip within `reach` (the selected mask's first), else (with `body`) the selected mask's radial under it, else its linear gradient",
            has_active,
            |s, p| {
                let c = "mask.grab";
                let at = point(p, "at").ok_or_else(|| bad(c, "missing `at`"))?;
                let long = long_of(s, c)?;
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let d = s.develop_of(id).unwrap_or_default();
                let reach = f64_or(p, "reach", 0.03);
                let pins = bool_or(p, "pins", true);
                let mut grips = mask_handles::all_grips(&d.masks, s.active_mask, long, pins);
                grips.extend(mask_handles::depth_grips(&d.masks, s.active_mask));
                let g = if let Some(g) = mask_handles::grip_at(&grips, s.active_mask, at, reach, long) {
                    Some(g)
                } else if bool_or(p, "body", true) {
                    mask_handles::grab(&d.masks, s.active_mask, at, reach, long, pins)
                } else {
                    None
                };
                Ok(g.and_then(|g| {
                    let shape = d.masks.iter().find(|m| m.id == g.mask)?.components.get(g.component)?.shape.clone();
                    Some(json!({"mask": g.mask, "component": g.component, "handle": g.handle, "at": pt(g.at), "shape": shape}))
                })
                .unwrap_or(Value::Null))
            }
        ),
        cmd!(
            query "mask.strokeAt",
            "Brush Stroke At",
            [],
            None,
            "{at: [x,y], reach?: long-edge units (0)} → {mask, component, stroke} | null the selected mask's painted brush stroke under `at` (its dabs' radius plus `reach`), the last painted first, one that erases as one that paints",
            has_active,
            |s, p| {
                let c = "mask.strokeAt";
                let at = point(p, "at").ok_or_else(|| bad(c, "missing `at`"))?;
                let long = long_of(s, c)?;
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let d = s.develop_of(id).unwrap_or_default();
                let Some(m) = d.masks.iter().find(|m| Some(m.id) == s.active_mask) else { return Ok(Value::Null) };
                Ok(mask_handles::stroke_at(m, at, f64_or(p, "reach", 0.0), long)
                    .map_or(Value::Null, |(component, stroke)| json!({"mask": m.id, "component": component, "stroke": stroke})))
            }
        ),
        cmd!(
            "mask.strokeUpdate",
            "Edit Brush Stroke",
            [],
            None,
            "{id?: maskId (the selected), component, stroke: its index in that brush part, feather?: 0..100} changes one painted stroke (wrap a slider's drag in develop.beginInteraction / endInteraction for one undo step)",
            has_active,
            |s, p| {
                let c = "mask.strokeUpdate";
                let mid = mask_id(p, s.active_mask, c)?;
                let comp = optional_index(p, "component", c)?.ok_or_else(|| bad(c, "missing `component`"))?;
                let k = optional_index(p, "stroke", c)?.ok_or_else(|| bad(c, "missing `stroke`"))?;
                let feather = p.get("feather").and_then(Value::as_f64);
                masks_edit(s, c, "Edit Mask", |masks, _| {
                    let i = find(masks, mid, c)?;
                    let Some(MaskComponent { shape: MaskShape::Brush { strokes }, .. }) = masks[i].components.get_mut(comp) else {
                        return Err(bad(c, "`component` is not a brush part of the mask"));
                    };
                    let st = strokes.get_mut(k).ok_or_else(|| bad(c, format!("no stroke {k}")))?;
                    if let Some(v) = feather {
                        st.feather = v.clamp(0.0, 100.0);
                    }
                    Ok(())
                })
            }
        ),
        cmd!(
            "mask.drag",
            "Drag Mask",
            [],
            None,
            "{id, component, handle, from: [x,y], to: [x,y], shape: the component's shape when the drag began (`mask.grab`), alt?: keep a radial's proportions, grip?: [x,y] where the handle was (`mask.grab`'s `at`; a depth point goes along with the pointer instead of to it)} moves a mask component, or a handle of it (`mask.handles`; 7 draws a radial anew, centred where the drag began, with alt from corner to corner), as a drag from `from` to `to` (wrap in develop.beginInteraction / endInteraction for one undo step)",
            has_active,
            |s, p| {
                let c = "mask.drag";
                let start: MaskShape = serde_json::from_value(p.get("shape").cloned().unwrap_or_default()).map_err(|e| bad(c, e.to_string()))?;
                let (from, to) = (point(p, "from").ok_or_else(|| bad(c, "missing `from`"))?, point(p, "to").ok_or_else(|| bad(c, "missing `to`"))?);
                let handle = p.get("handle").and_then(Value::as_u64).unwrap_or(0).min(u64::from(u8::MAX)) as u8;
                let comp = p.get("component").and_then(Value::as_u64).unwrap_or(0) as usize;
                let mid = mask_id(p, s.active_mask, c)?;
                let shape = mask_handles::moved(&start, handle, from, to, long_of(s, c)?, bool_or(p, "alt", false));
                // (the depth point: it moves by the drag from where it was, and the shape stays)
                let grip = point(p, "grip").unwrap_or(from);
                let depth_at = on_photo(Point::new(grip.x + to.x - from.x, grip.y + to.y - from.y));
                masks_edit(s, c, "Edit Mask", |masks, active| {
                    let i = find(masks, mid, c)?;
                    let comp = masks[i].components.get_mut(comp).ok_or_else(|| bad(c, "no such component"))?;
                    if handle == mask_handles::DEPTH_POINT {
                        comp.depth.as_mut().ok_or_else(|| bad(c, "that part doesn't follow depth"))?.at = Some(depth_at);
                    } else {
                        mask_handles::set_moved(comp, shape, handle);
                    }
                    *active = Some(mid);
                    Ok(())
                })
            }
        ),
        cmd!(
            "mask.update",
            "Update Mask Shape",
            [],
            None,
            "{id?, component?: index (0), shape: MaskShape JSON, interaction?: number}",
            has_active,
            |s, p| {
                let mut shape: MaskShape =
                    serde_json::from_value(p.get("shape").cloned().unwrap_or_default()).map_err(|e| bad("mask.update", e.to_string()))?;
                cap_color_range_samples(&mut shape);
                let comp = optional_index(p, "component", "mask.update")?.unwrap_or(0);
                let mid = mask_id(p, s.active_mask, "mask.update")?;
                masks_edit(s, "mask.update", "Edit Mask", |masks, _| {
                    let i = find(masks, mid, "mask.update")?;
                    let c = masks[i].components.get_mut(comp).ok_or_else(|| bad("mask.update", "no such component"))?;
                    c.shape = shape;
                    Ok(())
                })
            }
        ),
        cmd!(
            "mask.sampleColor",
            "Sample Mask Color",
            [],
            None,
            "{x, y: normalized image point, add?: bool (⇧: add to the samples, max 5), id?, component?} — the colour range of the selected mask (its first colour-range component) samples the colour there → {samples}",
            has_active,
            |s, p| {
                let c = "mask.sampleColor";
                let mid = mask_id(p, s.active_mask, c)?;
                let comp = optional_index(p, "component", c)?;
                let (x, y) = (super::f64_req(p, "x", c)?, super::f64_req(p, "y", c)?);
                let add = p.get("add").and_then(Value::as_bool).unwrap_or(false);
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let src = s.source_now(id, crate::media::SourceLevel::Thumb).map_err(|e| bad(c, e))?;
                let info = s.source_info(id);
                let d = s.develop_of(id).unwrap_or_default();
                let req = lightcraft_pipeline::RenderRequest::fit(384, 384);
                let lab = lightcraft_pipeline::color_range_sample(&src, &info, &d, &req, lightcraft_geom::Point::new(x, y))
                    .ok_or_else(|| bad(c, "the point is outside the photo"))?;
                let mut out = Vec::new();
                masks_edit(s, c, "Color Range", |masks, _| {
                    let i = find(masks, mid, c)?;
                    let k = comp
                        .or_else(|| masks[i].components.iter().position(|x| matches!(x.shape, MaskShape::ColorRange { .. })))
                        .ok_or_else(|| bad(c, "the mask has no colour range"))?;
                    let Some(MaskShape::ColorRange { samples, .. }) = masks[i].components.get_mut(k).map(|x| &mut x.shape) else {
                        return Err(bad(c, "not a colour range component"));
                    };
                    if !add {
                        samples.clear();
                    }
                    if samples.len() < 5 {
                        samples.push(lab);
                    }
                    out = samples.clone();
                    Ok(())
                })?;
                Ok(json!({"samples": out}))
            }
        ),
        cmd!(
            "mask.objectPoint",
            "Add Object Click",
            [],
            None,
            "{x, y: normalized image point, exclude?: bool (⌥-click: leave this part out), id?: maskId} — a click on the selected mask's Object selection (its last Object component); SAM 3 re-segments the object → {include, exclude}",
            has_active,
            |s, p| {
                let c = "mask.objectPoint";
                let at = Point::new(super::f64_req(p, "x", c)?, super::f64_req(p, "y", c)?);
                if !(0.0..=1.0).contains(&at.x) || !(0.0..=1.0).contains(&at.y) {
                    return Err(bad(c, "the point is outside the photo"));
                }
                let exclude = bool_or(p, "exclude", false);
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let mid = mask_id(p, s.active_mask, c)?;
                // an old mask (on the corrected frame, as the click then is) goes onto the photo
                // first, and the click with it: the model works on the photo before lens
                // corrections, Upright and Transform, and reads every click there
                let mut at = at;
                if let Some(cur) = s.develop_of(id).filter(|d| d.masks.iter().any(|m| m.id == mid && !m.on_photo)) {
                    if let Some(f) = s.mask_frame(id, &cur) {
                        // a click on the corrected frame's blank space is off the photo, not on
                        // its edge (a hair past it, from rounding, is on the edge)
                        const EDGE: f64 = 1e-6;
                        let n = f.for_mask(true).norm_to_mask(at);
                        let on = |v: f64| v.is_finite() && (-EDGE..=1.0 + EDGE).contains(&v);
                        if !(on(n.x) && on(n.y)) {
                            return Err(bad(c, "the point is outside the photo"));
                        }
                        at = Point::new(n.x.clamp(0.0, 1.0), n.y.clamp(0.0, 1.0));
                    }
                    let mut on = (*cur).clone();
                    s.attach_masks(id, &cur, &mut on);
                    s.apply_silent(lightcraft_catalog::Op::SetDevelop {
                        id,
                        settings: std::sync::Arc::new(on),
                        label: "Masks".into(),
                        edited: None,
                    })?;
                }
                let d = s.develop_of(id).unwrap_or_default();
                let m = d.masks.iter().find(|m| m.id == mid).ok_or_else(|| bad(c, format!("no mask {mid}")))?;
                let k = m
                    .components
                    .iter()
                    .rposition(|x| matches!(x.shape, MaskShape::Object { .. }))
                    .ok_or_else(|| bad(c, "the mask has no Object selection (add one first)"))?;
                let Some(MaskShape::Object { hint, exclude: ex, edge, .. }) = m.components.get(k).map(|x| &x.shape) else {
                    return Err(bad(c, "not an Object component"));
                };
                let (mut hint, mut ex, edge) = (hint.clone(), ex.clone(), *edge);
                // clicks still on their way to the model count too
                if let Some(pending) = s.segmenter.pending_clicks_at(id, mid, k) {
                    (hint, ex) = (pending.hint.clone(), pending.exclude.clone());
                }
                if hint.len() + ex.len() >= MAX_CLICKS {
                    return Err(ai_err(format!("an Object selection takes at most {MAX_CLICKS} clicks; start a new one")));
                }
                if exclude {
                    ex.push(at)
                } else {
                    hint.push(at)
                }
                if s.segmenter.background && !hint.is_empty() {
                    let out = json!({"include": hint.len(), "exclude": ex.len(), "pending": true});
                    segment(s, |s| s.segment_clicks_later(id, mid, k, hint, ex))?;
                    return Ok(out);
                }
                let seg = if hint.is_empty() { None } else { Some(segment(s, |s| s.segment_clicks(id, &clicks_of(&hint, &ex)))?) };
                let out = json!({"include": hint.len(), "exclude": ex.len()});
                masks_edit(s, c, "Object Mask", |masks, _| {
                    let i = find(masks, mid, c)?;
                    if let Some(comp) = masks[i].components.get_mut(k) {
                        comp.shape = MaskShape::Object { hint, exclude: ex, seg, detail: vec![], edge, people: None };
                    }
                    Ok(())
                })?;
                Ok(out)
            }
        ),
        CommandSpec {
            explicit_targets: true,
            ..cmd!(
                query "mask.inputImage",
                "Selection Input Image",
                [],
                None,
                "{id?: photo (default the active one), maxEdge?: 1008, rect?: [x0, y0, x1, y1]} → {photo, width, height, png: base64, rect}. The photo as a selection model sees it (uncropped, oriented, without masks), for a system segmenter (Apple Vision in a native frontend); its answer goes back as `bitmap` to `mask.add` / `mask.setObject`. With `rect` (normalized, from `mask.detailRegion`), only that part, rendered from a source sharp enough for it: a zoomed-in pass, whose answer goes to `mask.setDetail`; a frontend's own detector (dust) reads a photo sharper than `maxEdge` as tiles of `rect`s. `id`: a photo other than the active one (a detector run over a selection)",
                has_active,
                |s, p| {
                    let c = "mask.inputImage";
                    let id = target_photo(s, p, c)?;
                    let edge = (f64_or(p, "maxEdge", INPUT_EDGE as f64) as usize).clamp(64, INPUT_EDGE);
                    let rect = rect_param(p, "rect", c)?;
                    let mut d = (*s.develop_of(id).unwrap_or_default()).clone();
                    d.masks.clear();
                    let job = match rect {
                        None => s.preview_job(id, edge, edge, false, &d),
                        Some(r) => s.selection_region_job(id, d, r, edge),
                    }
                    .ok_or_else(|| bad(c, "no such photo"))?;
                    let img = job.run().rendered.map_err(|e| ai_err(format!("couldn't render the photo: {e}")))?.image;
                    let png = lightcraft_codecs::encode_png(&EncodeImage::rgba8(&img), &EncodeMeta::default())
                        .map_err(|e| ai_err(format!("couldn't encode the photo: {e}")))?;
                    Ok(json!({"photo": id.0, "width": img.width, "height": img.height, "png": STANDARD.encode(png), "rect": rect}))
                }
            )
        },
        cmd!(
            query "mask.detailRegion",
            "AI Mask Detail Region",
            [],
            None,
            "{id?, component?} → {rect: [x0, y0, x1, y1], points, exclude, key} | null. Where a zoomed-in pass over an Object selection would look (its box with a margin, normalized), with its taps placed in that part (0..1 of it; the ones outside left out) and the selection's `key`, for a native frontend's segmenter: `mask.inputImage {rect}`, then `mask.setDetail`. Null when it would gain nothing: no stored selection, one over most of the photo, or a photo small enough that the whole-photo pass already saw that part at full size",
            has_active,
            |s, p| {
                let c = "mask.detailRegion";
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let mid = mask_id(p, s.active_mask, c)?;
                let d = s.develop_of(id).unwrap_or_default();
                let m = d.masks.iter().find(|m| m.id == mid).ok_or_else(|| bad(c, format!("no mask {mid}")))?;
                let k = object_component(m, p, c)?;
                let Some(MaskShape::Object { hint, exclude, seg: Some(seg), .. }) = m.components.get(k).map(|x| &x.shape) else {
                    return Ok(Value::Null);
                };
                let photo = s.catalog.photo(id).ok_or_else(|| bad(c, "no such photo"))?;
                let (pw, ph) = (f64::from(photo.width.max(1)), f64::from(photo.height.max(1)));
                let (w, h) = if d.orientation.swaps_axes() { (ph, pw) } else { (pw, ph) };
                let Some(r) = crate::segment::detail_region(seg, w / h) else { return Ok(Value::Null) };
                // the whole-photo pass saw this part at INPUT_EDGE over the long edge; the zoomed one sees it at most at
                // INPUT_EDGE, or at the photo's own pixels: under one and a half times the detail is not worth a pass
                let part = ((r[2] - r[0]) * w).max((r[3] - r[1]) * h);
                let seen = part * INPUT_EDGE as f64 / w.max(h);
                if part.min(INPUT_EDGE as f64) < 1.5 * seen {
                    return Ok(Value::Null);
                }
                let place = |pts: &[Point]| -> Vec<[f64; 2]> {
                    pts.iter()
                        .map(|q| [(q.x - r[0]) / (r[2] - r[0]), (q.y - r[1]) / (r[3] - r[1])])
                        .filter(|q| q.iter().all(|v| (0.0..=1.0).contains(v)))
                        .collect()
                };
                Ok(json!({"rect": r, "points": place(hint), "exclude": place(exclude), "key": seg_key(seg)}))
            }
        ),
        cmd!(
            "mask.setDetail",
            "Set AI Mask Detail",
            [],
            None,
            "{id?, component?, rect: [x0, y0, x1, y1], bitmap: {width, height, data}, key?} — a zoomed-in pass over an Object selection, computed outside the engine over `rect` (`mask.detailRegion`, `mask.inputImage {rect}`), kept as the selection's detail inside `rect` (finer edges). Refused when it selects something else than the selection there, or when the selection changed since `key` → {activeMask}",
            has_active,
            |s, p| {
                let c = "mask.setDetail";
                let rect = rect_param(p, "rect", c)?.ok_or_else(|| bad(c, "missing `rect`"))?;
                let (w, h, cov) = bitmap_param(p, c)?.ok_or_else(|| bad(c, "missing `bitmap`"))?;
                let mut patch = lightcraft_develop::SegMask::from_coverage(BITMAP_SIDE, w, h, &cov)
                    .ok_or_else(|| bad(c, "bitmap `data` doesn't match its width × height"))?;
                patch.rect = Some(rect);
                let key = p.get("key").and_then(Value::as_str).map(str::to_owned);
                let mid = mask_id(p, s.active_mask, c)?;
                masks_edit(s, c, "AI Mask Detail", |masks, _| {
                    let i = find(masks, mid, c)?;
                    let k = object_component(&masks[i], p, c)?;
                    let Some(MaskShape::Object { seg: Some(seg), detail, .. }) = masks[i].components.get_mut(k).map(|x| &mut x.shape) else {
                        return Err(bad(c, format!("component {k} is not an Object selection")));
                    };
                    if key.as_ref().is_some_and(|key| *key != seg_key(seg)) {
                        return Err(bad(c, "the selection changed since its detail was asked for"));
                    }
                    if !detail_agrees(seg, &patch, rect) {
                        return Err(bad(c, "the zoomed-in pass selected something else than the selection"));
                    }
                    *detail = vec![patch.clone()];
                    Ok(())
                })
            }
        ),
        cmd!(
            "mask.setObject",
            "Set Object Selection",
            [],
            None,
            "{id?: maskId, component?: index (default: the mask's last Object component), bitmap: {width, height, data}, points?, exclude?: [[x,y],…], photo?: id (default the active photo; another photo's mask needs `id`), join?: bool}. Replaces an Object selection with a bitmap computed outside the engine (see `mask.inputImage`); the taps are kept so their dots show → {activeMask}. `join`: a selection a paste left to be made again (`develop.paste` → `ai`): its step joins the paste's while nothing else was done since, and a part that has its selection already (the paste was undone) is refused",
            has_active,
            |s, p| {
                let c = "mask.setObject";
                let seg = bitmap_seg(p, c)?.ok_or_else(|| bad(c, "missing `bitmap`"))?;
                let photo = photo_or_active(s, p, c)?;
                let mid = mask_id(p, if s.active() == Some(photo) { s.active_mask } else { None }, c)?;
                let (taps, out) = (points(p, "points"), points(p, "exclude"));
                let join = bool_or(p, "join", false);
                let set = |s: &mut Session| {
                    masks_edit_on(s, photo, "Object Mask", |masks, _| {
                        let i = find(masks, mid, c)?;
                        let k = match p.get("component").and_then(Value::as_u64).and_then(|k| usize::try_from(k).ok()) {
                            Some(k) => k,
                            None => masks[i]
                                .components
                                .iter()
                                .rposition(|x| matches!(x.shape, MaskShape::Object { .. }))
                                .ok_or_else(|| bad(c, "the mask has no Object selection (add one first)"))?,
                        };
                        match masks[i].components.get_mut(k).map(|x| &mut x.shape) {
                            Some(MaskShape::Object { seg: Some(_), .. }) if join => {
                                Err(bad(c, format!("component {k} has its selection already (the paste was undone, or it was made again)")))
                            }
                            Some(MaskShape::Object { hint, exclude, seg: old, detail, .. }) => {
                                (*hint, *exclude, *old) = (taps, out, Some(seg));
                                detail.clear();
                                Ok(())
                            }
                            _ => Err(bad(c, format!("component {k} is not an Object selection"))),
                        }
                    })
                };
                if join { s.joining(set) } else { set(s) }
            }
        ),
        cmd!(
            "mask.refineDetail",
            "Refine AI Mask Detail",
            [],
            None,
            "{id?: maskId, component?} — a zoomed-in SAM 3 pass over an Object/Describe selection (default: the mask's last one): the photo around it is analyzed again at a higher resolution, in the background; the mask updates when it's done → {started}",
            has_active,
            |s, p| {
                let c = "mask.refineDetail";
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let mid = mask_id(p, s.active_mask, c)?;
                let d = s.develop_of(id).unwrap_or_default();
                let m = d.masks.iter().find(|m| m.id == mid).ok_or_else(|| bad(c, format!("no mask {mid}")))?;
                let k = match optional_index(p, "component", c)? {
                    Some(k) => k,
                    None => m
                        .components
                        .iter()
                        .rposition(|x| matches!(x.shape, MaskShape::Object { .. } | MaskShape::Prompt { .. }))
                        .ok_or_else(|| bad(c, "the mask has no Object or Describe selection"))?,
                };
                let started = segment(s, |s| s.segment_detail(id, mid, k))?;
                Ok(json!({"started": started}))
            }
        ),
        cmd!(
            query "segment.prepare",
            "Prepare AI Masks",
            [],
            None,
            "{} — load SAM 3 and analyze the active photo in the background, so Object clicks are instant → {busy}",
            has_active,
            |s, _| {
                let c = "segment.prepare";
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                segment(s, |s| s.segment_prepare(id))?;
                Ok(json!({"busy": s.segmenter.busy()}))
            }
        ),
        cmd!(
            query "segment.model.status",
            "AI Mask Model Status",
            [],
            None,
            "{} — whether this build has AI masks, whether the SAM 3 model is installed (and where), loaded, busy, where it runs and how long the last photo took, and the download's progress → {available, installed, dir, loaded, busy, analyzing, runOn (auto | cpu: segment.settings), backend: {device (what runs the backbone: a GPU's name, Metal GPU or CPU; null until loaded), runtime (wgpu|candle), heads (CPU|Metal GPU, and which of the parts after the backbone the GPU accelerator runs, e.g. `CPU; the necks on the GPU`), fallback (why the backbone is not on the GPU), encodeMs (last backbone run), analyzeMs (last photo's analysis before the first click)}, sizeBytes, license, licenseUrl, mirrors, download: {running, done, total, file, error, finished}}",
            super::always,
            |s, _| {
                let g = &s.segmenter;
                Ok(json!({
                    "available": crate::segment::Segmenter::AVAILABLE,
                    "installed": g.installed(),
                    "dir": g.dir.as_ref().map(|d| d.display().to_string()),
                    "remote": g.remote_endpoint(),
                    "loaded": g.loaded(),
                    "busy": g.busy(),
                    "analyzing": g.analyzing(),
                    "runOn": g.run_on().name(),
                    "backend": g.backend(),
                    "sizeBytes": crate::segment::MODEL_BYTES,
                    "license": crate::segment::LICENSE_NAME,
                    "licenseUrl": crate::segment::LICENSE_URL,
                    "mirrors": g.mirrors().len(),
                    "download": g.download_status(),
                }))
            }
        ),
        cmd!(
            query "segment.settings",
            "AI Mask Settings",
            [],
            None,
            "{runOn?: auto | cpu} → {runOn} — where SAM 3 runs (Settings → Performance → AI masks): `auto` (the default) the GPU when there is one (Metal on macOS; elsewhere the parts LightCraft's wgpu kernels run, while GPU rendering is allowed, and the rest on the CPU: `segment.model.status` → `backend` says which), `cpu` all of it on the CPU on every platform (for a GPU that can't run it). Local inference only: a remote worker (`LIGHTCRAFT_SAM3_REMOTE`) runs on its Mac's Metal device either way. Kept with the app's settings; a loaded model moves at its next request",
            super::always,
            |s, p| {
                let c = "segment.settings";
                if let Some(v) = p.get("runOn") {
                    let run_on = v.as_str().and_then(crate::segment::RunOn::parse).ok_or_else(|| bad(c, "`runOn` must be auto or cpu"))?;
                    s.segmenter.set_run_on(run_on).map_err(ai_err)?;
                }
                Ok(json!({"runOn": s.segmenter.run_on().name()}))
            }
        ),
        cmd!(
            query "segment.model.download",
            "Download AI Mask Model",
            [],
            None,
            "{acknowledged: true} — download the SAM 3 model (about 3.4 GB, Meta's SAM License, not LightCraft's) in the background, from the configured mirrors; only after the user agreed to it. Watch segment.model.status; segment.model.cancel stops it (it resumes later) → {started, installed, downloading}",
            super::always,
            |s, p| {
                let c = "segment.model.download";
                if p.get("acknowledged").and_then(Value::as_bool) != Some(true) {
                    return Err(bad(
                        c,
                        format!(
                            "the SAM 3 model is a {:.1} GB download under Meta's {} ({}): pass `acknowledged: true` once the user has agreed to download it",
                            crate::segment::MODEL_BYTES as f64 / 1e9,
                            crate::segment::LICENSE_NAME,
                            crate::segment::LICENSE_URL
                        ),
                    ));
                }
                let started = s.segmenter.start_download(&s.activity).map_err(ai_err)?;
                Ok(json!({"started": started, "installed": s.segmenter.installed(), "downloading": s.segmenter.download_status().running}))
            }
        ),
        cmd!(
            query "segment.model.cancel",
            "Cancel AI Mask Model Download",
            [],
            None,
            "{} — stop the SAM 3 download (what has arrived is kept, and a new download resumes from it) → {cancelled}",
            super::always,
            |s, _| Ok(json!({"cancelled": s.segmenter.cancel_download()}))
        ),
        cmd!(
            "mask.setDepth",
            "Follow Depth",
            [],
            None,
            "{id?, component?: index (0), on?: bool (true), at?: [x,y] | null, reach?: 0..100, wrap?: 0..100, shading?: 0..100, angle?: -180..180} a drawn part (brush, linear, radial) follows the photo's depth: it stays on the surface at `at` (a point on the photo; null, the default: the part's own pin), within `reach` in front of and behind it (100: every depth); `wrap` bends the shape over that surface as light from `angle` (degrees clockwise from the top) falls on it, and `shading` takes it off what is turned away. A part that didn't follow depth starts from a new part's settings; `on: false` makes it the plain shape again. Needs the photo's depth (its own or lensBlur.estimate's), and is the plain shape until there is one → {activeMask, depth, hasDepth}",
            has_active,
            |s, p| {
                let c = "mask.setDepth";
                let mid = mask_id(p, s.active_mask, c)?;
                let k = optional_index(p, "component", c)?.unwrap_or(0);
                let on = bool_or(p, "on", true);
                let mut now = None;
                let mut out = masks_edit(s, c, "Follow Depth", |masks, _| {
                    let i = find(masks, mid, c)?;
                    let part = masks[i].components.get_mut(k).ok_or_else(|| bad(c, "no such component"))?;
                    if !can_follow(&part.shape) {
                        return Err(bad(c, "only a brush, linear or radial part can follow depth"));
                    }
                    part.depth = if on {
                        let mut d = part.depth.unwrap_or_else(|| DepthFollow::for_new(&part.shape));
                        set_depth(&mut d, p, c)?;
                        Some(d)
                    } else {
                        None
                    };
                    now = part.depth;
                    Ok(())
                })?;
                let has = s.active().is_some_and(|id| s.depth_source(id).is_some());
                if let Some(o) = out.as_object_mut() {
                    o.insert("depth".into(), json!(now));
                    o.insert("hasDepth".into(), json!(has));
                }
                Ok(out)
            }
        ),
        cmd!(
            query "mask.shapeControls",
            "Mask Shape Controls",
            [],
            None,
            "{id?} → {refine: Refine Edges, mask: [Refine Edges, Shift Edge, Feather], components: [{component, kind, controls, canFollowDepth: a drawn part, depth: null or how it follows the photo's depth}]} the mask's own controls besides its adjustments (each a control spec with its `value`): the whole mask's Refine Edges, Shift Edge (−100 shrinks … 100 grows) and Feather, a luminance range's bounds and smoothness, a colour range's refine, an AI selection's edge, a part's Depth Reach, Follow Surface, Shading and Light Angle while it follows depth (`mask.setDepth`); `mask.setShapeControl` sets them",
            has_active,
            |s, p| {
                let c = "mask.shapeControls";
                let mid = mask_id(p, s.active_mask, c)?;
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let d = s.develop_of(id).unwrap_or_default();
                let m = d.masks.iter().find(|m| m.id == mid).ok_or_else(|| bad(c, format!("no mask {mid}")))?;
                let spec = |spec: &lightcraft_develop::ControlSpec, value: f64| {
                    let mut v = serde_json::to_value(spec).unwrap_or_default();
                    v["section"] = json!("mask");
                    v["value"] = json!(value);
                    v
                };
                let components: Vec<Value> = m
                    .components
                    .iter()
                    .enumerate()
                    .map(|(k, part)| {
                        let kind = serde_json::to_value(&part.shape).ok().and_then(|v| v.get("kind").cloned()).unwrap_or(Value::Null);
                        let controls: Vec<Value> = controls::component_controls(part).iter().map(|(sp, v)| spec(sp, *v)).collect();
                        json!({"component": k, "kind": kind, "controls": controls, "canFollowDepth": can_follow(&part.shape), "depth": part.depth})
                    })
                    .collect();
                let whole: Vec<Value> = controls::mask_controls(m).iter().map(|(sp, v)| spec(sp, *v)).collect();
                Ok(json!({"refine": spec(&controls::MASK_REFINE, m.refine), "mask": whole, "components": components}))
            }
        ),
        cmd!(
            "mask.setShapeControl",
            "Set Mask Shape Control",
            [],
            None,
            "{id?, component?: index (none: the whole mask's `refine`, `shift` or `feather`), control, value} sets one of `mask.shapeControls`",
            has_active,
            |s, p| {
                let c = "mask.setShapeControl";
                let mid = mask_id(p, s.active_mask, c)?;
                let control = str_param(p, "control").ok_or_else(|| bad(c, "missing `control`"))?.to_string();
                let v = p.get("value").and_then(Value::as_f64).filter(|v| v.is_finite()).ok_or_else(|| bad(c, "missing number `value`"))?;
                let comp = p.get("component").and_then(Value::as_u64).map(|k| k as usize);
                masks_edit(s, c, "Edit Mask", |masks, _| {
                    let i = find(masks, mid, c)?;
                    let m = &mut masks[i];
                    match comp {
                        None => {
                            if !controls::set_mask_control(m, &control, v) {
                                return Err(bad(c, format!("a mask has no control `{control}`")));
                            }
                        }
                        Some(k) => {
                            let part = m.components.get_mut(k).ok_or_else(|| bad(c, "no such component"))?;
                            if !controls::set_component_control(part, &control, v) {
                                return Err(bad(c, format!("this part has no control `{control}`")));
                            }
                        }
                    }
                    Ok(())
                })
            }
        ),
        cmd!(
            "mask.pickDepth",
            "Pick Depth Range",
            [],
            None,
            "{id?, component?: index (none: the mask's last Depth Range part), x, y, x2?, y2?} — sets a Depth Range part's near and far ends from the photo's depth: a band around the depth at (x, y) (normalized image coordinates, as masks use), or with (x2, y2) the depths in the box between the two points (their 5th to 95th percentiles); its smoothness is kept. Fails when the photo has no depth (lensBlur.estimate makes it) → {activeMask, lo, hi} (0 near … 1 far)",
            has_active,
            |s, p| {
                let c = "mask.pickDepth";
                let mid = mask_id(p, s.active_mask, c)?;
                let num = |k: &str| p.get(k).and_then(Value::as_f64).filter(|v| v.is_finite());
                let a = Point::new(num("x").ok_or_else(|| bad(c, "missing number `x`"))?, num("y").ok_or_else(|| bad(c, "missing number `y`"))?);
                let b = match (num("x2"), num("y2")) {
                    (Some(x), Some(y)) => Point::new(x, y),
                    _ => a,
                };
                let comp = p.get("component").and_then(Value::as_u64).map(|k| k as usize);
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let d = s.develop_of(id).unwrap_or_default();
                let view = s.depth_view(id, &d, false).ok_or_else(|| bad(c, "the photo has no depth: estimate it first (lensBlur.estimate)"))?;
                let (lo, hi) =
                    lightcraft_pipeline::lensblur::picked_range(&view.within(a, b)).ok_or_else(|| bad(c, "that point is off the photo"))?;
                let mut out = masks_edit(s, c, "Pick Depth Range", |masks, _| {
                    let i = find(masks, mid, c)?;
                    let parts = &mut masks[i].components;
                    let k = match comp {
                        Some(k) => k,
                        None => parts
                            .iter()
                            .rposition(|x| matches!(x.shape, MaskShape::DepthRange { .. }))
                            .ok_or_else(|| bad(c, "the mask has no Depth Range part"))?,
                    };
                    let part = parts.get_mut(k).ok_or_else(|| bad(c, "no such component"))?;
                    match &mut part.shape {
                        MaskShape::DepthRange { lo: l, hi: h, .. } => {
                            (*l, *h) = (lo, hi);
                            Ok(())
                        }
                        _ => Err(bad(c, "that part isn't a Depth Range")),
                    }
                })?;
                if let Some(o) = out.as_object_mut() {
                    o.insert("lo".into(), json!(lo));
                    o.insert("hi".into(), json!(hi));
                }
                Ok(out)
            }
        ),
        cmd!(
            "mask.refine",
            "Refine Mask Edges",
            [],
            None,
            "{id?, value: 0..100, interaction?: number} — the mask's edges snap to the photo's (guided filter; rendered on the CPU)",
            has_active,
            |s, p| {
                let v = f64_or(p, "value", 0.0).clamp(0.0, 100.0);
                let mid = mask_id(p, s.active_mask, "mask.refine")?;
                masks_edit(s, "mask.refine", "Refine Edges", |masks, _| {
                    let i = find(masks, mid, "mask.refine")?;
                    masks[i].refine = v;
                    Ok(())
                })
            }
        ),
        cmd!(
            "mask.adjust",
            "Set Mask Adjustments",
            [],
            None,
            "{id?, values: {exposure, contrast, highlights, shadows, whites, blacks, temp, tint, texture, clarity, dehaze, hue, saturation, sharpness, noise, moire, defringe, lens_blur, lens_blur_off, lens_blur_outside, lens_blur_boost, lens_blur_transition, blur, blur_style (gaussian, lens, motion, spin, zoom), blur_angle, blur_center_x, blur_center_y, smooth (Smooth Tone 0..100), smooth_detail (Fine Detail -100..100), smooth_size (Detail Size 0..100, 50), color_hue, color_sat, amount}, interaction?: number}",
            has_active,
            |s, p| {
                let vals = p.get("values").cloned().ok_or_else(|| bad("mask.adjust", "missing values"))?;
                let mid = mask_id(p, s.active_mask, "mask.adjust")?;
                masks_edit(s, "mask.adjust", "Mask Adjustment", |masks, _| {
                    let i = find(masks, mid, "mask.adjust")?;
                    let mut v = serde_json::to_value(masks[i].adjust).unwrap_or_default();
                    lightcraft_develop::presets::deep_merge(&mut v, &vals);
                    let a: LocalAdjustments = serde_json::from_value(v).map_err(|e| bad("mask.adjust", e.to_string()))?;
                    masks[i].adjust = clamp_local(a);
                    Ok(())
                })
            }
        ),
        cmd!(
            query "mask.controls",
            "List Mask Adjustments",
            [],
            None,
            "{id?} → [{id, label, min, max, default, step, decimals, track, value}] the mask's Amount and local adjustment sliders with its values (ids as `mask.adjust` takes them)",
            has_active,
            |s, p| {
                let c = "mask.controls";
                let mid = mask_id(p, s.active_mask, c)?;
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let d = s.develop_of(id).unwrap_or_default();
                let m = d.masks.iter().find(|m| m.id == mid).ok_or_else(|| bad(c, format!("no mask {mid}")))?;
                let values = serde_json::to_value(m.adjust).unwrap_or_default();
                let specs = std::iter::once(&lightcraft_develop::controls::LOCAL_AMOUNT).chain(lightcraft_develop::controls::LOCAL.iter());
                Ok(Value::Array(
                    specs
                        .map(|spec| {
                            let mut v = serde_json::to_value(spec).unwrap_or_default();
                            v["section"] = json!("mask");
                            v["value"] = values.get(spec.id).cloned().unwrap_or(json!(spec.default));
                            v
                        })
                        .collect(),
                ))
            }
        ),
        cmd!("mask.select", "Select Mask", [], None, "{id|null}", has_active, |s, p| {
            s.active_mask = optional_mask_id(p, "mask.select")?;
            ok()
        }),
        cmd!("mask.delete", "Delete Mask", [], None, "{id?}", has_active, |s, p| {
            let mid = mask_id(p, s.active_mask, "mask.delete")?;
            masks_edit(s, "mask.delete", "Delete Mask", |masks, active| {
                let i = find(masks, mid, "mask.delete")?;
                masks.remove(i);
                // deleting another mask (by id) keeps the selection
                if *active == Some(mid) {
                    *active = masks.last().map(|m| m.id);
                }
                Ok(())
            })
        }),
        cmd!("mask.deleteAll", "Delete All Masks", [], None, "{}", has_active, |s, _| {
            masks_edit(s, "mask.deleteAll", "Delete All Masks", |masks, active| {
                masks.clear();
                *active = None;
                Ok(())
            })
        }),
        cmd!("mask.rename", "Rename Mask", [], None, "{id?, name}", has_active, |s, p| {
            let name = str_param(p, "name").ok_or_else(|| bad("mask.rename", "missing name"))?.to_string();
            let mid = mask_id(p, s.active_mask, "mask.rename")?;
            masks_edit(s, "mask.rename", "Rename Mask", |masks, _| {
                let i = find(masks, mid, "mask.rename")?;
                masks[i].name = name;
                Ok(())
            })
        }),
        cmd!(
            "mask.invert",
            "Invert Mask",
            [],
            None,
            "{id?} what the mask selects turns inside out in its parts (the first part inverts, a later add becomes a subtract and back, an intersect an add of its inverse; Shift Edge changes sign), so parts added or painted later act on what the photo shows; a mask with the mask-level `invert` flag drops it instead",
            has_active,
            |s, p| {
                let mid = mask_id(p, s.active_mask, "mask.invert")?;
                masks_edit(s, "mask.invert", "Invert Mask", |masks, _| {
                    let i = find(masks, mid, "mask.invert")?;
                    masks[i].invert_visible();
                    Ok(())
                })
            }
        ),
        cmd!("mask.visible", "Show/Hide Mask", [], None, "{id?, visible?: bool}", has_active, |s, p| {
            let mid = mask_id(p, s.active_mask, "mask.visible")?;
            masks_edit(s, "mask.visible", "Toggle Mask", |masks, _| {
                let i = find(masks, mid, "mask.visible")?;
                masks[i].visible = bool_or(p, "visible", !masks[i].visible);
                Ok(())
            })
        }),
        cmd!(
            "mask.setFollow",
            "Follow in Clip",
            [],
            None,
            "{id?, follow?: bool (default: toggle)}: on a clip, the mask follows what is under it from frame to frame (a native frontend tracks the area and moves the mask's gradients and strokes with it); nothing on a photo. One undo step",
            has_active,
            |s, p| {
                let mid = mask_id(p, s.active_mask, "mask.setFollow")?;
                masks_edit(s, "mask.setFollow", "Follow in Clip", |masks, _| {
                    let i = find(masks, mid, "mask.setFollow")?;
                    masks[i].follow = bool_or(p, "follow", !masks[i].follow);
                    Ok(())
                })
            }
        ),
        cmd!(
            "mask.duplicate",
            "Duplicate Mask",
            [],
            None,
            "{id?, invert?: bool (Duplicate and Invert)} — the copy goes right after the original and is selected",
            has_active,
            |s, p| {
                let mid = mask_id(p, s.active_mask, "mask.duplicate")?;
                let invert = bool_or(p, "invert", false);
                let next = s.active().and_then(|id| s.develop_of(id)).map(|d| d.next_mask_id()).unwrap_or(1);
                let label = if invert { "Duplicate and Invert Mask" } else { "Duplicate Mask" };
                masks_edit(s, "mask.duplicate", label, |masks, active| {
                    let i = find(masks, mid, "mask.duplicate")?;
                    let mut m = masks[i].clone();
                    m.id = next;
                    m.name = format!("{} copy", m.name);
                    if invert {
                        m.invert_visible();
                    }
                    masks.insert(i + 1, m);
                    *active = Some(next);
                    Ok(())
                })
            }
        ),
        cmd!(
            "mask.component",
            "Edit Mask Component",
            [],
            None,
            "{id?, component: index, action: invert|duplicate|delete|rename|op, name? (rename; empty clears), op?: add|subtract|intersect} — one component of a mask (deleting the last one deletes the mask)",
            has_active,
            |s, p| {
                let c = "mask.component";
                let mid = mask_id(p, s.active_mask, c)?;
                let k = optional_index(p, "component", c)?.ok_or_else(|| bad(c, "missing component"))?;
                let action = str_param(p, "action").ok_or_else(|| bad(c, "missing action"))?.to_string();
                let op: Option<MaskOp> = match p.get("op") {
                    Some(v) => Some(serde_json::from_value(v.clone()).map_err(|e| bad(c, e.to_string()))?),
                    None => None,
                };
                let label = match action.as_str() {
                    "invert" => "Invert Component",
                    "duplicate" => "Duplicate Component",
                    "delete" => "Delete Component",
                    "rename" => "Rename Component",
                    "op" => "Change Component Mode",
                    a => return Err(bad(c, format!("unknown action {a:?} (invert|duplicate|delete|rename|op)"))),
                };
                masks_edit(s, c, label, |masks, active| {
                    let i = find(masks, mid, c)?;
                    let comps = &mut masks[i].components;
                    let comp = comps.get_mut(k).ok_or_else(|| bad(c, "no such component"))?;
                    match action.as_str() {
                        "invert" => comp.invert = !comp.invert,
                        "rename" => comp.name = str_param(p, "name").map(str::trim).filter(|n| !n.is_empty()).map(str::to_string),
                        // (the first part is what the others add to, take from or intersect with: it always adds)
                        "op" if k == 0 => return Err(bad(c, "the first part of a mask always adds")),
                        "op" => comp.op = op.ok_or_else(|| bad(c, "missing op"))?,
                        "duplicate" => {
                            let copy = comp.clone();
                            comps.insert(k + 1, copy);
                        }
                        _ => {
                            comps.remove(k);
                            if let Some(first) = comps.first_mut() {
                                // the render reads the first part as an Add whatever it says: say so, or the "−" on
                                // the part that took its place would be a lie (it now selects what it took away)
                                first.op = MaskOp::Add;
                            } else {
                                masks.remove(i);
                                *active = masks.last().map(|m| m.id);
                            }
                        }
                    }
                    Ok(())
                })
            }
        ),
        cmd!("mask.move", "Move Mask", [], None, "{id?, to?: index (0 = top), delta?: ±n} — reorder the masks list", has_active, |s, p| {
            let mid = mask_id(p, s.active_mask, "mask.move")?;
            let mut masks = s.active().and_then(|id| s.develop_of(id)).map(|d| d.masks.clone()).unwrap_or_default();
            let i = find(&mut masks, mid, "mask.move")?;
            let to = match (p.get("to").and_then(Value::as_i64), p.get("delta").and_then(Value::as_i64)) {
                (Some(t), _) => t,
                // (an agent's delta can be anything: saturate rather than overflow)
                (None, Some(d)) => (i as i64).saturating_add(d),
                (None, None) => return Err(bad("mask.move", "give `to` (index) or `delta`")),
            }
            .clamp(0, masks.len() as i64 - 1) as usize;
            if to == i {
                return Ok(json!({"activeMask": s.active_mask}));
            }
            masks_edit(s, "mask.move", "Reorder Masks", |masks, _| {
                let i = find(masks, mid, "mask.move")?;
                let m = masks.remove(i);
                masks.insert(to, m);
                Ok(())
            })
        }),
        // ---- Remove tool (spots)
        cmd!(
            "spot.findDust",
            "Find Dust Spots",
            [],
            None,
            "{sensitivity?: 0..100 (50), add?: bool (true)} — find sensor-dust spots (small soft dark spots on smooth areas) and add a heal spot on each (one undo step) → {spots: [{x, y, size}], added}",
            has_active,
            |s, p| {
                let c = "spot.findDust";
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                // the uncropped photo, so positions are the spots' own coordinates
                let job = s.render_job(id, 1600, 1600, false, false).ok_or_else(|| bad(c, "no photo"))?;
                let img = job.run().rendered.map_err(|e| bad(c, e))?.image;
                let found = lightcraft_pipeline::dust::detect(&img, f64_or(p, "sensitivity", 50.0) as f32);
                let out: Vec<Value> = found.iter().map(|d| json!({"x": d.x, "y": d.y, "size": d.radius})).collect();
                if !p.get("add").and_then(Value::as_bool).unwrap_or(true) || found.is_empty() {
                    return Ok(json!({"spots": out, "added": 0}));
                }
                let mut dd = (*s.develop_of(id).unwrap_or_default()).clone();
                let base = Spot::default();
                for d in &found {
                    let mut spot = Spot {
                        mode: SpotMode::Heal,
                        points: vec![Point::new(d.x, d.y)],
                        size: d.radius.clamp(SPOT_SIZE.0, SPOT_SIZE.1),
                        feather: base.feather,
                        opacity: 100.0,
                        source_offset: None,
                        fill: None,
                        shape: None,
                    };
                    spot.source_offset = pick_source(s, id, &dd, &spot, None);
                    dd.spots.push(spot);
                }
                s.set_develop(id, dd, "Find Dust Spots")?;
                Ok(json!({"spots": out, "added": found.len()}))
            }
        ),
        cmd!(
            "spot.findBlemishes",
            "Find Blemishes",
            [],
            None,
            "{sensitivity?: 0..100 (50), add?: bool (true), maxPerFace?: 1..20 (6)} — find small blemishes (darker or redder round spots on skin) on the faces of the active photo and add a heal spot on each (one undo step); needs the YuNet face detector (`faces.models.download {id: \"yunet-2023mar\"}`). Faces narrower than 160 px at 1600 px, and faces with more than 12 candidates (stubble, freckles, pores), get none → {faces, spots: [{x, y, size, face}], added}",
            has_active,
            |s, p| {
                let c = "spot.findBlemishes";
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let detector = super::face_detect::detector(s).map_err(|e| e.into_error(c))?;
                // the uncropped photo, so positions are the spots' own coordinates
                let job = s.render_job(id, 1600, 1600, false, false).ok_or_else(|| bad(c, "no photo"))?;
                let img = job.run().rendered.map_err(|e| bad(c, e))?.image;
                let rgb: Vec<u8> = img.data.iter().flat_map(|px| [px[0], px[1], px[2]]).collect();
                let faces =
                    detector.detect(&rgb, img.width, img.height, &lightcraft_faces::yunet::Options::default()).map_err(|e| bad(c, e.to_string()))?;
                let boxes: Vec<lightcraft_pipeline::blemish::FaceBox> = faces
                    .iter()
                    .map(|f| lightcraft_pipeline::blemish::FaceBox {
                        x0: f64::from(f.x0),
                        y0: f64::from(f.y0),
                        x1: f64::from(f.x1),
                        y1: f64::from(f.y1),
                        landmarks: f.landmarks.map(|(x, y)| (f64::from(x), f64::from(y))),
                    })
                    .collect();
                let max_per_face = (f64_or(p, "maxPerFace", 6.0) as usize).clamp(1, 20);
                let mut found = lightcraft_pipeline::blemish::detect(&img, &boxes, f64_or(p, "sensitivity", 50.0) as f32);
                let mut per_face = std::collections::BTreeMap::new();
                found.retain(|b| {
                    let n = per_face.entry(b.face).or_insert(0usize);
                    *n += 1;
                    *n <= max_per_face
                });
                let out: Vec<Value> = found.iter().map(|b| json!({"x": b.x, "y": b.y, "size": b.radius, "face": b.face})).collect();
                if !p.get("add").and_then(Value::as_bool).unwrap_or(true) || found.is_empty() {
                    return Ok(json!({"faces": boxes.len(), "spots": out, "added": 0}));
                }
                let mut dd = (*s.develop_of(id).unwrap_or_default()).clone();
                let base = Spot::default();
                for b in &found {
                    let mut spot = Spot {
                        mode: SpotMode::Heal,
                        points: vec![Point::new(b.x, b.y)],
                        size: b.radius.clamp(SPOT_SIZE.0, SPOT_SIZE.1),
                        feather: base.feather,
                        opacity: 100.0,
                        source_offset: None,
                        fill: None,
                        shape: None,
                    };
                    spot.source_offset = pick_source(s, id, &dd, &spot, None);
                    dd.spots.push(spot);
                }
                s.set_develop(id, dd, "Find Blemishes")?;
                Ok(json!({"faces": boxes.len(), "spots": out, "added": found.len()}))
            }
        ),
        cmd!(
            "spot.add",
            "Add Remove Spot",
            [],
            None,
            "{mode?: remove|heal|clone|fill (content-aware), points: [[x,y],…] | bitmap: {width, height, data} (Tap to Remove: a selection of the photo as `mask.inputImage` shows it; the object is the area), size?: fraction of long edge, feather?, opacity?, source?: [dx,dy] (default: the best match nearby), ai?: bool (Remove only: the AI Remove model paints the fill), quality?: `fast` (MI-GAN, default) | `high` (LaMa: larger, slower, better on textures and big areas; needs its model) | `ultra` (experimental: a diffusion model, Stable Diffusion 1.5 Inpainting or what `crop.expandModels` offers here; gigabytes, tens of seconds, and on the tests so far no better than `high`: it can paint objects into the hole), wait?: bool (default true: the fill is painted before the command answers; false: the spot is added at once, filled like a plain Remove, and the fill follows on a worker as its own undo step, `AI Remove`, with a row in the activity stack whose cancel takes the spot back too, as if it had not been added)} — selects the new spot and returns {index, sourceResolved?} (and started: true and row: its id in the activity stack with wait: false). For remove, heal and clone, sourceResolved is false when the spot was saved without a fixed source offset. Fill, and Remove with `ai`, omit the field",
            has_active,
            |s, p| {
                let mode: SpotMode =
                    serde_json::from_value(p.get("mode").cloned().unwrap_or(json!("remove"))).map_err(|e| bad("spot.add", e.to_string()))?;
                let mut pts: Vec<Point> = p
                    .get("points")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|q| Some(Point::new(q.get(0)?.as_f64()?, q.get(1)?.as_f64()?))).collect())
                    .unwrap_or_default();
                // Tap to Remove: the tapped object's shape is the area; the points are its centre and its box
                let selection = bitmap_selection(p, "spot.add")?;
                if let Some(sel) = &selection {
                    pts = vec![Point::new(sel.center.0, sel.center.1), Point::new(sel.bbox[0], sel.bbox[1]), Point::new(sel.bbox[2], sel.bbox[3])];
                }
                if pts.is_empty() {
                    return Err(bad("spot.add", "missing points (or a bitmap)"));
                }
                let d = Spot::default();
                // (a shape's size is how far past the object's edge it reaches: a hair, not a brush)
                let size = f64_or(p, "size", if selection.is_some() { 0.004 } else { d.size }).clamp(SPOT_SIZE.0, SPOT_SIZE.1);
                let id = s.active().ok_or_else(|| bad("spot.add", "no active photo"))?;
                let mut spot = Spot {
                    mode,
                    // a tapped object's centre and box stay as they are; a brushed stroke is thinned
                    points: if selection.is_some() { pts } else { thin_spot_points(&pts, size, super::develop::crop_dims(s, id)) },
                    size,
                    feather: f64_or(p, "feather", d.feather).clamp(0.0, 100.0),
                    opacity: f64_or(p, "opacity", d.opacity).clamp(0.0, 100.0),
                    source_offset: point(p, "source"),
                    fill: None,
                    shape: selection.map(|s| s.mask),
                };
                let ai = p.get("ai").and_then(Value::as_bool).unwrap_or(false);
                if ai && mode != SpotMode::Remove {
                    return Err(bad("spot.add", "AI fills Remove spots only"));
                }
                let quality = remove_quality(p, "spot.add")?;
                let wait = bool_or(p, "wait", true);
                let mut dd = (*s.develop_of(id).unwrap_or_default()).clone();
                let uses_source = mode != SpotMode::Fill;
                if uses_source && spot.source_offset.is_none() && !ai {
                    // resolve the automatic source now: it gets a pin and stays put at every size
                    spot.source_offset = pick_source(s, id, &dd, &spot, None);
                }
                let index = dd.spots.len();
                let mut result = json!({"index": index});
                if uses_source && !ai {
                    result["sourceResolved"] = json!(spot.source_offset.is_some());
                }
                dd.spots.push(spot);
                if ai && wait {
                    s.erase_spot_with(id, &mut dd, index, quality).map_err(|e| bad("spot.add", e))?;
                }
                // (started before the spot is stored, so a network that isn't there refuses the whole command)
                let row =
                    if ai && !wait { Some(s.start_erase(id, &dd, index, quality, FillFor::Stroke).map_err(|e| bad("spot.add", e))?) } else { None };
                s.set_develop(id, dd, if ai && wait { "AI Remove" } else { "Remove" })?;
                s.active_spot = Some(index);
                if let Some(row) = row {
                    result["started"] = json!(true);
                    result["row"] = json!(row);
                }
                Ok(result)
            }
        ),
        CommandSpec {
            explicit_targets: true,
            ..cmd!(
                "spot.addMany",
                "Add Spots",
                [],
                None,
                "{id?: photo (default the active one), spots: [{points: [[x,y],…] (one point, or a stroke along a hair or scratch), size: fraction of the long edge, mode?: heal (default) | clone | remove | fill, feather?, opacity?, source?: [dx,dy]}], label?: the undo step's name (default \"Add Spots\")}: spots a frontend's own detector found (dust, hairs and scratches on a film scan), added to the photo as one undo step; a spot without `source` (but a fill) gets the best match nearby now, so it has a pin and stays put. At most 500 at once and 2000 on a photo → {added, first: index of the first new spot}",
                has_active,
                |s, p| {
                    let c = "spot.addMany";
                    let id = target_photo(s, p, c)?;
                    let list = p.get("spots").and_then(Value::as_array).ok_or_else(|| bad(c, "missing `spots` (a list)"))?;
                    if list.len() > ADD_MANY_MAX {
                        return Err(bad(c, format!("at most {ADD_MANY_MAX} spots at once")));
                    }
                    let mut dd = (*s.develop_of(id).unwrap_or_default()).clone();
                    let first = dd.spots.len();
                    if first.saturating_add(list.len()) > SPOTS_ON_A_PHOTO {
                        return Err(bad(c, format!("a photo holds at most {SPOTS_ON_A_PHOTO} spots")));
                    }
                    if list.is_empty() {
                        return Ok(json!({"added": 0, "first": first}));
                    }
                    let d = Spot::default();
                    for (k, q) in list.iter().enumerate() {
                        let points: Vec<Point> = q
                            .get("points")
                            .and_then(Value::as_array)
                            .map(|a| a.iter().filter_map(|v| Some(Point::new(v.get(0)?.as_f64()?, v.get(1)?.as_f64()?))).collect())
                            .unwrap_or_default();
                        if points.is_empty() {
                            return Err(bad(c, format!("spot {k} has no points")));
                        }
                        let mode: SpotMode = match q.get("mode") {
                            None | Some(Value::Null) => SpotMode::Heal,
                            Some(v) => serde_json::from_value(v.clone()).map_err(|e| bad(c, format!("spot {k}: {e}")))?,
                        };
                        let mut spot = Spot {
                            mode,
                            points,
                            size: f64_or(q, "size", d.size).clamp(SPOT_SIZE.0, SPOT_SIZE.1),
                            feather: f64_or(q, "feather", d.feather).clamp(0.0, 100.0),
                            opacity: f64_or(q, "opacity", d.opacity).clamp(0.0, 100.0),
                            source_offset: point(q, "source"),
                            fill: None,
                            shape: None,
                        };
                        if spot.source_offset.is_none() && spot.mode != SpotMode::Fill {
                            // (resolved now, as `spot.add` does: a pin, and the same source at every size)
                            spot.source_offset = pick_source(s, id, &dd, &spot, None);
                        }
                        dd.spots.push(spot);
                    }
                    let label = str_param(p, "label").filter(|l| !l.is_empty()).unwrap_or("Add Spots").to_string();
                    s.set_develop(id, dd, &label)?;
                    Ok(json!({"added": list.len(), "first": first}))
                }
            )
        },
        cmd!(
            "spot.erase",
            "AI Remove Spot",
            [],
            None,
            "{index? (the selected spot), quality?: \"fast\" | \"high\" | \"ultra\" (as spot.add), wait?: bool (default true; false: the fill follows on a worker, as spot.add), photo?: id (default the active photo; another photo's spot needs `index`), join?: bool (a fill a paste left to be made again, `develop.paste` → `ai`: its step joins the paste's while nothing else was done since)} — (re)fills a Remove spot with the AI Remove model, e.g. after moving or resizing it",
            has_active,
            |s, p| {
                let c = "spot.erase";
                let id = photo_or_active(s, p, c)?;
                let i = match s.active() == Some(id) {
                    true => spot_index(s, p, c)?,
                    false => optional_index(p, "index", c)?.ok_or_else(|| bad(c, "give `index` for another photo's spot"))?,
                };
                let mut dd = (*s.develop_of(id).unwrap_or_default()).clone();
                if dd.spots.get(i).is_none_or(|sp| sp.mode != SpotMode::Remove) {
                    return Err(bad(c, "AI fills Remove spots only"));
                }
                let quality = remove_quality(p, c)?;
                let join = bool_or(p, "join", false);
                if !bool_or(p, "wait", true) {
                    let made_for = if join { FillFor::Pasted } else { FillFor::Spot };
                    let row = s.start_erase(id, &dd, i, quality, made_for).map_err(|e| bad(c, e))?;
                    return Ok(json!({"index": i, "started": true, "row": row}));
                }
                s.erase_spot_with(id, &mut dd, i, quality).map_err(|e| bad(c, e))?;
                let store = |s: &mut Session| s.set_develop(id, dd, "AI Remove");
                if join {
                    s.joining(store)?
                } else {
                    store(s)?
                }
                Ok(json!({"index": i}))
            }
        ),
        cmd!("spot.select", "Select Spot", [], None, "{index|null}", has_active, |s, p| {
            let n = spots_len(s);
            s.active_spot = match optional_index(p, "index", "spot.select")? {
                Some(i) if i < n => Some(i),
                Some(_) => return Err(bad("spot.select", "no such spot")),
                None => None,
            };
            Ok(json!({"activeSpot": s.active_spot}))
        }),
        cmd!(
            "spot.update",
            "Edit Spot",
            [],
            None,
            "{index? (the selected spot), move?: [dx,dy] (the target, normalized), source?: [dx,dy] (offset from the target), moveSource?: [dx,dy], size?, feather?, opacity?, mode?}",
            has_active,
            |s, p| {
                let c = "spot.update";
                let i = spot_index(s, p, c)?;
                let mode: Option<SpotMode> = match p.get("mode") {
                    Some(m) => Some(serde_json::from_value(m.clone()).map_err(|e| bad(c, e.to_string()))?),
                    None => None,
                };
                spots_edit(s, c, "Edit Spot", |spots| {
                    let sp = &mut spots[i];
                    if let Some(d) = point(p, "move") {
                        sp.points.iter_mut().for_each(|q| *q = Point::new(q.x + d.x, q.y + d.y));
                        // the source moves along (its offset is relative to the target); so does an
                        // AI fill, until `spot.erase` paints the new place
                        if let Some(f) = sp.fill.as_mut() {
                            f.rect = [f.rect[0] + d.x, f.rect[1] + d.y, f.rect[2] + d.x, f.rect[3] + d.y];
                        }
                        if let Some(r) = sp.shape.as_mut().and_then(|sh| sh.rect.as_mut()) {
                            *r = [r[0] + d.x, r[1] + d.y, r[2] + d.x, r[3] + d.y];
                        }
                    }
                    if let Some(o) = point(p, "source") {
                        sp.source_offset = Some(o);
                    }
                    if let Some(d) = point(p, "moveSource") {
                        let o = sp.source_offset.unwrap_or(Point::new(0.0, 0.0));
                        sp.source_offset = Some(Point::new(o.x + d.x, o.y + d.y));
                    }
                    if let Some(v) = p.get("size").and_then(Value::as_f64) {
                        sp.size = v.clamp(SPOT_SIZE.0, SPOT_SIZE.1);
                    }
                    if let Some(v) = p.get("feather").and_then(Value::as_f64) {
                        sp.feather = v.clamp(0.0, 100.0);
                    }
                    if let Some(v) = p.get("opacity").and_then(Value::as_f64) {
                        sp.opacity = v.clamp(0.0, 100.0);
                    }
                    if let Some(m) = mode {
                        sp.mode = m;
                    }
                    Ok(())
                })?;
                Ok(json!({"index": i}))
            }
        ),
        cmd!(
            "spot.refreshSource",
            "Refresh Source",
            [],
            None,
            "{index? (the selected spot)} — picks the next-best source away from the current one",
            has_active,
            |s, p| {
                let c = "spot.refreshSource";
                let i = spot_index(s, p, c)?;
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let dd = (*s.develop_of(id).unwrap_or_default()).clone();
                let spot = dd.spots[i].clone();
                let next = pick_source(s, id, &dd, &spot, spot.source_offset).ok_or_else(|| bad(c, "no other source fits in the photo"))?;
                spots_edit(s, c, "Refresh Source", |spots| {
                    spots[i].source_offset = Some(next);
                    Ok(())
                })?;
                Ok(json!({"index": i, "source": [next.x, next.y]}))
            }
        ),
        cmd!("spot.delete", "Delete Spot", [], None, "{index? (the selected spot)}", has_active, |s, p| {
            let c = "spot.delete";
            let i = spot_index(s, p, c)?;
            spots_edit(s, c, "Delete Spot", |spots| {
                spots.remove(i);
                Ok(())
            })?;
            s.active_spot = match s.active_spot {
                Some(a) if a == i => None,
                Some(a) if a > i => Some(a - 1),
                a => a,
            };
            ok()
        }),
        // ---- Red eye / pet eye
        cmd!(
            "redeye.add",
            "Add Red Eye Correction",
            [],
            None,
            "{center: [x,y] normalized, rx, ry: radii as fractions of the long edge, pet?: bool, pupilSize?: 0..100, darken?: 0..100} — the pupil inside is found automatically; returns {index}",
            has_active,
            |s, p| {
                let c = "redeye.add";
                let center = point(p, "center").ok_or_else(|| bad(c, "missing center"))?;
                let d = RedEye::default();
                let eye = RedEye {
                    center,
                    rx: f64_or(p, "rx", d.rx).clamp(1e-4, 0.5),
                    ry: f64_or(p, "ry", d.ry).clamp(1e-4, 0.5),
                    pupil_size: f64_or(p, "pupilSize", d.pupil_size).clamp(0.0, 100.0),
                    darken: f64_or(p, "darken", d.darken).clamp(0.0, 100.0),
                    pet: bool_or(p, "pet", false),
                    catchlight: None,
                };
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                if s.develop_of(id).is_some_and(|d| d.red_eye.len() >= MAX_RED_EYES) {
                    return Err(bad(c, format!("at most {MAX_RED_EYES} red eye corrections")));
                }
                let mut dd = (*s.develop_of(id).unwrap_or_default()).clone();
                dd.red_eye.push(eye);
                let n = dd.red_eye.len();
                s.set_develop(id, dd, if eye.pet { "Pet Eye" } else { "Red Eye" })?;
                Ok(json!({"index": n - 1}))
            }
        ),
        cmd!(
            "redeye.catchlight",
            "Pet Eye Catchlight",
            [],
            None,
            "{index, on?: bool (default true), offset?: [dx, dy] from the pupil centre in pupil radii (default [-0.35, -0.35])}",
            has_active,
            |s, p| {
                let c = "redeye.catchlight";
                let i = super::index_req(p, "index", c)?;
                let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
                let mut dd = (*s.develop_of(id).unwrap_or_default()).clone();
                let eye = dd.red_eye.get_mut(i).ok_or_else(|| bad(c, "no such eye"))?;
                if !eye.pet {
                    return Err(bad(c, "catchlights are for pet eyes"));
                }
                let off = point(p, "offset").or(eye.catchlight).unwrap_or(Point::new(-0.35, -0.35));
                eye.catchlight = bool_or(p, "on", true).then(|| Point::new(off.x.clamp(-1.0, 1.0), off.y.clamp(-1.0, 1.0)));
                s.set_develop(id, dd, "Catchlight")?;
                ok()
            }
        ),
        cmd!("redeye.delete", "Delete Red Eye Correction", [], None, "{index}", has_active, |s, p| {
            let c = "redeye.delete";
            let i = super::index_req(p, "index", c)?;
            let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
            let mut dd = (*s.develop_of(id).unwrap_or_default()).clone();
            if i >= dd.red_eye.len() {
                return Err(bad(c, "no such eye"));
            }
            dd.red_eye.remove(i);
            s.set_develop(id, dd, "Delete Red Eye")?;
            ok()
        }),
    ]
}

/// Spot radius limits (fraction of the long edge).
pub const SPOT_SIZE: (f64, f64) = (0.001, 0.25);

fn spots_len(s: &Session) -> usize {
    s.active().and_then(|id| s.develop_of(id)).map(|d| d.spots.len()).unwrap_or(0)
}

/// `index` from the params, else the selected spot.
/// `quality` of `spot.add` / `spot.erase`: how AI Remove paints (default fast).
fn remove_quality(p: &Value, c: &str) -> Result<crate::erase::RemoveQuality> {
    match p.get("quality").and_then(Value::as_str) {
        None => Ok(crate::erase::RemoveQuality::Fast),
        Some(q) => crate::erase::RemoveQuality::from_id(q).ok_or_else(|| bad(c, format!("unknown quality `{q}` (fast, high, ultra)"))),
    }
}

/// Most spots `spot.addMany` takes in one call, and most a photo holds after it.
const ADD_MANY_MAX: usize = 500;
const SPOTS_ON_A_PHOTO: usize = 2000;

/// The photo a call names (`id`, checked to be in the catalog), else the active one.
fn target_photo(s: &Session, p: &Value, c: &str) -> Result<crate::PhotoId> {
    match p.get("id") {
        None | Some(Value::Null) => s.active().ok_or_else(|| bad(c, "no active photo")),
        Some(v) => {
            let id = v.as_u64().map(crate::PhotoId).ok_or_else(|| bad(c, "`id` must be a photo id"))?;
            s.catalog.photo(id).map(|_| id).ok_or_else(|| bad(c, "no such photo"))
        }
    }
}

fn spot_index(s: &Session, p: &Value, c: &str) -> Result<usize> {
    let i = optional_index(p, "index", c)?.or(s.active_spot).ok_or_else(|| bad(c, "no spot selected (give `index`)"))?;
    if i >= spots_len(s) {
        return Err(bad(c, "no such spot"));
    }
    Ok(i)
}

fn spots_edit(s: &mut Session, c: &str, label: &str, f: impl FnOnce(&mut Vec<Spot>) -> Result<()>) -> Result<()> {
    let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
    let mut d = (*s.develop_of(id).unwrap_or_default()).clone();
    f(&mut d.spots)?;
    s.set_develop(id, d, label)
}

/// A brushed spot's points as stored: consecutive near-duplicates dropped and the stroke thinned to one point
/// every `size / 4` (long-edge units, like the mask brush's dabs), the first and the last point kept. `dims` is
/// the oriented photo's width and height: points are normalized per axis, so a distance counts in long-edge
/// units (issue #2359). A caller that records a point per frame (the app's brush, an agent replaying a pointer)
/// then stores a handful of points instead of dozens that all draw and render the same disc.
fn thin_spot_points(pts: &[Point], size: f64, (w, h): (f64, f64)) -> Vec<Point> {
    let long = w.max(h).max(1e-9);
    let (kx, ky) = (w / long, h / long);
    let dist = |a: Point, b: Point| ((b.x - a.x) * kx).hypot((b.y - a.y) * ky);
    let spacing = size / 4.0;
    let mut out: Vec<Point> = Vec::with_capacity(pts.len().min(64));
    for &q in pts {
        // `> 0.0` as well: with a zero size an exact repeat would otherwise count as a step
        if out.last().is_none_or(|&last| dist(last, q) > 0.0 && dist(last, q) >= spacing) {
            out.push(q);
        }
    }
    // the stroke reaches where it ended: a last point closer than the spacing takes the place of the one
    // before it (so a hold at the end doesn't leave a bump), unless it is at that one already
    if let Some(&end) = pts.last()
        && let Some(&last) = out.last()
        && dist(last, end) > 0.0
    {
        match out.len() {
            1 if dist(last, end) < spacing / 2.0 => {}
            1 => out.push(end),
            n => out[n - 1] = end,
        }
    }
    out
}

/// An automatic source for `spot` on photo `id` (a small proxy of the photo, framed by `d`).
fn pick_source(s: &mut Session, id: crate::PhotoId, d: &lightcraft_develop::DevelopSettings, spot: &Spot, avoid: Option<Point>) -> Option<Point> {
    let src = s.source_now(id, crate::media::SourceLevel::Thumb).ok()?;
    let info = s.source_info(id);
    lightcraft_pipeline::spots::pick_source(&src, &info, d, spot, avoid)
}

pub(crate) fn clamp_local(mut a: LocalAdjustments) -> LocalAdjustments {
    let c = |v: &mut f64, lo: f64, hi: f64| *v = if v.is_finite() { v.clamp(lo, hi) } else { 0.0 };
    c(&mut a.exposure, -4.0, 4.0);
    for v in [
        &mut a.temp,
        &mut a.tint,
        &mut a.contrast,
        &mut a.highlights,
        &mut a.shadows,
        &mut a.whites,
        &mut a.blacks,
        &mut a.texture,
        &mut a.clarity,
        &mut a.dehaze,
        &mut a.hue,
        &mut a.saturation,
        &mut a.sharpness,
        &mut a.noise,
        &mut a.moire,
    ] {
        c(v, -100.0, 100.0);
    }
    c(&mut a.defringe, 0.0, 100.0);
    c(&mut a.lens_blur, 0.0, 100.0);
    c(&mut a.lens_blur_boost, 0.0, 100.0);
    c(&mut a.lens_blur_transition, 0.0, 100.0);
    c(&mut a.blur, 0.0, 100.0);
    c(&mut a.blur_angle, -90.0, 90.0);
    for v in [&mut a.blur_center_x, &mut a.blur_center_y] {
        *v = if v.is_finite() { v.clamp(0.0, 100.0) } else { 50.0 };
    }
    c(&mut a.smooth, 0.0, 100.0);
    c(&mut a.smooth_detail, -100.0, 100.0);
    a.smooth_size = if a.smooth_size.is_finite() { a.smooth_size.clamp(0.0, 100.0) } else { 50.0 };
    c(&mut a.color_hue, 0.0, 360.0);
    c(&mut a.color_sat, 0.0, 100.0);
    c(&mut a.amount, 0.0, 200.0);
    a
}

/// `mask.brushStroke`'s `pressure` and `tilt`: one number 0..1 per point (clamped), at most one per point; absent or
/// `null` is no data.
fn unit_list(name: &str, v: Option<&Value>, points: usize) -> Result<Vec<f32>> {
    let Some(v) = v.filter(|v| !v.is_null()) else { return Ok(Vec::new()) };
    let list = v.as_array().ok_or_else(|| bad("mask.brushStroke", format!("{name} must be a list of numbers 0..1")))?;
    if list.len() > points {
        return Err(bad("mask.brushStroke", format!("{name} has more values than points")));
    }
    list.iter()
        .map(|q| q.as_f64().filter(|f| f.is_finite()).map(|f| f.clamp(0.0, 1.0) as f32))
        .collect::<Option<Vec<f32>>>()
        .ok_or_else(|| bad("mask.brushStroke", format!("{name} must be a list of numbers 0..1")))
}

#[cfg(test)]
mod tests_color_range {
    use super::*;

    /// Automation (`mask.add`/`mask.update`) used to take any number of colour-range samples; render
    /// cost is pixels x samples, so a few hundred hung a large render. The list is now capped.
    #[test]
    fn color_range_samples_are_capped() {
        let samples: Vec<Value> = (0..1000).map(|i| json!([i as f64 / 1000.0, 0.1, 0.2])).collect();
        let shape = shape_from("colorRange", &json!({ "samples": samples }), "mask.add", None).unwrap();
        let MaskShape::ColorRange { samples, .. } = shape else { panic!("expected ColorRange") };
        assert_eq!(samples.len(), MAX_COLOR_RANGE_SAMPLES);
        // A reasonable request is unchanged.
        let few = shape_from("colorRange", &json!({ "samples": [[0.1, 0.2, 0.3], [0.4, 0.5, 0.6]] }), "mask.add", None).unwrap();
        let MaskShape::ColorRange { samples, .. } = few else { panic!() };
        assert_eq!(samples.len(), 2);
        // mask.update deserializes the shape directly; it is capped the same way.
        let mut shape = shape_from("colorRange", &json!({ "samples": [[0.1, 0.2, 0.3]] }), "mask.add", None).unwrap();
        if let MaskShape::ColorRange { samples, .. } = &mut shape {
            samples.resize(1000, samples[0]);
        }
        cap_color_range_samples(&mut shape);
        let MaskShape::ColorRange { samples, .. } = shape else { panic!() };
        assert_eq!(samples.len(), MAX_COLOR_RANGE_SAMPLES);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The thinning measures in long-edge units: on a portrait photo the y axis is the long one (issue #2359).
    #[test]
    fn spot_thinning_respects_the_aspect_ratio() {
        let pts: Vec<Point> = (0..100).map(|i| Point::new(0.1, 0.1 + 0.002 * f64::from(i))).collect();
        // size 0.04: one point per 0.01 long-edge units, which is 0.01 of y on a portrait photo but 0.015 on a landscape one
        let tall = thin_spot_points(&pts, 0.04, (2.0, 3.0));
        let wide = thin_spot_points(&pts, 0.04, (3.0, 2.0));
        assert!(tall.len() > wide.len(), "{} vs {}", tall.len(), wide.len());
        // 0.198 of y: 19.8 spacings of 0.01 (portrait), 13.2 of 0.015 (landscape), plus the first point
        assert!((tall.len() as f64 - 21.0).abs() <= 2.0, "{}", tall.len());
        assert!((wide.len() as f64 - 14.0).abs() <= 2.0, "{}", wide.len());
        assert_eq!(tall.first(), pts.first());
        assert_eq!(tall.last(), pts.last());
        assert_eq!(wide.last(), pts.last());
    }

    #[test]
    fn thinning_keeps_clicks_and_degenerate_input() {
        let one = vec![Point::new(0.5, 0.5)];
        assert_eq!(thin_spot_points(&one, 0.05, (3.0, 2.0)), one);
        assert_eq!(thin_spot_points(&[one[0], one[0], one[0]], 0.05, (3.0, 2.0)), one);
        assert!(thin_spot_points(&[], 0.05, (3.0, 2.0)).is_empty());
        // a zero-sized photo doesn't divide by zero
        assert_eq!(thin_spot_points(&[one[0], Point::new(0.6, 0.6)], 0.05, (0.0, 0.0)).len(), 1);
    }

    /// A long straight stroke keeps about one point per spacing, leaves no gap wider than a spacing plus one
    /// recorded step (two spacings at the end), and still ends where the stroke ended, also after a hold there.
    #[test]
    fn a_long_stroke_is_thinned_without_gaps() {
        let step = 0.0008;
        let mut pts: Vec<Point> = (0..=1000).map(|i| Point::new(0.1 + step * f64::from(i), 0.5)).collect();
        // the pointer rests at the end for a few frames
        pts.extend([*pts.last().unwrap(); 5]);
        let (size, dims) = (0.04, (3.0, 2.0));
        let thin = thin_spot_points(&pts, size, dims);
        // 0.8 long-edge units at one point per 0.01, plus the first
        assert!((70..=82).contains(&thin.len()), "{}", thin.len());
        assert_eq!(thin.first(), pts.first());
        assert_eq!(thin.last(), pts.last());
        let gaps: Vec<f64> = thin.windows(2).map(|w| w[1].x - w[0].x).collect();
        let spacing = size / 4.0;
        for &gap in &gaps[..gaps.len() - 1] {
            assert!(gap > 0.0 && gap <= spacing + step + 1e-12, "gap {gap}");
        }
        // the end takes the place of the last point kept, so the last gap may reach two spacings
        let end_gap = gaps[gaps.len() - 1];
        assert!(end_gap > 0.0 && end_gap < 2.0 * spacing + step, "end gap {end_gap}");
    }

    /// A zero or tiny brush thins nothing but exact repeats: every distinct point is kept, in order.
    #[test]
    fn a_zero_or_tiny_size_keeps_every_distinct_point() {
        let pts: Vec<Point> = (0..50).map(|i| Point::new(0.2 + 0.001 * f64::from(i), 0.3)).collect();
        let doubled: Vec<Point> = pts.iter().flat_map(|&q| [q, q]).collect();
        for size in [0.0, 1e-9] {
            assert_eq!(thin_spot_points(&doubled, size, (3.0, 2.0)), pts, "size {size}");
        }
    }
}
