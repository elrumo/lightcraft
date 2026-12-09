//! Film effects (`docs/film-effects.md`): the stack of film marks over a photo (`film.layers` in its develop settings).
//! The frame and the switches are plain settings (`develop.merge {settings: {film: {frame, frame_tone, border, markings,
//! vary}}}`), each layer's sliders indexed controls (`filmLayer.<i>.<field>` with `develop.set`). Each command here is one
//! undo step.

use std::sync::atomic::{AtomicU64, Ordering};

use lightcraft_develop::{CaptionStroke, Film, FilmCaption, FilmKind, FilmLayer, MAX_CAPTION_STROKES, MAX_FILM_LAYERS, controls};
use serde_json::{Value, json};

use super::{CommandSpec, bad, bool_or, cmd, has_active};
use crate::{Result, Session};

/// A seed no other layer made now is likely to have: the clock and a counter, mixed (splitmix64).
fn fresh_seed() -> u32 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let t = web_time::SystemTime::now().duration_since(web_time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut z = t ^ COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (z ^ (z >> 31)) as u32
}

/// The `seed` a caller gave (an agent or a test that wants a known pattern), else a fresh one.
fn seed_param(p: &Value, c: &str) -> Result<u32> {
    match p.get("seed").filter(|v| !v.is_null()) {
        Some(v) => v.as_u64().and_then(|v| u32::try_from(v).ok()).ok_or_else(|| bad(c, "`seed` must be a non-negative integer that fits in u32")),
        None => Ok(fresh_seed()),
    }
}

fn layer_id(p: &Value, c: &str) -> Result<u32> {
    p.get("id").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()).ok_or_else(|| bad(c, "`id` must be a film effect's id"))
}

fn find(film: &Film, id: u32, c: &str) -> Result<usize> {
    film.layers.iter().position(|l| l.id == id).ok_or_else(|| bad(c, format!("no film effect {id}")))
}

/// Edit the active photo's film effects as one undo step named `label`. `f` answers the layer to show selected, if any.
fn film_edit(s: &mut Session, c: &str, label: &str, f: impl FnOnce(&mut Film) -> Result<Option<u32>>) -> Result<Value> {
    let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
    let mut d = (*s.develop_of(id).unwrap_or_default()).clone();
    let selected = f(&mut d.film)?;
    let index = selected.and_then(|sel| d.film.layers.iter().position(|l| l.id == sel));
    s.set_develop(id, d, label)?;
    Ok(json!({"id": selected, "index": index}))
}

fn room(film: &Film, c: &str) -> Result<()> {
    if film.layers.len() >= MAX_FILM_LAYERS { Err(bad(c, format!("a photo holds at most {MAX_FILM_LAYERS} film effects"))) } else { Ok(()) }
}

/// The longest id a gallery shader has.
const MAX_SHADER_ID: usize = 40;

/// A gallery shader's id (`shader` in `film.add` and `film.setShader`): short, lower case letters, digits and `_`.
fn shader_param(p: &Value, c: &str) -> Result<String> {
    let id = p.get("shader").and_then(Value::as_str).ok_or_else(|| bad(c, "missing `shader` (a gallery effect's id)"))?;
    if id.is_empty() || id.len() > MAX_SHADER_ID || !id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
        return Err(bad(c, format!("`shader` must be 1 to {MAX_SHADER_ID} characters: lower case letters, digits and `_`")));
    }
    Ok(id.to_owned())
}

fn slider_mut<'a>(l: &'a mut FilmLayer, name: &str) -> Option<&'a mut f64> {
    Some(match name {
        "amount" => &mut l.amount,
        "size" => &mut l.size,
        "angle" => &mut l.angle,
        "offset" => &mut l.offset,
        "color" => &mut l.color,
        "texture" => &mut l.texture,
        "tone" => &mut l.tone,
        "fibres" => &mut l.fibres,
        _ => return None,
    })
}

