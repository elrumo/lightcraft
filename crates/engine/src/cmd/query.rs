//! Read-only queries (not journaled): catalog, photos, develop state, controls, presets, albums.

use std::collections::{HashMap, HashSet};

use lightcraft_catalog::{Album, AlbumId, Photo, PhotoId};
use lightcraft_develop::controls;
use serde_json::{Value, json};

use super::{CommandSpec, always, bad, cmd, has_active};
use crate::{LibrarySource, Session};

pub fn photo_summary(p: &Photo) -> Value {
    let path = match &p.source {
        lightcraft_catalog::Source::File { path } => Some(path),
        lightcraft_catalog::Source::Demo { .. } => None,
    };
    let mut v = json!({
        "id": p.id.0,
        "path": path,
        "fileName": p.file_name,
        "format": p.format,
        "kind": p.kind,
        // a video clip's length in seconds (null for a picture)
        "duration": p.duration,
        "width": p.width,
        "height": p.height,
        "fileSize": p.file_size,
        "captured": p.captured,
        "imported": p.imported,
        "rating": p.rating,
        "flag": p.flag,
        "label": p.label,
        "edited": p.is_edited(),
        "title": p.meta.title,
        "keywords": p.meta.keywords,
        "camera": p.meta.camera,
        "deleted": p.deleted,
        "hidden": p.hidden,
        "copyOf": p.copy_of.map(|c| c.0),
        "copyName": p.copy_name,
        // an undecodable raw variant, shown and edited from its embedded JPEG: why
        "previewOnly": p.preview_only,
    });
    // the film a scan was shot on, only when set (few photos have one)
    if !p.meta.film_stock().is_empty() {
        v["filmStock"] = json!(p.meta.film_stock());
    }
    v
}

/// Current catalog values, which can differ from embedded file metadata until explicitly written.
fn catalog_metadata(photo: &Photo) -> Vec<Value> {
    let m = &photo.meta;
    let mut rows: Vec<_> = [
        ("Title", &m.title),
        ("Caption", &m.caption),
        ("Alt Text", &m.alt_text),
        ("Extended Description", &m.extended_description),
        ("Creator", &m.creator),
        ("Copyright", &m.copyright),
        ("Rights Usage Terms", &m.usage_terms),
        ("Copyright Info URL", &m.copyright_url),
        ("Location", &m.location),
        ("City", &m.city),
        ("State / Province", &m.state),
        ("Country", &m.country),
    ]
    .into_iter()
    .filter(|(_, value)| !value.is_empty())
    .map(|(name, value)| json!({"name":name,"value":value}))
    .collect();
    if let Some((lat, lon)) = m.gps {
        rows.push(json!({"name":"GPS","value":format!("{lat:.6}, {lon:.6}")}));
    }
    if m.copyright_status != lightcraft_catalog::CopyrightStatus::Unknown {
        rows.push(json!({"name":"Copyright Status","value":m.copyright_status.label()}));
    }
    if !m.keywords.is_empty() {
        rows.push(json!({"name":"Keywords","value":m.keywords.join("; ")}));
    }
    rows
}

/// How deep [`album_json`] lists folders inside folders: a catalog that loops (an album inside
/// itself, which [`lightcraft_catalog::Catalog::repair`] puts right on load) lists no further
/// instead of overflowing the stack.
const MAX_ALBUM_DEPTH: usize = 64;

fn album_json(a: &Album, counts: &HashMap<AlbumId, usize>, cat: &lightcraft_catalog::Catalog, depth: usize) -> Value {
    // (siblings in the order the sidebar lists them: folders first, then by hand, else by name)
    let children: Vec<Value> = if depth < MAX_ALBUM_DEPTH {
        cat.album_children(Some(a.id)).into_iter().map(|c| album_json(c, counts, cat, depth + 1)).collect()
    } else {
        Vec::new()
    };
    let mut v = json!({
        "id": a.id.0,
        "name": a.name,
        "folder": a.folder,
        "count": counts.get(&a.id).copied().unwrap_or(0),
        "cover": a.cover.map(|c| c.0),
        "children": children,
    });
    // (set on the album itself; `inHidden`: it or a folder above it is hidden, so it lists under Hidden only)
    if a.hidden {
        v["hidden"] = json!(true);
    }
    if a.left_out {
        v["leftOut"] = json!(true);
    }
    if cat.album_in_hidden(a.id) {
        v["inHidden"] = json!(true);
    }
    if let Some(rules) = &a.smart {
        v["smart"] = json!(true);
        v["rules"] = serde_json::to_value(rules).unwrap_or_default();
        v["rulesText"] = json!(rules.describe_with(cat));
        // rules that no longer check (an album they test was deleted…), as `rule 1: …`
        v["problems"] = json!(cat.smart_album_problems(a.id).iter().map(ToString::to_string).collect::<Vec<_>>());
    }
    v
}

/// Adds `missing: true` to a reported profile setting (`{id, amount, …}`) whose profile can't be rendered with
/// ([`Session::profile_is_missing`]), so a script can tell it from a profile that applies.
fn mark_missing_profile(s: &Session, profile: Option<&mut Value>) {
    if let Some(o) = profile.and_then(Value::as_object_mut)
        && o.get("id").and_then(Value::as_str).is_some_and(|id| s.profile_is_missing(id))
    {
        o.insert("missing".into(), json!(true));
    }
}

/// The photo a query is about: `id` when given (which must be in the library), else the active one.
fn photo_arg(s: &Session, p: &Value, c: &str) -> crate::Result<PhotoId> {
    match super::photo_id(p, c)? {
        Some(id) if s.catalog.photo(id).is_some() => Ok(id),
        Some(id) => Err(bad(c, format!("no such photo {}", id.0))),
        None => s.active().ok_or_else(|| bad(c, "no photo")),
    }
}

/// `photo.localTone`'s answer for a source's local tone mapping: the gain table map's fields, and the placement as the affine map from
/// the oriented picture's relative position (u right, v down, 0..1) to the active area's (orientations only swap and flip axes, so three
/// points give it exactly).
fn local_tone_json(t: &lightcraft_pipeline::local_tone::LocalTone) -> Value {
    let m = &t.map;
    let (o, x, y) = (t.placement.active(0.0, 0.0), t.placement.active(1.0, 0.0), t.placement.active(0.0, 1.0));
    json!({
        "points": [m.points_v, m.points_h, m.points_n],
        "spacing": [m.spacing_v, m.spacing_h],
        "origin": [m.origin_v, m.origin_h],
        "weights": m.weights,
        "gamma": m.gamma,
        "gains": m.gains,
        "toActive": [x.0 - o.0, y.0 - o.0, o.0, x.1 - o.1, y.1 - o.1, o.1],
    })
}

/// `photo.mattes`' answer for a source's `mattes`: its depth as a [`lightcraft_develop::DepthMap`] and each matte as deflated,
/// base64 alpha bytes (the encoding of `SegMask::from_logits`).
fn mattes_json(m: &lightcraft_pipeline::masks::Mattes) -> Value {
    use base64::Engine as _;
    use lightcraft_raster::resample::{Filter, resize};
    let depth = m.depth().and_then(|d| {
        // (a map larger than the settings keep is box-reduced, aspect kept)
        let side = lightcraft_develop::segmask::MAX_DEPTH_SIDE;
        let long = d.width.max(d.height);
        let map = if long > side {
            let k = side as f64 / long as f64;
            let small = resize(
                d,
                ((d.width as f64 * k).round() as usize).clamp(1, side),
                ((d.height as f64 * k).round() as usize).clamp(1, side),
                Filter::Box,
            );
            lightcraft_develop::DepthMap::from_nearness(small.width, small.height, &small.data)
        } else {
            lightcraft_develop::DepthMap::from_nearness(d.width, d.height, &d.data)
        };
        map.and_then(|m| serde_json::to_value(m).ok())
    });
    let mattes: Vec<Value> = m
        .iter()
        .map(|(kind, img)| {
            let z = miniz_oxide::deflate::compress_to_vec(&img.data, 8);
            json!({"kind": kind.code(), "w": img.width, "h": img.height, "data": base64::engine::general_purpose::STANDARD.encode(z)})
        })
        .collect();
    json!({"depth": depth, "mattes": mattes})
}

/// The most photos `catalog.describe` answers at once.
const DESCRIBE_MAX: usize = 1000;

