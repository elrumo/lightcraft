//! Lens Blur commands (`crate::depth`, `lightcraft_pipeline::lensblur`). The sliders are develop
//! controls (`lensBlur.amount`, `lensBlur.focalDistance`, `lensBlur.focalRange`, `lensBlur.boost`
//! through `develop.set`); these do what a slider can't: turn it on (estimating the depth when the
//! photo has none of its own), focus on a point or the subject, and pick the bokeh.

use lightcraft_develop::{Bokeh, BrushStroke, LensBlur};
use lightcraft_geom::Point;
use serde_json::{Value, json};

use super::{CommandSpec, always, bad, bool_or, cmd, f64_or, has_active, str_param};
use crate::{Result, Session};

/// Change the active photo's Lens Blur with `f` as one undo step labelled `label`.
/// The most strokes one Refine brush keeps: every stroke is painted again at each render.
const MAX_STROKES: usize = 2000;

fn edit(s: &mut Session, c: &str, label: &str, f: impl FnOnce(&mut LensBlur) -> Result<()>) -> Result<Value> {
    let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
    let mut d = (*s.develop_of(id).unwrap_or_default()).clone();
    f(&mut d.lens_blur)?;
    s.set_develop(id, d, label)?;
    lens_blur_info(s, c)
}

/// The active photo's Lens Blur as the apps show it.
fn lens_blur_info(s: &mut Session, c: &str) -> Result<Value> {
    let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
    let d = s.develop_of(id).unwrap_or_default();
    let lb = &d.lens_blur;
    let [near, far] = lb.focus_bounds();
    Ok(json!({
        "enabled": lb.enabled,
        "depth": s.depth_source(id).map(crate::depth::DepthSource::name),
        "modelReady": s.depth_model_ready(),
        "model": s.depth_size().id(),
        "amount": lb.amount,
        "focalDistance": lb.focal_distance,
        "focalRange": lb.focal_range,
        "near": near,
        "far": far,
        "boost": lb.boost,
        "bokeh": lb.bokeh.name(),
        "focusStrokes": lb.focus.len(),
        "blurStrokes": lb.blur.len(),
        "bokehs": Bokeh::ALL.iter().map(|b| json!({"id": b.name(), "label": b.label()})).collect::<Vec<_>>(),
    }))
}