/// The sliders a caller gave in `values` (`{amount?, size?, angle?, offset?, color?, texture?, tone?}`), each held to its control's range.
fn apply_values(l: &mut FilmLayer, p: &Value, c: &str) -> Result<()> {
    let Some(v) = p.get("values").filter(|v| !v.is_null()) else { return Ok(()) };
    let obj = v.as_object().ok_or_else(|| bad(c, "`values` must be an object of slider values"))?;
    for (name, val) in obj {
        let x = val.as_f64().filter(|x| x.is_finite()).ok_or_else(|| bad(c, format!("`values.{name}` must be a number")))?;
        let spec = controls::find(&format!("filmLayer.0.{name}")).ok_or_else(|| bad(c, format!("`values.{name}` is not a film effect slider")))?;
        match slider_mut(l, name) {
            Some(slot) => *slot = x.clamp(spec.min, spec.max),
            None => return Err(bad(c, format!("`values.{name}` is not a film effect slider"))),
        }
    }
    Ok(())
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "film.add",
            "Add Film Effect",
            [],
            None,
            "{kind: leak|streak|burn|dust|scratches|negative|shader, or on a clip weave|flicker|halation|fade|bleach|breathe|gauge8|gauge16|gauge35|gauge70|letterbox, seed?: u32, shader?: id, values?: {amount?, size?, angle?, offset?, color?, texture?, tone?}} — a new layer on top of the stack with the kind's starting values; a `shader` layer needs the gallery effect's `shader` id and takes its slider `values`; a clip's kinds go on clips only; answers {id, index}",
            has_active,
            |s, p| {
                let c = "film.add";
                let kind: FilmKind = serde_json::from_value(p.get("kind").cloned().ok_or_else(|| bad(c, "missing `kind`"))?)
                    .ok()
                    .filter(|k| *k != FilmKind::Unknown)
                    .ok_or_else(|| bad(c, "`kind` must be leak, streak, burn, dust, scratches, negative, shader or a clip's kind (weave, flicker, halation, fade, bleach, breathe, gauge8, gauge16, gauge35, gauge70, letterbox)"))?;
                // (a clip's kinds are drawn by a clip picture's time: on a photo they would draw nothing)
                if kind.is_clip() && !s.active().and_then(|id| s.catalog.photo(id)).is_some_and(|ph| ph.kind == lightcraft_catalog::MediaKind::Video)
                {
                    return Err(bad(c, format!("`{}` is a clip's film effect: the active photo is not a clip", kind.label())));
                }
                let seed = seed_param(p, c)?;
                let shader = if kind == FilmKind::Shader { Some(shader_param(p, c)?) } else { None };
                film_edit(s, c, if shader.is_some() { "Add Effect" } else { "Add Film Effect" }, |film| {
                    room(film, c)?;
                    let id = film.next_id();
                    let mut layer = FilmLayer::new(id, kind, seed);
                    if let Some(shader) = shader {
                        layer.shader = shader;
                        apply_values(&mut layer, p, c)?;
                    }
                    film.layers.push(layer);
                    Ok(Some(id))
                })
            }
        ),
        cmd!(
            "film.setShader",
            "Change Effect",
            [],
            None,
            "{id, shader: id, values?: {amount?, size?, angle?, offset?, color?, texture?, tone?}} — a gallery layer takes another effect (and its sliders) in the same place in the stack",
            has_active,
            |s, p| {
                let c = "film.setShader";
                let lid = layer_id(p, c)?;
                let shader = shader_param(p, c)?;
                film_edit(s, c, "Change Effect", |film| {
                    let i = find(film, lid, c)?;
                    let l = &mut film.layers[i];
                    if l.kind != FilmKind::Shader {
                        return Err(bad(c, format!("film effect {lid} is not a gallery effect")));
                    }
                    l.shader = shader;
                    apply_values(l, p, c)?;
                    Ok(Some(lid))
                })
            }
        ),
        cmd!("film.delete", "Delete Film Effect", [], None, "{id}", has_active, |s, p| {
            let c = "film.delete";
            let lid = layer_id(p, c)?;
            film_edit(s, c, "Delete Film Effect", |film| {
                let i = find(film, lid, c)?;
                film.layers.remove(i);
                Ok(film.layers.get(i.saturating_sub(1)).or(film.layers.first()).map(|l| l.id))
            })
        }),
        cmd!("film.visible", "Show/Hide Film Effect", [], None, "{id, visible?: bool} — toggles when `visible` is left out", has_active, |s, p| {
            let c = "film.visible";
            let lid = layer_id(p, c)?;
            film_edit(s, c, "Show/Hide Film Effect", |film| {
                let i = find(film, lid, c)?;
                let l = &mut film.layers[i];
                l.visible = bool_or(p, "visible", !l.visible);
                Ok(Some(lid))
            })
        }),
        cmd!(
            "film.duplicate",
            "Duplicate Film Effect",
            [],
            None,
            "{id} — the copy goes right above the original with its own random pattern; answers {id, index}",
            has_active,
            |s, p| {
                let c = "film.duplicate";
                let lid = layer_id(p, c)?;
                let seed = seed_param(p, c)?;
                film_edit(s, c, "Duplicate Film Effect", |film| {
                    room(film, c)?;
                    let i = find(film, lid, c)?;
                    let next = film.next_id();
                    let copy = FilmLayer { id: next, seed, ..film.layers[i].clone() };
                    film.layers.insert(i + 1, copy);
                    Ok(Some(next))
                })
            }
        ),
        cmd!(
            "film.move",
            "Reorder Film Effects",
            [],
            None,
            "{id, to?: index (0 = bottom), delta?: ±n (+1 = one up)} — layers draw bottom to top",
            has_active,
            |s, p| {
                let c = "film.move";
                let lid = layer_id(p, c)?;
                film_edit(s, c, "Reorder Film Effects", |film| {
                    let i = find(film, lid, c)?;
                    let last = film.layers.len().saturating_sub(1) as i64;
                    let to = match (p.get("to").and_then(Value::as_i64), p.get("delta").and_then(Value::as_i64)) {
                        (Some(t), _) => t,
                        // (an agent's delta can be anything: saturate rather than overflow)
                        (None, Some(d)) => (i as i64).saturating_add(d),
                        (None, None) => return Err(bad(c, "give `to` (index) or `delta`")),
                    }
                    .clamp(0, last) as usize;
                    let l = film.layers.remove(i);
                    film.layers.insert(to, l);
                    Ok(Some(lid))
                })
            }
        ),
        cmd!("film.shuffle", "Shuffle Film Effect", [], None, "{id, seed?: u32} — a new random pattern for the layer", has_active, |s, p| {
            let c = "film.shuffle";
            let lid = layer_id(p, c)?;
            let seed = seed_param(p, c)?;
            film_edit(s, c, "Shuffle Film Effect", |film| {
                let i = find(film, lid, c)?;
                film.layers[i].seed = seed;
                Ok(Some(lid))
            })
        }),
        cmd!(
            "film.captionStroke",
            "Draw on the Instant Frame",
            [],
            None,
            "{points: [[x, y, pressure?]] (the bottom strip's own space, 0..1 from its top left), width?: fraction of the strip's height (default 0.03), color?: [r, g, b] 0..1 (default: the automatic ink)} — one pen stroke on the instant frame's bottom strip, one undo step",
            has_active,
            |s, p| {
                let c = "film.captionStroke";
                let points = p.get("points").and_then(Value::as_array).ok_or_else(|| bad(c, "missing `points`"))?;
                let points: Vec<[f64; 3]> = points
                    .iter()
                    .map(|v| {
                        let a = v.as_array().filter(|a| a.len() >= 2).ok_or_else(|| bad(c, "each point is [x, y, pressure?]"))?;
                        let n = |i: usize, or: f64| a.get(i).and_then(Value::as_f64).unwrap_or(or);
                        Ok([n(0, 0.5), n(1, 0.5), n(2, 1.0)])
                    })
                    .collect::<Result<_>>()?;
                if points.is_empty() {
                    return Err(bad(c, "`points` is empty"));
                }
                let color = match p.get("color").filter(|v| !v.is_null()) {
                    Some(v) => Some(serde_json::from_value::<[f64; 3]>(v.clone()).map_err(|_| bad(c, "`color` must be [r, g, b]"))?),
                    None => None,
                };
                let width = p.get("width").and_then(Value::as_f64).unwrap_or(CaptionStroke::default().width);
                film_edit(s, c, "Draw on the Instant Frame", |film| {
                    let cap = film.caption.get_or_insert_with(FilmCaption::default);
                    if cap.strokes.len() >= MAX_CAPTION_STROKES {
                        return Err(bad(c, format!("a sketch holds at most {MAX_CAPTION_STROKES} strokes")));
                    }
                    cap.strokes.push(CaptionStroke { color, width, points });
                    *cap = cap.sane();
                    Ok(None)
                })
            }
        ),
        cmd!(
            "film.captionErase",
            "Erase from the Instant Frame",
            [],
            None,
            "{index?: stroke index (0 = first drawn)} — takes one stroke off the sketch, or the whole sketch when `index` is left out",
            has_active,
            |s, p| {
                let c = "film.captionErase";
                let index = p
                    .get("index")
                    .filter(|v| !v.is_null())
                    .map(|v| v.as_u64().and_then(|v| usize::try_from(v).ok()).ok_or_else(|| bad(c, "`index` must be a stroke's index")))
                    .transpose()?;
                film_edit(s, c, "Erase from the Instant Frame", |film| {
                    let Some(cap) = film.caption.as_mut() else { return Ok(None) };
                    match index {
                        Some(i) if i < cap.strokes.len() => {
                            cap.strokes.remove(i);
                        }
                        Some(_) => return Err(bad(c, "no such stroke")),
                        None => cap.strokes.clear(),
                    }
                    Ok(None)
                })
            }
        ),
        cmd!(
            "film.list",
            "List Film Effects",
            [],
            None,
            "{} — the active photo's film settings: {frame, frame_tone, border, markings, vary, layers, caption?}",
            has_active,
            |s, _| {
                let id = s.active().ok_or_else(|| bad("film.list", "no active photo"))?;
                let d = s.develop_of(id).unwrap_or_default();
                serde_json::to_value(&d.film).map_err(|e| bad("film.list", e.to_string()))
            }
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_seeds_differ() {
        let a: Vec<u32> = (0..64).map(|_| fresh_seed()).collect();
        let mut b = a.clone();
        b.sort_unstable();
        b.dedup();
        assert_eq!(b.len(), a.len());
    }

    #[test]
    fn kind_names_parse() {
        for k in FilmKind::ALL.into_iter().chain(FilmKind::CLIP) {
            let v = serde_json::to_value(k).unwrap();
            assert_eq!(serde_json::from_value::<FilmKind>(v).unwrap(), k);
        }
    }
}