/// A photo as a system index shows it (`catalog.describe`): words to find it by, and where and when it was taken.
fn describe_photo(s: &Session, p: &Photo, sensitive: &std::collections::HashSet<PhotoId>) -> Value {
    let m = &p.meta;
    let text = |t: &str| if t.trim().is_empty() { Value::Null } else { json!(t) };
    json!({
        "id": p.id.0,
        "fileName": p.file_name,
        "kind": p.kind,
        "format": p.format,
        "width": p.width,
        "height": p.height,
        "duration": p.duration,
        "captured": p.captured,
        "imported": p.imported,
        "rating": p.rating,
        "flag": p.flag,
        "label": p.label,
        "edited": p.is_edited(),
        "live": s.live_photos.is_live(p),
        // the sensitive-content model flagged it: a frontend shows no picture of it where the person didn't ask to see it
        "sensitive": sensitive.contains(&p.id),
        "title": text(&m.title),
        "caption": text(&m.caption),
        "altText": text(&m.alt_text),
        "keywords": m.keywords,
        "people": p.people(),
        "camera": text(&m.camera),
        "lens": text(&m.lens),
        "location": text(&m.location),
        "city": text(&m.city),
        "state": text(&m.state),
        "country": text(&m.country),
        "gps": m.gps.filter(|(la, lo)| la.is_finite() && lo.is_finite()).map(|(la, lo)| json!([la, lo])),
    })
}

/// What a system index may show: library photos (not Local), not deleted, never hidden (itself or by an album).
fn describable(cat: &lightcraft_catalog::Catalog, p: &Photo) -> bool {
    cat.shows(p)
}

fn describe(s: &mut Session, p: &Value) -> crate::Result<Value> {
    const C: &str = "catalog.describe";
    let limit = match p.get("limit").filter(|v| !v.is_null()) {
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (1..=DESCRIBE_MAX).contains(n))
            .ok_or_else(|| bad(C, "`limit` must be 1 to 1000"))?,
        None => 200,
    };
    let revision = s.catalog.library_revision;
    let sensitive = s.sensitive_ids();
    if let Some(ids) = p.get("ids").filter(|v| !v.is_null()) {
        let ids = ids.as_array().ok_or_else(|| bad(C, "`ids` must be a list of photo ids"))?;
        if ids.len() > DESCRIBE_MAX {
            return Err(bad(C, "at most 1000 `ids` at once"));
        }
        let photos: Vec<Value> = ids
            .iter()
            .filter_map(Value::as_u64)
            .filter_map(|id| s.catalog.photo(PhotoId(id)))
            .filter(|ph| describable(&s.catalog, ph))
            .map(|ph| describe_photo(s, ph, &sensitive))
            .collect();
        return Ok(json!({"total": photos.len(), "revision": revision, "photos": photos}));
    }
    // a cursor: the photos past the last one a caller has, so a pass over the library walks it once in all (an offset
    // walks it from the start for every page, and `total` once more), hence no `total` here
    if let Some(v) = p.get("after").filter(|v| !v.is_null()) {
        let after = v.as_u64().ok_or_else(|| bad(C, "`after` must be a photo id (0 for the first page)"))?;
        if p.get("offset").is_some_and(|v| !v.is_null()) {
            return Err(bad(C, "`after` and `offset` are two ways to page: give one"));
        }
        let page: Vec<_> = s.catalog.photos_after(PhotoId(after)).filter(|ph| describable(&s.catalog, ph)).take(limit).collect();
        // a full page may have more after it; a short one is the end
        let next = if page.len() == limit { page.last().map(|ph| ph.id.0) } else { None };
        let photos: Vec<Value> = page.into_iter().map(|ph| describe_photo(s, ph, &sensitive)).collect();
        return Ok(json!({"revision": revision, "photos": photos, "next": next}));
    }
    let offset = pagination_usize(p.get("offset").and_then(Value::as_u64).unwrap_or(0));
    let total = s.catalog.photos().filter(|ph| describable(&s.catalog, ph)).count();
    let photos: Vec<Value> =
        s.catalog.photos().filter(|ph| describable(&s.catalog, ph)).skip(offset).take(limit).map(|ph| describe_photo(s, ph, &sensitive)).collect();
    Ok(json!({"total": total, "revision": revision, "photos": photos}))
}

/// What the scope queries are asked for.
struct ScopeQuery {
    area: Option<crate::scope::ScopeArea>,
    /// The sRGB render they measure, its long edge `size` (64..=2048, 512 unless given).
    image: lightcraft_raster::Rgba8,
    /// A point to read, as fractions of the cropped photo's width and height.
    at: Option<[f32; 2]>,
    /// Whether the cell counts are wanted too.
    cells: bool,
    /// The colour space the render is in and the scope measures.
    space: lightcraft_pipeline::OutputSpace,
}

impl ScopeQuery {
    /// The point uses photo coordinates, as in the pixel readout. A point outside the area
    /// has no marker on the scope and no colour here (`None`, so the command's `at` is null); the pixel
    /// readout reads the whole photo on its own.
    fn sample(&self, at: [f32; 2]) -> Option<[u8; 3]> {
        if let Some(area) = self.area {
            area.relative(at)?;
        }
        lightcraft_raster::scope::color_at(&self.image, at)
    }
}

/// A scope query's `space`: sRGB unless given as srgb, displayP3, adobeRgb or rec2020.
fn scope_space_arg(p: &Value, cmd: &str) -> crate::Result<lightcraft_pipeline::OutputSpace> {
    use lightcraft_pipeline::OutputSpace;
    let wrong = || bad(cmd, "`space` must be srgb, displayP3, adobeRgb or rec2020");
    match p.get("space").filter(|v| !v.is_null()) {
        None => Ok(OutputSpace::Srgb),
        Some(v) => v.as_str().and_then(OutputSpace::parse).filter(|s| *s != OutputSpace::ProPhoto).ok_or_else(wrong),
    }
}

/// Read a scope query's `id`, `size`, `at`, `cells` and `space` and render the photo for it.
fn scope_query(s: &mut Session, p: &Value, cmd: &str) -> crate::Result<ScopeQuery> {
    if !p.is_object() {
        return Err(bad(cmd, "parameters must be an object"));
    }
    let id = photo_arg(s, p, cmd)?;
    let size = match p.get("size").filter(|v| !v.is_null()) {
        None => 512,
        Some(_) => super::index_req(p, "size", cmd)
            .ok()
            .filter(|n| (64..=2048).contains(n))
            .ok_or_else(|| bad(cmd, "`size` must be a whole number from 64 to 2048"))?,
    };
    let at = match p.get("at").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => match v.as_array().map(Vec::as_slice) {
            Some([x, y]) => match (x.as_f64(), y.as_f64()) {
                (Some(x), Some(y)) if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) => Some([x as f32, y as f32]),
                _ => return Err(bad(cmd, "`at` must be [x, y], each from 0 to 1")),
            },
            _ => return Err(bad(cmd, "`at` must be [x, y], each from 0 to 1")),
        },
    };
    let cells = match p.get("cells").filter(|v| !v.is_null()) {
        None => false,
        Some(v) => v.as_bool().ok_or_else(|| bad(cmd, "`cells` must be true or false"))?,
    };
    let space = scope_space_arg(p, cmd)?;
    let area = crate::scope::ScopeArea::parse(&p["area"]).map_err(|e| bad(cmd, e))?;
    // (not through `render_now`, which also records what the decode learned in the catalog: a
    // read changes nothing, and keeps the decoded file only when that leaves nothing unlearned)
    let job = s.render_job(id, size, size, false, true).ok_or_else(|| bad(cmd, "no such photo"))?.with_space(space);
    let result = job.run();
    s.cache_source_read_only(&result);
    let rendered = result.rendered.map_err(|e| bad(cmd, e))?;
    Ok(ScopeQuery { image: rendered.image, area, at, cells, space })
}

fn lab_histogram(s: &mut Session, p: &Value) -> crate::Result<Value> {
    const CMD: &str = "photo.labHistogram";
    if let Some(key) = ["area", "at", "cells"].into_iter().find(|key| p.get(key).is_some_and(|v| !v.is_null())) {
        return Err(bad(CMD, format!("`{key}` is not a parameter of this command")));
    }
    let ScopeQuery { image, space, .. } = scope_query(s, p, CMD)?;
    let h = lightcraft_raster::scope::LabHistogram::of(&image, &space.scope_space());
    Ok(json!({"space":space.id(),"white":"D65","total":h.total,"l":&h.l[..],"a":&h.a[..],"b":&h.b[..]}))
}