fn point(p: &Value) -> Option<Point> {
    let (x, y) = (p.get("x")?.as_f64()?, p.get("y")?.as_f64()?);
    (x.is_finite() && y.is_finite()).then(|| Point::new(x, y))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(query "lensBlur.info", "Lens Blur Info", [], None, "→ {enabled, depth: photo|estimated|null, modelReady, model, amount, focalDistance, focalRange, near, far, boost, bokeh, bokehs: [{id, label}], focusStrokes, blurStrokes}", has_active, |s, _| lens_blur_info(s, "lensBlur.info")),
        cmd!(
            "lensBlur.apply",
            "Apply Lens Blur",
            [],
            None,
            "{on?: bool (default true)} — turns Lens Blur on (or off). The photo's own depth is used when its file has one; otherwise the depth model estimates it and the estimate is stored with the settings (fails with \"The depth model … is not downloaded\" when it isn't: `models.download {id: \"depth-anything-v2-small\", acknowledged: true}` after the user agreed). The first time it focuses on the subject → lensBlur.info",
            has_active,
            |s, p| {
                const C: &str = "lensBlur.apply";
                let on = p.get("on").and_then(Value::as_bool).unwrap_or(true);
                let id = s.active().ok_or_else(|| bad(C, "no active photo"))?;
                if !on {
                    return edit(s, C, "Lens Blur", |lb| {
                        lb.enabled = false;
                        Ok(())
                    });
                }
                let estimate = match s.depth_source(id) {
                    Some(_) => None,
                    None => Some(s.estimate_depth(id).map_err(|e| bad(C, e))?),
                };
                let fresh = s.develop_of(id).is_some_and(|d| d.lens_blur.amount == 0.0 && d.lens_blur.focal_range == 0.0);
                let focus = if fresh { s.subject_focus(id, estimate.as_ref()) } else { None };
                edit(s, C, "Lens Blur", |lb| {
                    if fresh {
                        let depth = lb.depth.take();
                        *lb = LensBlur { depth, ..LensBlur::applied(focus.unwrap_or(0.0)) };
                    }
                    lb.enabled = true;
                    if estimate.is_some() {
                        lb.depth = estimate;
                    }
                    Ok(())
                })
            }
        ),
        cmd!(
            "depth.setBackend",
            "Choose What Estimates Depth",
            [],
            None,
            "{backend: auto|cpu|gpu} — which weights estimate depth for Lens Blur: auto (Depth Anything 3 in the chosen size when it is downloaded, else the V2 Small GPU weights where this device has a GPU and they are downloaded), cpu (Depth Anything 3 on the processor) or gpu (the V2 Small weights on the graphics processor; an error when they aren't downloaded). Saved with the library → depth.backend",
            always,
            |s, p| {
                const C: &str = "depth.setBackend";
                let b = p.get("backend").and_then(Value::as_str).ok_or_else(|| bad(C, "missing `backend`"))?;
                s.set_depth_backend(b).map_err(|e| bad(C, e))?;
                s.save_prefs()?;
                Ok(s.depth_backend_status())
            }
        ),
        cmd!(
            "depth.setSize",
            "Choose the Depth Model's Size",
            [],
            None,
            "{size: small|base|large} — which size of Depth Anything 3 estimates depth for Lens Blur: small (the default, 105 MB, the quickest), base (412 MB, finer edges) or large (Mono Large, the finest edges; only where a native frontend runs models, on its GPU). Each is downloaded on its own (models.download `depth-anything-3-small` / `depth-anything-3-base` / `depth-anything-3-mono-large-coreml`). Saved with the library → depth.backend",
            always,
            |s, p| {
                const C: &str = "depth.setSize";
                let n = p.get("size").and_then(Value::as_str).ok_or_else(|| bad(C, "missing `size`"))?;
                s.set_depth_size(n).map_err(|e| bad(C, e))?;
                s.save_prefs()?;
                Ok(s.depth_backend_status())
            }
        ),
        cmd!(
            query "depth.estimatePicture",
            "Estimate a Picture's Depth",
            [],
            None,
            "{png: base64 PNG or JPEG}: the depth of a picture that is no photo of the library (a frame of a clip a native frontend reads itself), estimated by the model Lens Blur uses → {w, h, data}: nearness over the whole picture, as `lens_blur.depth` stores it. Fails as lensBlur.apply does when the model isn't downloaded",
            always,
            |s, p| {
                const C: &str = "depth.estimatePicture";
                use base64::Engine as _;
                let data = str_param(p, "png").ok_or_else(|| bad(C, "missing `png` (a base64 PNG or JPEG)"))?;
                let bytes = base64::engine::general_purpose::STANDARD.decode(data.as_bytes()).map_err(|e| bad(C, format!("`png` isn't base64: {e}")))?;
                let depth = s.estimate_picture_depth(&bytes).map_err(|e| bad(C, e))?;
                serde_json::to_value(depth).map_err(|e| bad(C, e.to_string()))
            }
        ),
        cmd!(query "depth.backend", "What Estimates Depth", [], None, "{} → {choice: auto|cpu|gpu, using: cpu|gpu|null (what runs now; null until the model loads), size: small|base|large, sizesInstalled: [small|base|large], cpuInstalled (the chosen size is downloaded), gpuInstalled, gpuAvailable}", always, |s, _| Ok(s.depth_backend_status())),
        cmd!(
            "lensBlur.estimate",
            "Estimate Depth",
            [],
            None,
            "{} — (re)estimates the active photo's depth with the depth model and stores it, also for a photo with depth of its own (the estimate then wins) → lensBlur.info",
            has_active,
            |s, _| {
                const C: &str = "lensBlur.estimate";
                let id = s.active().ok_or_else(|| bad(C, "no active photo"))?;
                let depth = s.estimate_depth(id).map_err(|e| bad(C, e))?;
                edit(s, C, "Estimate Depth", |lb| {
                    lb.depth = Some(depth);
                    Ok(())
                })
            }
        ),
        cmd!(
            query "depth.histogram",
            "Depth Histogram",
            [],
            None,
            "{bins?: 8..256 (64)} — how much of the active photo, as framed, lies at each depth, from the nearest to the farthest (the largest bin 1), for drawing under a Depth Range's ends → {bins: [..], depth: photo|estimated|null}; no bins without depth",
            has_active,
            |s, p| {
                const C: &str = "depth.histogram";
                let id = s.active().ok_or_else(|| bad(C, "no active photo"))?;
                let n = p.get("bins").and_then(Value::as_u64).unwrap_or(64).clamp(8, 256) as usize;
                let d = s.develop_of(id).unwrap_or_default();
                let bins = s.depth_view(id, &d, true).map(|v| v.histogram(n)).unwrap_or_default();
                Ok(json!({"bins": bins, "depth": s.depth_source(id).map(crate::depth::DepthSource::name)}))
            }
        ),
        cmd!(
            "lensBlur.focus",
            "Focus Lens Blur",
            [],
            None,
            "{x, y}: focus on the depth at that point (normalized image coordinates, as masks and spots use), or {subject: true}: on the photo's subject; the focal range keeps its width → lensBlur.info",
            has_active,
            |s, p| {
                const C: &str = "lensBlur.focus";
                let id = s.active().ok_or_else(|| bad(C, "no active photo"))?;
                let d = s.develop_of(id).unwrap_or_default();
                let focus = if p.get("subject").and_then(Value::as_bool).unwrap_or(false) {
                    s.subject_focus(id, None)
                } else {
                    let at = point(p).ok_or_else(|| bad(C, "give {x, y} or {subject: true}"))?;
                    s.focus_at(id, &d, at)
                };
                let focus = focus.ok_or_else(|| bad(C, "the photo has no depth here: apply Lens Blur first"))?;
                edit(s, C, "Lens Blur Focus", |lb| {
                    lb.focal_distance = focus;
                    Ok(())
                })
            }
        ),
        cmd!("lensBlur.bokeh", "Bokeh", [], None, "{shape: circle|bubble|blade5|ring|catEye} → lensBlur.info", has_active, |s, p| {
            const C: &str = "lensBlur.bokeh";
            let name = str_param(p, "shape").ok_or_else(|| bad(C, "missing `shape`"))?;
            let shape = Bokeh::parse(name).ok_or_else(|| bad(C, format!("unknown bokeh `{name}` (circle|bubble|blade5|ring|catEye)")))?;
            edit(s, C, "Bokeh", |lb| {
                lb.bokeh = shape;
                Ok(())
            })
        }),
        cmd!(
            "lensBlur.brushStroke",
            "Lens Blur Brush",
            [],
            None,
            "{mode: focus|blur|erase, points: [[x,y],…] normalized, size?: fraction of the long edge (0.03), feather?, flow?, density?, autoMask?: bool} — Refine: a Focus stroke pulls the depth under it into the focal range (sharp), a Blur stroke pushes it to the end of the range farthest from it (blurred), an Erase stroke takes either back → lensBlur.info",
            has_active,
            |s, p| {
                const C: &str = "lensBlur.brushStroke";
                let mode = str_param(p, "mode").ok_or_else(|| bad(C, "missing `mode` (focus|blur|erase)"))?.to_string();
                let points: Vec<Point> = p
                    .get("points")
                    .and_then(Value::as_array)
                    .ok_or_else(|| bad(C, "missing points"))?
                    .iter()
                    .filter_map(|q| Some(Point::new(q.get(0)?.as_f64()?, q.get(1)?.as_f64()?)))
                    .filter(|q| q.x.is_finite() && q.y.is_finite())
                    .collect();
                if points.is_empty() {
                    return Err(bad(C, "the stroke has no points"));
                }
                let d = BrushStroke::default();
                // (a value that is not a finite number, as an agent can send, takes the default)
                let num = |key: &str, def: f64, lo: f64, hi: f64| {
                    let v = f64_or(p, key, def);
                    if v.is_finite() { v.clamp(lo, hi) } else { def }
                };
                let stroke = BrushStroke {
                    points,
                    size: num("size", d.size, 1e-4, 1.0),
                    feather: num("feather", d.feather, 0.0, 100.0),
                    flow: num("flow", d.flow, 0.0, 100.0),
                    density: num("density", d.density, 0.0, 100.0),
                    erase: mode == "erase",
                    auto_mask: bool_or(p, "autoMask", false),
                    // (Lens Blur's Refine brush records no pen pressure)
                    pressure: Vec::new(),
                    tilt: Vec::new(),
                };
                let label = match mode.as_str() {
                    "focus" => "Focus Brush",
                    "blur" => "Blur Brush",
                    "erase" => "Erase Brush",
                    other => return Err(bad(C, format!("unknown mode `{other}` (focus|blur|erase)"))),
                };
                edit(s, C, label, |lb| {
                    let full = match mode.as_str() {
                        "focus" => lb.focus.len(),
                        "blur" => lb.blur.len(),
                        _ => lb.focus.len().max(lb.blur.len()),
                    } >= MAX_STROKES;
                    if full {
                        return Err(bad(C, format!("at most {MAX_STROKES} strokes per brush: clear the brush first")));
                    }
                    match mode.as_str() {
                        "focus" => lb.focus.push(stroke),
                        "blur" => lb.blur.push(stroke),
                        // erasing takes back whichever painting is there
                        _ => {
                            for list in [&mut lb.focus, &mut lb.blur] {
                                if !list.is_empty() {
                                    list.push(stroke.clone());
                                }
                            }
                        }
                    }
                    Ok(())
                })
            }
        ),
        cmd!(
            "lensBlur.clearBrush",
            "Clear Lens Blur Brush",
            [],
            None,
            "{mode?: focus|blur} — removes the Refine strokes of that brush (both without `mode`) → lensBlur.info",
            has_active,
            |s, p| {
                const C: &str = "lensBlur.clearBrush";
                let mode = str_param(p, "mode").map(str::to_string);
                edit(s, C, "Clear Brush", |lb| {
                    match mode.as_deref() {
                        Some("focus") => lb.focus.clear(),
                        Some("blur") => lb.blur.clear(),
                        None => {
                            lb.focus.clear();
                            lb.blur.clear();
                        }
                        Some(other) => return Err(bad(C, format!("unknown mode `{other}` (focus|blur)"))),
                    }
                    Ok(())
                })
            }
        ),
    ]
}
