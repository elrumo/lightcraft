//! Read-only queries (not journaled): catalog, photos, develop state, controls, presets, albums.

use std::collections::{HashMap, HashSet};

use lightcraft_catalog::{Album, AlbumId, Photo, PhotoId};
use lightcraft_develop::controls;
use serde_json::{Value, json};

use super::{CommandSpec, always, bad, cmd, has_active};
use crate::{LibrarySource, Session};

pub fn photo_summary(p: &Photo) -> Value {
    let mut v = json!({
        "id": p.id.0,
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

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(query "catalog.query", "Query Photos", [], None, "{filter?: Filter, sort?: Sort, offset?, limit?} — omit filter to list the current view; a stacked photo has `stack: {count, position, collapsed}`", always, |s, p| {
            let ids = if p.get("filter").is_some() || p.get("sort").is_some() {
                let f = p.get("filter").map(|f| serde_json::from_value(f.clone())).transpose().map_err(|e| bad("catalog.query", e.to_string()))?.unwrap_or_default();
                let so = p.get("sort").map(|f| serde_json::from_value(f.clone())).transpose().map_err(|e| bad("catalog.query", e.to_string()))?.unwrap_or_default();
                s.catalog.query(&f, &so)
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
            Ok(json!({"total": ids.len(), "photos": items}))
        }),
        cmd!(query "catalog.flags", "Photo Status Flags", [], None,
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
        cmd!(query "catalog.aspects", "Photo Shapes", [], None,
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
            query "catalog.stats",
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
        cmd!(query "library.state", "Library State", [], None, "{}", always, |s, _| {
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
        cmd!(query "photo.allMetadata", "All Metadata", [], None, "{id?} → {exif: [{group, tag, name, value}], xmp: [{name, value}]} — every EXIF / TIFF / GPS tag of the file and its XMP properties", always, |s, p| {
            let id = photo_arg(s, p, "photo.allMetadata")?;
            let ph = s.catalog.photo(id).ok_or_else(|| super::bad("photo.allMetadata", "no such photo"))?.clone();
            let lightcraft_catalog::Source::File { path } = &ph.source else {
                return Ok(json!({"exif": [], "xmp": [], "note": "a generated demo photo has no file"}));
            };
            let bytes = match &s.media.file_bytes {
                Some(r) => r(path),
                None => std::fs::read(path).map_err(|e| format!("{path}: {e}")),
            }
            .map_err(|e| super::bad("photo.allMetadata", e))?;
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
            Ok(json!({"exif": exif, "xmp": xmp}))
        }),
        cmd!(query "albums.list", "List Albums", [], None, "{}", always, |s, _| {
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
        cmd!(query "photo.inspect", "Inspect Photo", [], None, "{id?} → the photo's record, with its `albums`, `history`, `stack` and, for a photo of a synced library whose file is not this device's own, `originalStatus` {state: original|loading|preview|onRequest, progress?: 0..1 of its bytes} (where its original stands, for an export that waits for it)", always, |s, p| {
            let id = photo_arg(s, p, "photo.inspect")?;
            let ph = s.catalog.photo(id).ok_or_else(|| bad("photo.inspect", "no such photo"))?;
            let mut v = serde_json::to_value(ph.as_ref()).unwrap_or_default();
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
            query "develop.get",
            "Get Develop Settings",
            [],
            None,
            "{id?, slim?: bool (the pictures the settings store, an AI Remove fill, a model's selection, a depth map, an expanded area, come as empty strings, their sizes and places kept: a frontend that only draws or lists the edit has no use for them, and a photo with many AI strokes has megabytes of them)} → the photo's develop settings, including its rendering process (develop.updateProcess)",
            always,
            |s, p| {
                let id = photo_arg(s, p, "develop.get")?;
                let mut v = s.develop_of(id).map(|d| {
                    let mut v = d.to_json();
                    if let Some(o) = v.as_object_mut() { o.insert("process".into(), json!(d.process)); }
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
        cmd!(query "develop.controls", "List Develop Controls", [], None, "{section?, id?, layer?: index} — every slider with range, default and current value (of photo `id`, else the active photo; with `layer`, that double exposure layer's: its own edits, else its photo's); white balance as that photo shows it: Kelvin (the effective white for As Shot and presets) for a raw, `wb.tempRel` / `wb.tintRel` (−100…100, relative to the photo's own colour; `develop.set` takes them) for a rendered photo", always, |s, p| {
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
        cmd!(query "presets.list", "List Presets", [], None, "{} → [{id, name, group, favorite, builtin (built-in or the sync server's: not editable), hidden (the preset itself, `preset.hide`), look?: the app pack profile it sets (`lut:pack-…`), absent?: true when that look's table is not on this device (`pack.set` `absent`)}]", always, |s, _| {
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
            query "presets.groups",
            "List Preset Groups",
            [],
            None,
            "{details?: bool} — the preset groups in the order the Presets panel shows them → [name], or with details [{name, hidden (`preset.hideGroup`), builtin (holds built-in or server presets: can't be renamed), user (holds the user's presets)}]",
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
                            json!({"name": g, "hidden": s.hidden_presets.groups.contains(g) && !s.is_pack_group(g), "builtin": builtin, "user": user})
                        })
                        .collect(),
                ))
            }
        ),
        cmd!(query "profiles.list", "List Profiles", [], None, "{} — every profile (built-in, then imported LUTs marked `imported`) with its group and favourite flag", always, |s, _| {
            let favorite = |id: &str| s.profile_favorites.iter().any(|f| f == id);
            let builtin = crate::presets::PROFILES.iter().map(|p| json!({"id": p.id, "name": p.name, "group": p.group, "favorite": favorite(p.id)}));
            // imported LUT profiles too (#618), marked as in `profiles.menu`
            let imported =
                s.lut_profiles.iter().map(|p| json!({"id": p.id, "name": p.name, "group": p.group, "favorite": favorite(&p.id), "imported": true}));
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
        cmd!(query "profiles.menu", "Profile Menu", [], None, "{} — favourites, recent (newest first) and groups", always, |s, _| Ok(s.profile_menu())),
        cmd!(query "history.list", "List History", [], None, "{id?} — returns {history: labels oldest first, times: when each step was made (UTC, no zone; null for a step from before steps kept a time), cursor: index of the step the settings are at (later steps can be returned to), versions}", has_active, |s, p| {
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
        cmd!(query "library.memory", "Memory Usage", [], None, "{} — bytes held by each cache (decoded sources, rendered previews, GPU buffers; heap when instrumented)", always, |s, _| {
            Ok(serde_json::to_value(s.memory_report()).unwrap_or_default())
        }),
        cmd!(query "app.memoryBudget", "Memory Budget", [], None, "{mb?: number} — set the memory budget shared by the caches (default: a quarter of RAM, at most 1536 MB); returns the report", always, |s, p| {
            if let Some(mb) = p.get("mb").and_then(Value::as_f64) {
                if !(64.0..=1_048_576.0).contains(&mb) {
                    return Err(bad("app.memoryBudget", "mb must be 64..1048576"));
                }
                s.set_memory_budget((mb * 1048576.0) as usize);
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
                }
            }
            Ok(json!({"percent": crate::files::hot_pixel_limit() * 100.0, "default": lightcraft_raw::HOT_PIXEL_MAX_SHARE * 100.0}))
        }),
        cmd!(query "journal.list", "Command Journal", [], None, "{limit?}", always, |s, p| {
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
}