/// `photo.vectorscope`: render the photo small and measure it ([`lightcraft_raster::scope`]).
fn vectorscope(s: &mut Session, p: &Value) -> crate::Result<Value> {
    use lightcraft_raster::scope::{SkinTones, Vectorscope, chroma_in, hue_degrees};
    const CMD: &str = "photo.vectorscope";
    let query = scope_query(s, p, CMD)?;
    let ScopeQuery { ref image, area, at, cells, space } = query;
    let scope_space = space.scope_space();
    let crop = area.map(|a| a.crop(image));
    let scope = Vectorscope::of(crop.as_ref().unwrap_or(image), &scope_space);
    let mut out = json!({
        "space": space.id(),
        "total": scope.total,
        "peak": scope.peak(),
        "skinShare": scope.skin_share(),
        "reach": Vectorscope::REACH,
        "skinTones": {
            "centerDegrees": SkinTones::center_in(&scope_space),
            "halfWidthDegrees": SkinTones::HALF_WIDTH,
            "minChroma": SkinTones::MIN_CHROMA,
            "maxChroma": SkinTones::MAX_CHROMA,
        },
    });
    if let Some(area) = area {
        out["area"] = json!(area);
    }
    if let Some(at) = at {
        out["at"] = query.sample(at).map_or(Value::Null, |rgb| {
            let c = chroma_in(rgb, &scope_space);
            // (hsl, hsb and Lab are of the colour as sRGB shows it)
            let unit = scope_space.to_srgb8(rgb).map(|v| f32::from(v) / 255.0);
            json!({
                "rgb": rgb,
                "hsl": lightcraft_color::perceptual::rgb_to_hsl(unit),
                "hsb": lightcraft_color::perceptual::rgb_to_hsv(unit),
                "lab": lightcraft_color::perceptual::srgb_to_cielab(unit),
                "cb": c[0],
                "cr": c[1],
                "hueDegrees": hue_degrees(c),
                "inSkinRange": SkinTones::contains_in(c, &scope_space),
            })
        });
    }
    if cells {
        out["gridSize"] = json!(scope.size);
        out["counts"] = json!(scope.counts);
    }
    Ok(out)
}

/// `photo.waveform`: render the photo small and measure its luma waveform ([`lightcraft_raster::scope::Waveform`]).
fn waveform(s: &mut Session, p: &Value) -> crate::Result<Value> {
    use lightcraft_raster::scope::{Waveform, luma_in};
    const CMD: &str = "photo.waveform";
    let query = scope_query(s, p, CMD)?;
    let ScopeQuery { ref image, area, at, cells, space } = query;
    let scope_space = space.scope_space();
    let crop = area.map(|a| a.crop(image));
    let scope = Waveform::of(crop.as_ref().unwrap_or(image), &scope_space);
    let mut out = json!({
        "space": space.id(),
        "total": scope.luma.total,
        "peak": scope.luma.peak(),
        "clippedWhite": scope.luma.clipped_high,
        "clippedBlack": scope.luma.clipped_low,
        "columns": scope.luma.columns,
        "levels": scope.luma.levels,
        "low": scope.luma.low,
        "high": scope.luma.high,
    });
    if let Some(area) = area {
        out["area"] = json!(area);
    }
    if let Some(at) = at {
        out["at"] = query.sample(at).map_or(Value::Null, |rgb| json!({"rgb": rgb, "luma": luma_in(rgb, &scope_space)}));
    }
    for (name, grid) in [("red", &scope.red), ("green", &scope.green), ("blue", &scope.blue)] {
        out[name] = json!({
            "peak": grid.peak(),
            "clippedHigh": grid.clipped_high,
            "clippedLow": grid.clipped_low,
            "low": grid.low,
            "high": grid.high,
        });
        if cells {
            out[name]["counts"] = json!(grid.counts);
        }
    }
    if cells {
        out["counts"] = json!(scope.luma.counts);
    }
    Ok(out)
}

// Catalog queries also run in the 32-bit web build. A narrowing cast wraps
// an out-of-range offset to zero, returning the first page instead of no photos.
/// `develop.get {slim}`: the long base64 strings the settings keep pictures in (`data` of an AI fill, a selection, a depth
/// map) emptied; everything else stays. (Bounded: the settings are a few levels deep.)
fn blank_blobs(v: &mut Value, depth: usize) {
    /// Longer than any `data` that is not a picture.
    const LONG: usize = 1024;
    if depth > 32 {
        return;
    }
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                match x {
                    Value::String(text) if k == "data" && text.len() > LONG => *text = String::new(),
                    other => blank_blobs(other, depth + 1),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| blank_blobs(x, depth + 1)),
        _ => {}
    }
}

fn pagination_usize(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

/// `library.marks`: the picks, rejects and stars given in the current source, and what has none yet.
fn marks(s: &mut Session) -> Value {
    use lightcraft_catalog::Flag;
    let shown = s.visible_unfiltered();
    let (mut picks, mut rejects, mut rated, mut undecided, mut first) = (0usize, 0usize, 0usize, 0usize, None);
    for p in shown.iter().filter_map(|id| s.catalog.photo(*id)) {
        picks += usize::from(p.flag == Flag::Pick);
        rejects += usize::from(p.flag == Flag::Reject);
        rated += usize::from(p.rating > 0);
        if p.flag == Flag::None && p.rating == 0 {
            undecided += 1;
            first = first.or(Some(p.id.0));
        }
    }
    json!({"total": shown.len(), "picks": picks, "rejects": rejects, "rated": rated, "undecided": undecided, "firstUndecided": first})
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(read "catalog.query", "Query Photos", [], None, "{filter?: Filter, sort?: Sort, offset?, limit?} — omit filter to list the current view; omit sort to use the current library.sort; a stacked photo has `stack: {count, position, collapsed}`", always, |s, p| {
            let mut tests_missing = false;
            let ids = if p.get("filter").is_some() || p.get("sort").is_some() {
                let f = p.get("filter").map(|f| super::filters::command_filter("catalog.query", f, None)).transpose()?.unwrap_or_default();
                let so = p.get("sort").map(|f| serde_json::from_value(f.clone())).transpose().map_err(|e| bad("catalog.query", e.to_string()))?.unwrap_or(s.sort);
                tests_missing = lightcraft_catalog::Filter::tests_missing_metadata(&f);
                if tests_missing && let Some(rules) = &f.rule_set && let Some(problem) = rules.check(&s.catalog).first() {
                    return Err(bad("catalog.query", problem.to_string()));
                }
                s.catalog.query(&s.only_showing(f), &so)
            } else {
                s.visible_cloned()
            };
            let off = pagination_usize(p.get("offset").and_then(Value::as_u64).unwrap_or(0));
            let lim = pagination_usize(p.get("limit").and_then(Value::as_u64).unwrap_or(200));
            // a stacked photo's place in its stack: the grid's stack badge (with View > Stacks off, only a virtual copy's stack)
            let stacks_on = !s.stacks_off;
            // (what the grid blurs, when Blur Sensitive Photos is on)
            let sensitive = s.sensitive_ids();
            let items: Vec<Value> = ids
                .iter()
                .skip(off)
                .take(lim)
                .filter_map(|id| s.catalog.photo(*id))
                .map(|p| {
                    let mut v = photo_summary(p);
                    if sensitive.contains(&p.id) {
                        v["sensitive"] = json!(true);
                    }
                    // a Live Photo: its motion clip is on this device (`live.info`)
                    if s.live_photos.is_live(p) {
                        v["live"] = json!(true);
                    }
                    if let Some(st) = s.catalog.stack_of(p.id)
                        && (stacks_on || s.catalog.stack_of_copies(st))
                        && let Some(pos) = st.photos.iter().position(|x| *x == p.id)
                    {
                        v["stack"] = json!({"count": st.photos.len(), "position": pos, "collapsed": st.collapsed});
                    }
                    v
                })
                .collect();
            let mut page = json!({"total": ids.len(), "photos": items});
            // Confirm this predicate on the page itself. A client can reconnect to
            // a window that ignores the filter between two successive calls.
            if tests_missing {
                page["missingMetadataApplied"] = json!(true);
            }
            Ok(page)
        }),
        cmd!(read "catalog.flags", "Photo Status Flags", [], None,
        "{ids: [photoId] (at most 1000)} → {photos: [{id, live, sensitive}]} in the requested order",
        always, |s, p| {
            const C: &str = "catalog.flags";
            let ids = p.get("ids").and_then(Value::as_array).ok_or_else(|| bad(C, "`ids` must be a list of photo ids"))?;
            if ids.len() > DESCRIBE_MAX { return Err(bad(C, format!("at most {DESCRIBE_MAX} ids"))); }
            let mut seen = HashSet::with_capacity(ids.len());
            let sensitive = s.sensitive_ids();
            let photos = ids.iter().map(|value| {
                let id = value.as_u64().ok_or_else(|| bad(C, "each id must be a nonnegative integer"))?;
                if !seen.insert(id) { return Err(bad(C, "`ids` must not contain duplicates")); }
                let photo_id = PhotoId(id);
                let photo = s.catalog.photo(photo_id).ok_or_else(|| bad(C, format!("no such photo {id}")))?;
                Ok(json!({"id": id, "live": s.live_photos.is_live(photo), "sensitive": sensitive.contains(&photo_id)}))
            }).collect::<crate::Result<Vec<_>>>()?;
            Ok(json!({"photos": photos}))
        }),
        cmd!(read "catalog.aspects", "Photo Shapes", [], None,
        "{} → {total, aspects}: the shape of every photo of the current view, in its order (`catalog.query`'s), for a grid that lays its rows out by them before their pages are read: `aspects` is base64 of one little-endian u16 a photo, its width over its height × 1000 (0 when not known)",
        always, |s, _p| {
            use base64::Engine as _;
            let ids = s.visible_cloned();
            let mut bytes = Vec::with_capacity(ids.len().saturating_mul(2));
            for id in &ids {
                let aspect = s.catalog.photo(*id).filter(|p| p.width > 0 && p.height > 0).map_or(0.0, |p| f64::from(p.width) / f64::from(p.height));
                // (saturating: a panorama past 65:1 reads as 65)
                let v = if aspect.is_finite() { (aspect * 1000.0).round().clamp(0.0, f64::from(u16::MAX)) as u16 } else { 0 };
                bytes.extend_from_slice(&v.to_le_bytes());
            }
            Ok(json!({"total": ids.len(), "aspects": base64::engine::general_purpose::STANDARD.encode(bytes)}))
        }),
        cmd!(query "catalog.position", "Photo Position", [], None,
        "{id: photoId} → {index: n | null}: where the photo is in the current view (its offset in `catalog.query`'s pages), null when the view does not show it; for a frontend that opens a photo before it has read the page that holds it",
        always, |s, p| {
            let id = p.get("id").and_then(Value::as_u64).ok_or_else(|| bad("catalog.position", "`id` must be a photo id"))?;
            Ok(json!({"index": s.visible().iter().position(|x| x.0 == id)}))
        }),
        cmd!(
            query "catalog.describe",
            "Describe Photos",
            [],
            None,
        "{ids?: [photoId] (at most 1000), offset? | after?: photoId, limit?: 1..1000 (200)} → {total, revision, photos: [{id, fileName, kind, format, width, height, duration, captured, imported, rating, flag, label, edited, live, sensitive, title, caption, altText, keywords, people, camera, lens, location, city, state, country, gps}]}: what a system index (Spotlight, Shortcuts) shows of each photo of the library, in id order (`ids`: those, in their order). `after` is a cursor (0 for the first page): the photos with a larger id, and `next` (the cursor of the next page, null at the end) in place of `total`, so a pass over a big library walks it once instead of once a page. Never a hidden, deleted or Local photo, whether or not Hidden is unlocked; `revision` changes when any photo, album or keyword does (develop edits aside)",
            always,
            describe
        ),
        cmd!(
            read "catalog.stats",
            "Catalog Statistics",
            [],
            None,
            "{counts?: bool, byDate?: bool} — with counts only photos, picks, rejects, deleted and albums: the sidebar's, read after every change (edited and keywords take seconds in a big library); with byDate those and byDate, a sidebar's dates, without edited and keywords",
            always,
            |s, p| {
                let sensitive = s.sensitive_photos().len();
                let all: Vec<_> = s.catalog.photos().filter(|p| s.catalog.shows(p)).collect();
                let mut stats = json!({
                    "photos": all.len(),
                    // (what All Photos shows: the photos of albums left out of it are not)
                    "allPhotos": all.iter().filter(|p| !s.catalog.left_out(p)).count(),
                    "picks": all.iter().filter(|p| p.flag == lightcraft_catalog::Flag::Pick).count(),
                    "rejects": all.iter().filter(|p| p.flag == lightcraft_catalog::Flag::Reject).count(),
                    "deleted": s.catalog.photos().filter(|p| p.deleted && (!s.catalog.is_hidden(p) || s.hidden.showing())).count(),
                    // (how many photos the sensitive-content model flagged, here or on the server)
                    "sensitive": sensitive,
                    // (how many are hidden: only while Hidden is unlocked)
                    "hidden": s.hidden.unlocked().then(|| s.catalog.photos().filter(|p| p.in_library() && s.catalog.is_hidden(p)).count()),
                    "albums": s.catalog.albums().filter(|a| !a.folder).count(),
                });
                let flag = |name: &str| p.get(name).and_then(Value::as_bool) == Some(true);
                // (the dates are one pass over the capture days; `edited` compares every photo's settings with its
                // import defaults and `keywords` gathers every keyword, which is where the seconds go)
                if flag("byDate") {
                    stats["byDate"] = json!(s.catalog.date_groups());
                } else if !flag("counts") {
                    stats["edited"] = json!(all.iter().filter(|p| p.is_edited()).count());
                    stats["byDate"] = json!(s.catalog.date_groups());
                    stats["keywords"] = json!(s.catalog.keywords());
                }
                Ok(stats)
            }
        ),
        cmd!(
            read "library.marks",
            "Marks in View",
            [],
            None,
            "{} → {total, picks, rejects, rated, undecided, firstUndecided: photoId | null} — how far going through the current source has got: all of its photos in the view's order, whatever the filter bar, a search or the view's narrowing leaves out. `rated` have a star or more, `undecided` neither a flag nor a star; `firstUndecided` is where to carry on",
            always,
            |s, _| Ok(marks(s))
        ),
        cmd!(read "library.state", "Library State", [], None, "{}", always, |s, _| {
            let label = match (s.source, s.library_folder.as_deref()) {
                (LibrarySource::LibraryFolder, Some(path)) => lightcraft_catalog::folders::folder_label(path),
                _ => s.source.label(&s.catalog),
            };
            // the Local folder shown, and how many of its photos aren't in the library ("Add N to My Photos")
            let browse = match s.browse.clone().filter(|_| s.source == LibrarySource::Folder) {
                Some(b) => {
                    let local = s.visible_cloned().iter().filter(|id| s.catalog.photo(**id).is_some_and(|p| p.local)).count();
                    json!({"path": b.path, "subfolders": b.subfolders, "local": local})
                }
                None => Value::Null,
            };
            let n = s.visible().len();
            let photos = s.visible_photos();
            Ok(json!({
                "source": s.source,
                "libraryFolder": s.library_folder.as_ref().filter(|_| s.source == LibrarySource::LibraryFolder),
                "browse": browse,
                "sourceLabel": label,
                "filter": s.filter,
                "sort": s.sort,
                "selection": s.selection,
                "visibleCount": n,
                // with the photos inside collapsed stacks: the grid's "24 photos"
                "visiblePhotos": photos,
                "activeMask": s.active_mask,
                "activeSpot": s.active_spot,
                "activeDeblur": s.active_deblur,
                "undo": s.undo.last().map(|u| u.label.clone()),
                "redo": s.redo.last().map(|u| u.label.clone()),
                "clipboard": s.clipboard.is_some(),
                "hidden": s.hidden_status(),
                "blurSensitive": s.blur_sensitive,
            }))
        }),
        cmd!(read "photo.allMetadata", "All Metadata", [], None, "{id?} → {catalog: [{name, value}], exif: [{group, tag, name, value}], xmp: [{name, value}], note?} — the values saved in the catalog, every EXIF / TIFF / GPS tag of the file and its XMP properties; a file that can't be read gives the catalog values and a note", always, |s, p| {
            let id = photo_arg(s, p, "photo.allMetadata")?;
            let ph = s.catalog.photo(id).ok_or_else(|| super::bad("photo.allMetadata", "no such photo"))?.clone();
            let catalog=catalog_metadata(&ph);
            let lightcraft_catalog::Source::File { path } = &ph.source else {
                return Ok(json!({"catalog":catalog,"exif": [], "xmp": [], "note": "a generated demo photo has no file"}));
            };
            let bytes = match match &s.media.file_bytes {
                Some(r) => r(path),
                None => std::fs::read(path).map_err(|e| format!("{path}: {e}")),
            } {
                Ok(bytes) => bytes,
                // what LightCraft saved is still worth showing when the original is offline or gone
                Err(e) => return Ok(json!({"catalog": catalog, "exif": [], "xmp": [], "note": format!("the file can't be read: {e}")})),
            };
            let exif: Vec<Value> = lightcraft_meta::file_tag_rows(&bytes)
                .into_iter()
                .map(|r| json!({"group": r.group, "tag": r.tag, "name": r.name, "value": r.value}))
                .collect();
            // Keep sidecar precedence; reuse the loaded bytes for embedded XMP.
            let packet = match s.sidecar_lookup(ph.id).find(path) {
                Some(sc) => std::fs::read_to_string(sc).ok(),
                None => lightcraft_meta::embedded(&bytes).xmp,
            };
            let xmp: Vec<Value> = packet
                .and_then(|x| lightcraft_meta::parse_xmp(&x).ok())
                .map(|d| d.properties.into_iter().filter(|(k, _)| !k.starts_with("lc:")).map(|(k, v)| json!({"name": k, "value": v.join("; ")})).collect())
                .unwrap_or_default();
            Ok(json!({"catalog":catalog,"exif":exif,"xmp":xmp}))
        }),
        cmd!(
            read "photo.vectorscope",
            "Vectorscope",
            [],
            None,
            "{id?, size?: 512, area?: [left, top, right, bottom] (0 to 1), at?: [x, y], cells?: false, space?: \"srgb\"} → {space, area?, total, peak, skinShare, reach, skinTones: {centerDegrees, halfWidthDegrees, minChroma, maxChroma}, at?: {rgb, hsl, hsb, lab, cb, cr, hueDegrees, inSkinRange}, gridSize?, counts?} — the photo's colors on the BT.709 Cb/Cr plane, as the Vectorscope under the Histogram plots them (unmagnified), measured on a render whose long edge is `size` (64..=2048) in the color space `space` (srgb, displayP3, adobeRgb or rec2020; sRGB unless given; echoed back), with that space's own luma weights for Cb/Cr and its skin tone band (`skinTones.centerDegrees` is where the band sits in that space). The render has the photo's stored edits: unlike the panel, it does not follow soft proofing or grading wheels hidden for a moment, and `at` reads this render (`rgb` is encoded in `space`). `skinShare` is the fraction of its colorful pixels in the skin tone range. With `area` (fractions of the cropped photo's width and height, left and top before right and bottom; echoed back as `area`) only the pixels the rectangle touches are counted, so `total`, `peak`, `skinShare` and the cells are of that part, not the whole cropped photo. `at` (0..1 across and down the cropped photo, whatever `area` is) reads the color there, as hovering the photo shows it in the pixel readout and on the scope, and is null for a point outside `area`: `rgb` 0..255, `hsl` and `hsb` as [degrees, 0..1, 0..1], `lab` CIE L*a*b* (D65). `cells: true` adds the `gridSize` × `gridSize` grid of counts, row 0 at the top (+Cr)",
            always,
            vectorscope
        ),
        cmd!(
            read "photo.labHistogram",
            "Lab Histogram",
            [],
            None,
            "{id?, size?: 512, space?: \"srgb\"} → {space, white, total, l, a, b}. Sample a render of the photo with its stored edits, decoding the file when needed. Uses the chosen scope space, converted to sRGB as in Pixel Values. CIE Lab with D65 white. Without the window's soft proofing or hidden color grading wheels, which the Edit panel's Lab histogram applies. Counts at integer values of L* (0 to 100) and a*, b* (−128 to 127, neutral at index 128).",
            always,
            lab_histogram
        ),
        cmd!(
            read "photo.waveform",
            "Waveform",
            [],
            None,
            "{id?, size?: 512, area?: [left, top, right, bottom] (0 to 1), at?: [x, y], cells?: false, space?: \"srgb\"} → {space, area?, total, peak, clippedWhite, clippedBlack, columns, levels, low, high, red, green, blue: {peak, clippedHigh, clippedLow, low, high, counts?}, at?: {rgb, luma}, counts?} — the photo's brightness against position across it, as the Waveform under the Histogram plots it: luma of the values encoded in `space` (srgb, displayP3, adobeRgb or rec2020; sRGB unless given; echoed back; BT.709 weights for sRGB, the space's own for the others; 0..1, 0 dark), counted in `columns` strips across the cropped photo (256, or one per pixel column of a narrower render; with `area` (fractions of the cropped photo's width and height, left and top before right and bottom; echoed back as `area`), across the selected rectangle only, and every count, `total` and `peak` is of the pixels it touches) and `levels` (256) brightness levels, measured on a render in that space whose long edge is `size` (64..=2048). The render has the photo's stored edits: unlike the panel, it does not follow soft proofing or grading wheels hidden for a moment, and `at` reads this render. `total` is the pixels counted, `peak` the highest count of any cell, `clippedWhite` and `clippedBlack` the pixels that are pure white (all channels 255) and pure black (all 0). `low` and `high` are each column's darkest and brightest luma (null for a column with no pixels). `red`, `green` and `blue` count each channel's value in `space` (0..1) the same way, in the same strips and levels: `clippedHigh` is the pixels with that channel at 255 and `clippedLow` those at 0, whatever the other channels hold; `peak`, `low` and `high` are as above. `at` (0..1 across and down the cropped photo, whatever `area` is) reads the color there, as hovering the photo shows it, and is null for a point outside `area`: `rgb` 0..255 and its `luma` 0..1. `cells: true` adds `counts`, `levels` × `columns` of them, row 0 at the top (luma 1) and row `levels - 1` at the bottom, row-major (and each channel's own `counts` the same way)",
            always,
            waveform
        ),
        cmd!(read "albums.list", "List Albums", [], None, "{}", always, |s, _| {
            // every album counted in one pass, so a smart album tested by others is worked out once
            let counts = lightcraft_catalog::tally::AlbumTally::of(&s.catalog);
            Ok(Value::Array(s.catalog.album_children(None).into_iter().map(|a| album_json(a, counts.counts(), &s.catalog, 0)).collect()))
        }),
        cmd!(
            query "photo.cameraTone",
            "Camera Tone",
            [],
            None,
            "{id?} → {tone: {knots: [[scene, display] × 32] (increasing linear luminance pairs), chroma: [×8] (colour scale at display luminance 0, 1/7 … 1)} | null, level: [×9] | null (the luminance of this engine's scene-linear picture of a raw at the deciles 0.1 … 0.9: the same scene developed with another decoder differs by one factor at every decile, which a frontend that develops raws itself uses to bring its light to the scale the curve is fitted in; null when no decode of the file is known), colour: {long: 12, short: 8, cells: [[r, g, b] | null × 96]} | null (the mean linear Rec. 2020 colour of a grid of cells of the same picture, 12 along its long edge and 8 along its short one, short index major: in scene-linear light another decoder's grid of the same picture differs by one 3 × 3 matrix, which such a frontend fits to bring its colour to this engine's; a picture turned another way differs only by a reversal of either axis)} the base tone curve the photo's file gives it: what a raw is shown through before any edit (fitted to the camera's own picture, else a DNG's own curve). A frontend that develops a raw itself needs it to match this engine's render; `null` for a photo with none (a rendered file, a raw nothing was fitted to). Decodes the photo at thumbnail size when no source of it is cached and the library kept nothing of an earlier session's decode of its file (`decode-facts/`); changes no edit",
            always,
            |s, p| {
                let c = "photo.cameraTone";
                let id = photo_arg(s, p, c)?;
                let tone = s.camera_tone_of(id).map_err(|e| bad(c, e))?;
                let colour = s.scene_colour_of(id).map(|cells| {
                    json!({"long": crate::scene_level::GRID_LONG, "short": crate::scene_level::GRID_SHORT, "cells": cells})
                });
                Ok(json!({"tone": tone.and_then(|t| serde_json::to_value(t).ok()), "level": s.scene_level_of(id), "colour": colour}))
            }
        ),
        cmd!(
            query "photo.localTone",
            "Camera Local Tone",
            [],
            None,
            "{id?} → {localTone: {points: [v, h, n], spacing: [v, h], origin: [v, h], weights: [×5], gamma, gains: [v × h × n] (row-major, the table points innermost), toActive: [a, b, c, d, e, f]} | null} the camera's own local tone mapping a raw's source carries (a DNG `ProfileGainTableMap`, an Apple ProRAW's), which a render applies when the photo's Profile option `profile.camera_local_tone` is on (the default): each pixel of the scene-linear source is multiplied by the gain the map gives its position and colour, before the white balance and before the camera tone curve (`photo.cameraTone`), which is meant for the light after it. The gain at relative active-area position (x, y): the four tables around it interpolated bilinearly (grid origin and spacing relative to the active area, edge tables repeated outside), each looked up linearly at `input × n` (clamped to the last point), `input = clamp((R, G, B, min, max) · weights, 0, 1) ^ gamma` of the pixel in linear ProPhoto (D50) after the baseline exposure. `toActive` maps the oriented picture's relative position (u to the right, v down, 0..1) to it: x = a·u + b·v + c, y = d·u + e·v + f. `null` for a photo whose source has none. Decodes the photo at thumbnail size when no source of it is cached, unless an earlier session's decode of its file, which the library keeps (`decode-facts/`), found none; changes no edit",
            always,
            |s, p| {
                let c = "photo.localTone";
                let id = photo_arg(s, p, c)?;
                let t = s.local_tone_of(id).map_err(|e| bad(c, e))?;
                Ok(json!({"localTone": t.as_deref().map(local_tone_json)}))
            }
        ),
        cmd!(
            query "photo.cameraMatch",
            "Camera Match",
            [],
            None,
            "{id?} → {match: {start_hue_sat: HsvTable | null, matrix: [[3 × 3]] (row-major), hue_sat: HsvTable | null, tone: {knots, chroma} | null} | null} the camera's own look a raw's source carries, which the Camera Matching profile (`lc.camera`) renders: the pixels this engine develops (a raw that starts from LightCraft's neutral look) have `start_hue_sat` undone, then `matrix` (linear Rec. 2020 to linear Rec. 2020) and `hue_sat` (linear ProPhoto RGB, a DNG `ProfileHueSatMap`: `{hue_divisions, sat_divisions, val_divisions, data: [[hue shift °, saturation scale, value scale]] (value-major, hue-middle, saturation-minor), srgb_value}`) applied, and `tone` takes the place of `photo.cameraTone`'s curve (`null`: the default raw tone map). `null` for a photo whose source has no such look: the profile then renders as Color. Decodes the photo at thumbnail size when no source of it is cached, unless an earlier session's decode of its file, which the library keeps (`decode-facts/`), found none; changes no edit",
            always,
            |s, p| {
                let c = "photo.cameraMatch";
                let id = photo_arg(s, p, c)?;
                let m = s.camera_match_of(id).map_err(|e| bad(c, e))?;
                Ok(json!({"match": m.and_then(|m| serde_json::to_value(&*m).ok())}))
            }
        ),
        cmd!(
            query "photo.mattes",
            "Photo Mattes",
            [],
            None,
            "{id?} → {depth: {w, h, data} | null, mattes: [{kind: 0..5, w, h, data}]} the photo's own depth and segmentation mattes, for a frontend that draws Sky, Subject, Background, People and Depth Range masks itself. `depth` is nearness (1 nearest, 0 farthest) over the EXIF-oriented picture as a develop `DepthMap` (`lens_blur.depth`'s form: 8-bit, each byte as its difference from the one to its left, deflated, base64; a plane larger than 2048 px is box-reduced first); `null` when the source has none. Each of `mattes` is one stored matte: `kind` 0 sky, 1 person, 2 skin, 3 hair, 4 teeth, 5 glasses, and `data` the base64 of the raw deflate of its `w * h` alpha bytes (0..255, row-major, oriented like the picture). Lens Blur's estimate is not here (it is in the settings). Decodes the photo at thumbnail size when no source of it is cached, unless an earlier session's decode of its file, which the library keeps (`decode-facts/`), found none; changes no edit",
            always,
            |s, p| {
                let c = "photo.mattes";
                let id = photo_arg(s, p, c)?;
                let mattes = s.mattes_of(id).map_err(|e| bad(c, e))?;
                Ok(mattes.map_or_else(|| json!({"depth": null, "mattes": []}), |m| mattes_json(&m)))
            }
        ),
        cmd!(read "photo.inspect", "Inspect Photo", [], None, "{id?} → the photo's record, with its `albums`, `history`, `stack` and, for a photo of a synced library whose file is not this device's own, `originalStatus` {state: original|loading|preview|onRequest, progress?: 0..1 of its bytes} (where its original stands, for an export that waits for it); `develop.profile.missing: true` as in develop.get", always, |s, p| {
            let id = photo_arg(s, p, "photo.inspect")?;
            let ph = s.catalog.photo(id).ok_or_else(|| bad("photo.inspect", "no such photo"))?;
            let mut v = serde_json::to_value(ph.as_ref()).unwrap_or_default();
            mark_missing_profile(s, v.pointer_mut("/develop/profile"));
            v["albums"] = json!(s.catalog.albums_of(id).iter().map(|a| a.0).collect::<Vec<_>>());
            v["history"] = json!(ph.history.iter().map(|h| h.label.clone()).collect::<Vec<_>>());
            if let Some(st) = s.catalog.stack_of(id) {
                v["stack"] = json!({
                    "id": st.id.0,
                    "photos": st.photos.iter().map(|p| p.0).collect::<Vec<_>>(),
                    "position": st.position(id),
                    "collapsed": st.collapsed,
                });
            }
            if let Some(o) = s.original_status(id) {
                v["originalStatus"] = o;
            }
            Ok(v)
        }),
        cmd!(
            read "develop.get",
            "Get Develop Settings",
            [],
            None,
            "{id?, slim?: bool (the pictures the settings store, an AI Remove fill, a model's selection, a depth map, an expanded area, come as empty strings, their sizes and places kept: a frontend that only draws or lists the edit has no use for them, and a photo with many AI strokes has megabytes of them)} → the photo's develop settings, including `process`, the rendering process they are interpreted by (see develop.updateProcess); `profile.missing: true` when the profile it names can't be rendered with (deleted, or its file missing or damaged): the photo renders without it",
            always,
            |s, p| {
                let id = photo_arg(s, p, "develop.get")?;
                let mut v = s.develop_of(id).map(|d| {
                    let mut v = d.to_json();
                    if let Some(o) = v.as_object_mut() { o.insert("process".into(), json!(d.process)); }
                    mark_missing_profile(s, v.pointer_mut("/profile"));
                    v
                }).unwrap_or(Value::Null);
                if p.get("slim").and_then(Value::as_bool) == Some(true) {
                    blank_blobs(&mut v, 0);
                }
                Ok(v)
            }
        ),
        cmd!(
            query "preset.settings",
            "Preset Preview Settings",
            [],
            None,
            "{id: presetId, photo?: photoId (else the active photo), base?: \"default\", amount?: 0..200 (percent, 100)} → the develop settings of the preset's picture in the Presets panel: the preset over the photo's original, framed as the photo is (what `render.variant {preset}` draws), for a frontend that draws the picture itself; with `base: \"default\"` no photo is needed and the preset goes over the defaults a non-raw photo starts from (a live camera picture); nothing changes",
            always,
            |s, p| {
                let c = "preset.settings";
                let pid = p.get("id").and_then(Value::as_str).ok_or_else(|| bad(c, "missing id"))?;
                let amount = p.get("amount").and_then(Value::as_f64).filter(|a| a.is_finite()).unwrap_or(100.0) / 100.0;
                match p.get("base") {
                    None => {}
                    Some(b) if b.as_str() == Some("default") => {
                        let preset = s.presets.iter().find(|x| x.id == pid).ok_or_else(|| bad(c, format!("no preset `{pid}`")))?;
                        return Ok(preset.apply(&lightcraft_develop::DevelopSettings::default(), amount.clamp(0.0, 2.0)).to_json());
                    }
                    Some(b) => return Err(bad(c, format!("unknown base {b} (only \"default\")"))),
                }
                let id = match p.get("photo").and_then(Value::as_u64) {
                    Some(id) => PhotoId(id),
                    None => s.active().ok_or_else(|| bad(c, "no photo (pass `photo`)"))?,
                };
                let d = s.preset_variant(id, pid, amount).map_err(|e| bad(c, e))?;
                Ok(d.to_json())
            }
        ),
        cmd!(
            query "view.frame",
            "Photo Frame",
            [],
            None,
            "{id?, applyCrop?: true} → {aspect, width, height, toNorm: [a,b,c,d,e,f], fromNorm, crop: {rect, angle, quad: [[x,y] ×4: top-left, top-right, bottom-right, bottom-left of the unflipped crop], toStraight: [6] (image → the straightened frame crop.drag takes), flipH, flipV}, guides: [[x0,y0,x1,y1]] (Guided Perspective's, in image coordinates)} how the photo as shown (cropped, straightened, flipped) maps to the normalized image coordinates masks, spots, the crop and the pickers take: toNorm maps (u, v) in 0..1 across the shown image (top-left first) as (a·u + c·v + e, b·u + d·v + f); fromNorm is its inverse; width × height is the shown image at the photo's own resolution",
            always,
            |s, p| {
                let c = "view.frame";
                let id = p.get("id").and_then(Value::as_u64).map(PhotoId).or(s.active()).ok_or_else(|| bad(c, "no photo (pass `id`)"))?;
                let photo = s.catalog.photo(id).ok_or_else(|| bad(c, format!("no photo {}", id.0)))?;
                let (sw, sh) = (photo.width.max(1) as usize, photo.height.max(1) as usize);
                let d = s.develop_of(id).unwrap_or_default();
                let apply = p.get("applyCrop").and_then(Value::as_bool).unwrap_or(true);
                let frame = lightcraft_pipeline::geometry::Frame::with_lens(sw, sh, &d, apply, s.embedded_lens(id).as_ref());
                let (w, h) = frame.native_size();
                let (w, h) = (if w.is_finite() { w.round().clamp(1.0, 1e9) } else { 1.0 }, if h.is_finite() { h.round().clamp(1.0, 1e9) } else { 1.0 });
                let to = frame.out_to_norm(w as usize, h as usize) * lightcraft_geom::Affine::scale(w, h);
                let from = to.inverse().unwrap_or(lightcraft_geom::Affine::IDENTITY);
                // the crop on the whole photo (the crop tool's frame): its corners, and how a point of the photo maps to
                // the straightened frame `crop.drag` takes
                let g = d.crop.geometry;
                let quad = lightcraft_pipeline::geometry::Frame { crop: g, ..frame.clone() }.crop_quad_norm();
                let (ow, oh) = (frame.ow.max(1.0), frame.oh.max(1.0));
                let centre = lightcraft_geom::Point::new(ow / 2.0, oh / 2.0);
                let straight = lightcraft_geom::Affine::scale(1.0 / ow, 1.0 / oh)
                    * lightcraft_geom::Affine::rotate_about(g.angle.to_radians(), centre)
                    * lightcraft_geom::Affine::scale(ow, oh);
                // Guided Upright's guides in the same image coordinates
                let gf = super::develop::guide_frame(s, id);
                let guides: Vec<[f64; 4]> = d
                    .geometry
                    .guides
                    .iter()
                    .map(|(a, b)| {
                        let (a, b) = (gf.corrected_to_transformed(*a), gf.corrected_to_transformed(*b));
                        [a.x, a.y, b.x, b.y]
                    })
                    .collect();
                Ok(json!({
                    "aspect": w / h, "width": w, "height": h, "toNorm": to.0, "fromNorm": from.0,
                    "guides": guides,
                    "crop": {
                        "rect": [g.rect.x0, g.rect.y0, g.rect.x1, g.rect.y1],
                        "angle": g.angle,
                        "quad": quad.iter().map(|q| [q.x, q.y]).collect::<Vec<_>>(),
                        "toStraight": straight.0,
                        "flipH": d.crop.flip_h,
                        "flipV": d.crop.flip_v,
                    },
                }))
            }
        ),
        cmd!(read "develop.controls", "List Develop Controls", [], None, "{section?, id?, layer?: index} — every slider with range, default and current value (of photo `id`, else the active photo; with `layer`, that double exposure layer's: its own edits, else its photo's); white balance as that photo shows it: Kelvin (the effective white for As Shot and presets) for a raw, `wb.tempRel` / `wb.tintRel` (−100…100, relative to the photo's own colour; `develop.set` takes them) for a rendered photo", always, |s, p| {
            // a photo that is not the active one (a frontend drawing it without opening it); an id the library lacks is the active photo's
            let active = p.get("id").and_then(Value::as_u64).map(PhotoId).filter(|id| s.catalog.photo(*id).is_some()).or_else(|| s.active());
            let d = active.and_then(|id| s.develop_of(id)).unwrap_or_default();
            // a double exposure's photo layer (card #452): its own edits for it, else its photo's in the library, white balance as its photo shows it
            let (active, d) = match p.get("layer").filter(|v| !v.is_null()) {
                Some(v) => {
                    let l = v.as_u64().and_then(|i| usize::try_from(i).ok()).and_then(|i| d.exposure_layers.get(i)).filter(|l| l.is_photo());
                    let l = l.ok_or_else(|| bad("develop.controls", "`layer` must be the index of a photo layer of the photo"))?;
                    let lid = PhotoId(l.photo);
                    let own = l.edits.as_ref().map(|e| std::sync::Arc::new((**e).clone()));
                    (Some(lid).filter(|id| s.catalog.photo(*id).is_some()), own.or_else(|| s.develop_of(lid)).unwrap_or_default())
                }
                None => (active, d),
            };
            let sec = p.get("section").and_then(|v| serde_json::from_value::<lightcraft_develop::Section>(v.clone()).ok());
            // white balance as this photo shows it (the egui app's Color group does the same)
            let photo = active.and_then(|id| s.catalog.photo(id));
            let raw = photo.is_some_and(|p| p.develops_raw() && !p.relative_wb());
            // (with no photo, the plain table: Kelvin)
            let relative = photo.is_some() && !raw;
            let as_shot_rel = d.wb.mode == lightcraft_develop::WbMode::AsShot && photo.is_some_and(|p| p.relative_wb());
            let effective = (raw && photo.is_some()).then(|| active.map(|id| lightcraft_pipeline::local::effective_wb(&s.source_info(id), &d))).flatten();
            // (a raw's white balance sits back at the white the camera recorded, not at 6500 K / 0: the default a
            // reset, a detent and a double tap go to)
            let as_shot = (raw && photo.is_some()).then(|| active.map(|id| s.source_info(id))).flatten().map(|i| (i.as_shot_temp, i.as_shot_tint));
            Ok(Value::Array(controls::listed(&d, sec, controls::WbShown { relative, as_shot_rel, effective, as_shot })))
        }),
        cmd!(read "presets.list", "List Presets", [], None, "{} → [{id, name, group, favorite, builtin (built-in or the sync server's: not editable), hidden (the preset itself, `preset.hide`), look?: the app pack profile it sets (`lut:pack-…`), absent?: true when that look's table is not on this device (`pack.set` `absent`)}]", always, |s, _| {
            // (an app pack's presets are never hidden: what a server or another device hides doesn't reach them)
            let hidden = |id: &String| s.hidden_presets.presets.contains(id) && !s.is_pack_preset(id);
            Ok(Value::Array(
                s.ordered_presets()
                    .into_iter()
                    .map(|p| {
                        let mut v = json!({"id": p.id, "name": p.name, "group": p.group, "favorite": p.favorite, "builtin": p.builtin, "hidden": hidden(&p.id)});
                        // (the pack look a preset sets: a frontend fetches an absent one's table before it applies the preset)
                        if let Some(look) = p.settings.get("profile").and_then(|q| q.get("id")).and_then(Value::as_str).filter(|id| crate::cmd::packs::is_pack_profile(id)) {
                            v["look"] = json!(look);
                            if s.absent_look(look).is_some() {
                                v["absent"] = json!(true);
                            }
                        }
                        v
                    })
                    .collect(),
            ))
        }),
        cmd!(
            read "presets.groups",
            "List Preset Groups",
            [],
            None,
            "{details?: bool} — the preset groups in the order the Presets panel shows them → [name], or with details [{name, hidden (`preset.hideGroup`), builtin (holds built-in or server presets: can't be renamed), user (holds the user's presets), favorite (starred, `preset.favoriteGroup`)}]",
            always,
            |s, p| {
                let groups = s.preset_groups();
                if !p.get("details").and_then(Value::as_bool).unwrap_or(false) {
                    return Ok(json!(groups));
                }
                let mut kinds: std::collections::HashMap<&str, (bool, bool)> = std::collections::HashMap::new();
                for pr in s.presets.iter() {
                    let k = kinds.entry(pr.group.as_str()).or_default();
                    k.0 |= pr.builtin;
                    k.1 |= !pr.builtin;
                }
                Ok(Value::Array(
                    groups
                        .iter()
                        .map(|g| {
                            let (builtin, user) = kinds.get(g.as_str()).copied().unwrap_or_default();
                            json!({"name": g, "hidden": s.hidden_presets.groups.contains(g) && !s.is_pack_group(g), "builtin": builtin, "user": user, "favorite": s.presets.favorite_groups().contains(g)})
                        })
                        .collect(),
                ))
            }
        ),
        cmd!(read "profiles.list", "List Profiles", [], None, "{} — every profile (built-in, then imported LUTs and XMP profiles marked `imported`; colorTable: supported | notSupported | missing | unreadable for an XMP profile with a colour table, tableError, curveAssumed, cameraModel, and all of it in words as note) with its group and favourite flag", always, |s, _| {
            let favorite = |id: &str| s.profile_favorites.iter().any(|f| f == id);
            let builtin = crate::presets::PROFILES.iter().map(|p| json!({"id": p.id, "name": p.name, "group": p.group, "favorite": favorite(p.id)}));
            // imported LUT profiles too (#618), marked as in `profiles.menu`
            // (a profile read from XMP with a colour table says whether it is used: `colorTable`)
            let imported = s.lut_profiles.iter().map(|p| {
                let mut v = json!({"id": p.id, "name": p.name, "group": p.group, "favorite": favorite(&p.id), "imported": true});
                p.report_fields_in(&mut v, &s.media.imported_profiles);
                v
            });
            // (a pack's look whose table is not on this device, `pack.set` `absent`, says so)
            let packs = s.pack_profiles().map(|p| {
                let mut v = json!({"id": p.id, "name": p.name, "group": p.group, "favorite": favorite(&p.id), "pack": true});
                if p.file.is_empty() {
                    v["absent"] = json!(true);
                }
                v
            });
            let mut all: Vec<Value> = builtin.chain(packs).chain(imported).collect();
            crate::presets::sort_by_order(&mut all, s.item_order.profiles.as_deref(), |p| p["id"].as_str().unwrap_or_default());
            Ok(Value::Array(all))
        }),
        cmd!(read "profiles.menu", "Profile Menu", [], None, "{} — favourites, recent (newest first) and groups", always, |s, _| Ok(s.profile_menu())),
        cmd!(read "history.list", "List History", [], None, "{id?} — returns {history: labels oldest first, times: when each step was made (UTC, no zone; null for a step from before steps kept a time), cursor: index of the step the settings are at (later steps can be returned to), versions}", has_active, |s, p| {
            let id = photo_arg(s, p, "history.list")?;
            let ph = s.catalog.photo(id).ok_or_else(|| bad("history.list", "no such photo"))?;
            Ok(json!({
                "history": ph.history.iter().map(|h| h.label.clone()).collect::<Vec<_>>(),
                "times": ph.history.iter().map(|h| h.at.clone()).collect::<Vec<_>>(),
                "cursor": ph.history_index(),
                "versions": ph.versions.iter().map(|v| json!({"name": v.name, "created": v.created})).collect::<Vec<_>>(),
            }))
        }),
        cmd!(query "app.gpu", "GPU Rendering", [], None, "{enabled?: bool, wait?: bool} — allow/forbid GPU rendering (CPU fallback; LIGHTCRAFT_GPU=0 forbids it for the process); returns {enabled, available, adapter, reason (why the GPU is off), lastFallback (latest render redone on the CPU, and why)}. wait: false never waits for a device still being created (available, adapter and reason are then null and the device is created in the background; with GPU rendering off they say so at once)", always, |_, p| {
            if let Some(on) = p.get("enabled").and_then(Value::as_bool) {
                lightcraft_gpu::set_enabled(on);
            }
            // the UI applies the setting on its first frame: it must not wait seconds for the
            // device there (issue #136; `warm_up` creates it off the UI thread)
            if p.get("wait").and_then(Value::as_bool) == Some(false) && !lightcraft_gpu::ready() {
                // off (preference, environment): known at once, and asking the adapter would
                // create the device; on: still being created, so nothing is known yet
                let on = lightcraft_gpu::enabled();
                if on {
                    // a caller that never waits still gets an answer later (off the UI thread;
                    // starts at most once)
                    lightcraft_gpu::warm_up();
                }
                return Ok(json!({
                    "enabled": on,
                    "available": if on { Value::Null } else { Value::Bool(false) },
                    "adapter": null,
                    "reason": if on { None } else { lightcraft_gpu::unavailable_reason() },
                    "lastFallback": lightcraft_gpu::last_fallback(),
                }));
            }
            Ok(json!({
                "enabled": lightcraft_gpu::enabled(),
                "available": lightcraft_gpu::available(),
                "adapter": lightcraft_gpu::adapter_name(),
                "reason": lightcraft_gpu::unavailable_reason(),
                "lastFallback": lightcraft_gpu::last_fallback(),
            }))
        }),
        cmd!(read "library.memory", "Memory Usage", [], None, "{} — bytes held by each cache (decoded sources, rendered previews, GPU buffers; heap when instrumented), and the catalog's photo records beside them", always, |s, _| {
            Ok(serde_json::to_value(s.memory_report()).unwrap_or_default())
        }),
        cmd!(query "app.memoryBudget", "Memory Budget", [], None, "{mb?: number} — the process's memory budget shared by the caches, in MB; returns the memory report. Missing: report only. 0: automatic, a quarter of RAM or of the cgroup memory limit, at most 1536 MB (under a small limit it can be below 64 MB). 64..1048576: that many MB", always, |s, p| {
            if let Some(mb) = p.get("mb").and_then(Value::as_f64) {
                if mb == 0.0 {
                    s.reset_memory_budget();
                } else if (64.0..=1_048_576.0).contains(&mb) {
                    s.set_memory_budget((mb * 1048576.0) as usize);
                } else {
                    return Err(bad("app.memoryBudget", "mb must be 0 for the automatic budget (which can be below 64 MB), or a number of megabytes from 64 to 1048576"));
                }
            }
            Ok(serde_json::to_value(s.memory_report()).unwrap_or_default())
        }),
        cmd!(query "app.hotPixelLimit", "Hot Pixel Limit", [], None, "{percent?: number} — Remove Hot Pixels leaves a raw alone when more than this share of its photosites would be replaced (0.001..100 %, default 0.2 %; real light it keeps doesn't count); returns {percent, default}", always, |s, p| {
            if let Some(v) = p.get("percent").filter(|v| !v.is_null()) {
                let Some(percent) = v.as_f64().filter(|x| (0.001..=100.0).contains(x)) else {
                    return Err(bad("app.hotPixelLimit", "percent must be a number in 0.001..100"));
                };
                // (the default as an `f32` from the app's settings, 0.2000000029…, is the default: its keys stay)
                let default = lightcraft_raw::HOT_PIXEL_MAX_SHARE;
                let share = if (percent / 100.0 / default - 1.0).abs() < 1e-6 { default } else { percent / 100.0 };
                if crate::files::set_hot_pixel_limit(share) {
                    // decoded with the old limit, and their render keys change
                    s.media.clear_sources();
                    // and so do the names of the denoised pictures of photos that remove hot pixels (#5650)
                    s.denoise_hot_pixel_limit_changed();
                    // (and the preset previews' Auto white balance worked out on those pixels)
                    s.auto_wb_memo.clear();
                }
            }
            Ok(json!({"percent": crate::files::hot_pixel_limit() * 100.0, "default": lightcraft_raw::HOT_PIXEL_MAX_SHARE * 100.0}))
        }),
        cmd!(read "journal.list", "Command Journal", [], None, "{limit?}", always, |s, p| {
            let lim = p.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
            let start = s.journal.len().saturating_sub(lim);
            Ok(Value::Array(s.journal[start..].iter().map(|(c, p)| json!({"command": c, "params": p})).collect()))
        }),
    ]
}

#[cfg(test)]
mod pagination_tests {
    use super::*;

    #[test]
    fn photo_summaries_include_import_date_and_file_size() {
        let mut photo = Photo::new(
            PhotoId(1),
            lightcraft_catalog::Source::File { path: "photo.jpg".into() },
            "photo.jpg",
            "JPEG",
            10,
            10,
            "2026-11-16T10:00:00Z",
        );
        photo.file_size = 2048;
        let summary = photo_summary(&photo);
        assert_eq!(summary["fileSize"], 2048);
        assert_eq!(summary["imported"], "2026-11-16T10:00:00Z");
    }

    #[test]
    fn offsets_and_limits_saturate_instead_of_wrapping_on_wasm() {
        assert_eq!(pagination_usize(0), 0);
        assert_eq!(pagination_usize(200), 200);
        assert_eq!(pagination_usize(u64::MAX), usize::MAX);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(pagination_usize(u64::from(u32::MAX) + 1), usize::MAX);
    }

    #[test]
    fn slim_settings_lose_their_pictures_and_nothing_else() {
        let blob = "A".repeat(5000);
        let mut v = json!({
            "exposure": 1.0,
            "spots": [{"mode": "remove", "points": [[0.1, 0.2]], "fill": {"w": 64, "h": 64, "rect": [0.0, 0.0, 1.0, 1.0], "scale": 2.0, "data": blob}}],
            "masks": [{"components": [{"shape": {"kind": "object", "seg": {"side": 64, "data": blob}}}]}],
            "note": {"data": "short"},
        });
        let before = v.to_string().len();
        blank_blobs(&mut v, 0);
        assert!(v.to_string().len() < before - 9000);
        assert_eq!(v["spots"][0]["fill"]["data"], "");
        assert_eq!(v["spots"][0]["fill"]["w"], 64);
        assert_eq!(v["masks"][0]["components"][0]["shape"]["seg"]["data"], "");
        assert_eq!(v["masks"][0]["components"][0]["shape"]["kind"], "object");
        assert_eq!(v["note"]["data"], "short");
        // (a tree deeper than the bound is left alone, not recursed to the bottom)
        let mut deep = json!({"data": blob});
        for _ in 0..200 {
            deep = json!({"x": deep});
        }
        blank_blobs(&mut deep, 0);
    }

    #[test]
    fn catalog_query_with_album_filter_uses_library_sort_when_sort_is_omitted() {
        use lightcraft_catalog::{Op, Photo, PhotoId, Source};

        let mut s = Session::new();
        for (id, name, date) in [(1, "c.jpg", "2026-01-03T10:00:00"), (2, "a.jpg", "2026-01-01T10:00:00"), (3, "b.jpg", "2026-01-02T10:00:00")] {
            let photo = Photo::new(PhotoId(id), Source::Demo { scene: id as u32 }, name, "JPEG", 100, 100, date);
            s.catalog.apply(Op::AddPhoto { photo: Box::new(photo) }).unwrap();
        }
        let album = s.execute("album.create", &json!({"name": "Trip"})).unwrap()["id"].as_u64().unwrap();
        s.execute("album.addPhotos", &json!({"id": album, "ids": [1, 2, 3]})).unwrap();

        s.execute("library.sort", &json!({"key": "fileName", "ascending": true})).unwrap();

        let names =
            |res: Value| -> Vec<String> { res["photos"].as_array().unwrap().iter().map(|p| p["fileName"].as_str().unwrap().to_string()).collect() };

        let by_session_sort = s.execute("catalog.query", &json!({"filter": {"album": album}})).unwrap();
        assert_eq!(names(by_session_sort), vec!["a.jpg", "b.jpg", "c.jpg"]);

        let by_explicit_sort =
            s.execute("catalog.query", &json!({"filter": {"album": album}, "sort": {"key": "fileName", "ascending": false}})).unwrap();
        assert_eq!(names(by_explicit_sort), vec!["c.jpg", "b.jpg", "a.jpg"]);
    }
}
