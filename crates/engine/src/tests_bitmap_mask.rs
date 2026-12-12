//! Object selections that come from outside the engine as a coverage picture (Apple Vision in a
//! native frontend): `mask.inputImage` shows the photo as a selection model sees it, `mask.add` /
//! `mask.setObject` take the answer. None of it needs the SAM 3 model.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use lightcraft_develop::{MaskShape, PeopleSource, SegMask};
use serde_json::{Value, json};

use crate::Session;

/// A `w × h` coverage picture with the columns left of `edge` in, as a `bitmap` parameter.
fn bitmap(w: usize, h: usize, edge: usize) -> Value {
    let cov: Vec<u8> = (0..w * h).map(|i| if i % w < edge { 255 } else { 0 }).collect();
    json!({"width": w, "height": h, "data": STANDARD.encode(cov)})
}

/// The Object selections of the active photo's masks: (taps in, taps out, stored segmentation).
fn objects(s: &Session) -> Vec<(usize, usize, Option<SegMask>)> {
    let d = s.develop_of(s.active().unwrap()).unwrap();
    d.masks
        .iter()
        .flat_map(|m| m.components.iter())
        .filter_map(|c| match &c.shape {
            MaskShape::Object { hint, exclude, seg, .. } => Some((hint.len(), exclude.len(), seg.clone())),
            _ => None,
        })
        .collect()
}

/// Logit of `seg` at grid cell column `x` of the middle row.
fn logit_at(seg: &SegMask, x: usize) -> f32 {
    let side = seg.side as usize;
    seg.logits().unwrap()[side / 2 * side + x]
}

#[test]
fn the_input_image_is_a_png_of_the_photo_within_the_size_asked() {
    let mut s = Session::with_demo();
    let r = s.execute("mask.inputImage", &json!({"maxEdge": 200})).unwrap();
    let (w, h) = (r["width"].as_u64().unwrap(), r["height"].as_u64().unwrap());
    assert!((16..=200).contains(&w) && (16..=200).contains(&h), "{w}×{h}");
    let png = STANDARD.decode(r["png"].as_str().unwrap()).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    // IHDR: width and height, big endian
    assert_eq!(u64::from(u32::from_be_bytes(png[16..20].try_into().unwrap())), w);
    assert_eq!(u64::from(u32::from_be_bytes(png[20..24].try_into().unwrap())), h);
    assert_eq!(r["photo"].as_u64(), s.active().map(|id| id.0));
}

#[test]
fn a_bitmap_becomes_an_object_mask_without_any_model() {
    let mut s = Session::with_demo();
    s.execute(
        "mask.add",
        &json!({"kind": "object", "name": "Subject", "bitmap": bitmap(64, 32, 40), "points": [[0.2, 0.5]], "exclude": [[0.9, 0.5]]}),
    )
    .unwrap();
    let o = objects(&s);
    assert_eq!(o.len(), 1);
    let (taps_in, taps_out, seg) = &o[0];
    assert_eq!((*taps_in, *taps_out), (1, 1), "the taps are kept for their dots");
    let seg = seg.as_ref().unwrap();
    // 40 of 64 columns in: 62.5 % of the cells across
    let at = |f: f64| logit_at(seg, (f * seg.side as f64) as usize);
    assert!(at(0.02) > 5.0 && at(0.58) > 5.0, "{} {}", at(0.02), at(0.58));
    assert!(at(0.645) < -5.0 && at(0.999) < -5.0, "{} {}", at(0.645), at(0.999));
}

/// A selection from a system segmenter keeps its own detail: a line two pixels wide in a picture
/// as wide as the segmenter sees stays selected (on a grid of half that, the cells were two to
/// three pixels across, held only part of the line, and it came out half selected).
#[test]
fn a_thin_part_of_a_selection_is_kept() {
    let mut s = Session::with_demo();
    let (w, h) = (1000, 300);
    let cov: Vec<u8> = (0..w * h).map(|i| if (501..503).contains(&(i % w)) { 255 } else { 0 }).collect();
    let bitmap = json!({"width": w, "height": h, "data": STANDARD.encode(cov)});
    s.execute("mask.add", &json!({"kind": "object", "bitmap": bitmap, "points": [[0.501, 0.5]]})).unwrap();
    let seg = objects(&s)[0].2.clone().unwrap();
    let side = seg.side as usize;
    let best = (0..side).map(|x| logit_at(&seg, x)).fold(f32::MIN, f32::max);
    assert!(best > 3.0, "the line's strongest cell: logit {best} on a grid of {side}");
}

#[test]
fn set_object_replaces_the_selection_in_one_undo_step() {
    let mut s = Session::with_demo();
    s.execute("mask.add", &json!({"kind": "object", "bitmap": bitmap(32, 32, 8), "points": [[0.1, 0.5]]})).unwrap();
    s.execute("mask.setObject", &json!({"bitmap": bitmap(32, 32, 24), "points": [[0.1, 0.5], [0.6, 0.5]], "exclude": [[0.95, 0.5]]})).unwrap();
    let o = objects(&s);
    assert_eq!(o.len(), 1, "replaced, not added");
    assert_eq!((o[0].0, o[0].1), (2, 1));
    let seg = o[0].2.clone().unwrap();
    let at = |f: f64| logit_at(&seg, (f * seg.side as f64) as usize);
    assert!(at(0.58) > 5.0 && at(0.88) < -5.0, "the wider selection replaced the narrow one");
    s.execute("edit.undo", &json!({})).unwrap();
    let o = objects(&s);
    assert_eq!((o[0].0, o[0].1), (1, 0), "one undo step goes back to the first selection");
    assert!(logit_at(o[0].2.as_ref().unwrap(), 300) < -5.0);
}

#[test]
fn a_bad_bitmap_is_a_clear_error_and_changes_nothing() {
    let mut s = Session::with_demo();
    let short = json!({"width": 8, "height": 8, "data": STANDARD.encode([255u8; 10])});
    let e = s.execute("mask.add", &json!({"kind": "object", "bitmap": short})).unwrap_err().to_string();
    assert!(e.contains("width × height"), "{e}");
    let e = s.execute("mask.add", &json!({"kind": "object", "bitmap": {"width": 2, "height": 2, "data": "not base64 !"}})).unwrap_err().to_string();
    assert!(e.contains("base64"), "{e}");
    let e = s.execute("mask.add", &json!({"kind": "object", "bitmap": {"width": -1, "height": 2, "data": ""}})).unwrap_err().to_string();
    assert!(e.contains("width"), "{e}");
    let huge = json!({"width": 100_000, "height": 1, "data": ""});
    assert!(s.execute("mask.add", &json!({"kind": "object", "bitmap": huge})).is_err());
    assert!(objects(&s).is_empty());
    // setObject needs a bitmap, and a mask that has an Object selection
    assert!(s.execute("mask.setObject", &json!({})).unwrap_err().to_string().contains("bitmap"));
    s.execute("mask.add", &json!({"kind": "radial"})).unwrap();
    let e = s.execute("mask.setObject", &json!({"bitmap": bitmap(4, 4, 2)})).unwrap_err().to_string();
    assert!(e.contains("Object selection"), "{e}");
}

/// The active photo's spots.
fn spots(s: &Session) -> Vec<lightcraft_develop::Spot> {
    s.develop_of(s.active().unwrap()).unwrap().spots.clone()
}

#[test]
fn a_tapped_object_becomes_a_spot_with_its_shape() {
    let mut s = Session::with_demo();
    // the block of columns 16..24 (of 64) and rows 8..16 (of 32) is what was tapped
    let (w, h) = (64usize, 32usize);
    let cov: Vec<u8> = (0..w * h).map(|i| if (16..24).contains(&(i % w)) && (8..16).contains(&(i / w)) { 255 } else { 0 }).collect();
    let bitmap = json!({"width": w, "height": h, "data": STANDARD.encode(&cov)});
    let r = s.execute("spot.add", &json!({"mode": "remove", "bitmap": bitmap})).unwrap();
    assert_eq!(r["index"], 0);
    let sp = &spots(&s)[0];
    // the centre and the corners of the object's box: columns 16–24 and rows 8–16
    let near = |p: &lightcraft_geom::Point, x: f64, y: f64| (p.x - x).abs() < 1e-9 && (p.y - y).abs() < 1e-9;
    assert_eq!(sp.points.len(), 3);
    assert!(near(&sp.points[0], 20.0 / 64.0, 12.0 / 32.0), "{:?}", sp.points[0]);
    assert!(near(&sp.points[1], 16.0 / 64.0, 8.0 / 32.0) && near(&sp.points[2], 24.0 / 64.0, 16.0 / 32.0), "{:?}", sp.points);
    assert!(sp.size < 0.01, "a hair past the edge: {}", sp.size);
    let shape = sp.shape.as_ref().unwrap();
    // its grid covers the box and a margin, and says the object is in the middle
    let r = shape.rect.unwrap();
    assert!(r[0] < 0.25 && r[2] > 0.375 && r[1] < 0.25 && r[3] > 0.5, "{r:?}");
    let side = shape.side as usize;
    assert!(shape.logits().unwrap()[side / 2 * side + side / 2] > 5.0);
    // moving the spot moves its shape along
    s.execute("spot.update", &json!({"index": 0, "move": [0.1, 0.05]})).unwrap();
    let moved = spots(&s)[0].shape.as_ref().unwrap().rect.unwrap();
    assert!((moved[0] - r[0] - 0.1).abs() < 1e-9 && (moved[3] - r[3] - 0.05).abs() < 1e-9, "{moved:?} vs {r:?}");
    // one undo step per change; an object tapped in this photo is not copied to another
    let copied = lightcraft_develop::extract_groups(&s.develop_of(s.active().unwrap()).unwrap(), &[lightcraft_develop::SettingsGroup::Spots]);
    assert!(copied["spots"].as_array().unwrap().is_empty(), "{copied}");
    s.execute("edit.undo", &json!({})).unwrap();
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(spots(&s).is_empty());
}

#[test]
fn a_tap_that_selected_nothing_adds_no_spot() {
    let mut s = Session::with_demo();
    let bitmap = json!({"width": 8, "height": 8, "data": STANDARD.encode([0u8; 64])});
    let e = s.execute("spot.add", &json!({"bitmap": bitmap})).unwrap_err().to_string();
    assert!(e.contains("selects nothing"), "{e}");
    assert!(spots(&s).is_empty());
    assert!(s.execute("spot.add", &json!({})).unwrap_err().to_string().contains("missing points"));
}

/// A `w × h` coverage picture with the pixels whose centres fall in `[x0, y0, x1, y1]` (normalized) in.
fn block(w: usize, h: usize, b: [f64; 4]) -> Value {
    let cov: Vec<u8> = (0..w * h)
        .map(|i| {
            let (x, y) = (((i % w) as f64 + 0.5) / w as f64, ((i / w) as f64 + 0.5) / h as f64);
            if (b[0]..b[2]).contains(&x) && (b[1]..b[3]).contains(&y) { 255 } else { 0 }
        })
        .collect();
    json!({"width": w, "height": h, "data": STANDARD.encode(cov)})
}

/// `b` (normalized to the photo) in the coordinates of `r`, a part of it.
fn within(b: [f64; 4], r: [f64; 4]) -> [f64; 4] {
    let (rw, rh) = (r[2] - r[0], r[3] - r[1]);
    [(b[0] - r[0]) / rw, (b[1] - r[1]) / rh, (b[2] - r[0]) / rw, (b[3] - r[1]) / rh]
}

/// A native segmenter's selection of a small object gets a zoomed-in second pass: the engine says where to look (with
/// the taps placed there), renders that part, and keeps the answer as the selection's detail only when it is the same
/// object (and the selection hasn't changed since).
#[test]
fn a_small_selection_gets_a_zoomed_in_pass_that_must_agree_with_it() {
    let mut s = Session::with_demo();
    let object = [0.5, 0.4, 0.6, 0.55];
    s.execute("mask.add", &json!({"kind": "object", "bitmap": block(400, 300, object), "points": [[0.55, 0.47]], "exclude": [[0.05, 0.05]]}))
        .unwrap();
    let r = s.execute("mask.detailRegion", &json!({})).unwrap();
    let rect: [f64; 4] = serde_json::from_value(r["rect"].clone()).unwrap();
    assert!(rect[0] < 0.5 && rect[2] > 0.6 && rect[1] < 0.4 && rect[3] > 0.55, "{rect:?} frames the object");
    assert!((rect[2] - rect[0]) * (rect[3] - rect[1]) < 0.3, "{rect:?} is a small part of the photo");
    // the tap is placed in the part; the excluded one far outside it is left out
    let tap = r["points"][0].as_array().unwrap();
    let want = within([0.55, 0.47, 0.55, 0.47], rect);
    assert!((tap[0].as_f64().unwrap() - want[0]).abs() < 1e-9 && (tap[1].as_f64().unwrap() - want[1]).abs() < 1e-9, "{r}");
    assert_eq!(r["exclude"].as_array().map(Vec::len), Some(0));
    let key = r["key"].as_str().unwrap().to_owned();

    // the picture of that part
    let img = s.execute("mask.inputImage", &json!({"rect": rect, "maxEdge": 256})).unwrap();
    assert!(img["width"].as_u64().unwrap() <= 256 && img["height"].as_u64().unwrap() <= 256, "{}", img["width"]);
    assert_eq!(img["rect"], r["rect"]);
    assert!(s.execute("mask.inputImage", &json!({"rect": [0.5, 0.5, 0.5, 0.9]})).is_err(), "a sliver is no part");

    // another object there is refused, a stale key too; the same object at finer detail is kept
    let elsewhere = within([rect[0], rect[1], rect[0] + 0.02, rect[1] + 0.02], rect);
    assert!(s.execute("mask.setDetail", &json!({"rect": rect, "bitmap": block(200, 200, elsewhere), "key": key})).is_err());
    let same = block(200, 200, within(object, rect));
    assert!(s.execute("mask.setDetail", &json!({"rect": rect, "bitmap": same, "key": "0000000000000000"})).is_err());
    s.execute("mask.setDetail", &json!({"rect": rect, "bitmap": same, "key": key})).unwrap();
    let d = s.develop_of(s.active().unwrap()).unwrap();
    let MaskShape::Object { detail, .. } = &d.masks[0].components[0].shape else { panic!("object") };
    assert_eq!(detail.len(), 1);
    assert_eq!(detail[0].rect, Some(rect));
    // one undo step takes it away
    s.execute("edit.undo", &json!({})).unwrap();
    let d = s.develop_of(s.active().unwrap()).unwrap();
    assert!(matches!(&d.masks[0].components[0].shape, MaskShape::Object { detail, .. } if detail.is_empty()));
}

#[test]
fn a_selection_over_most_of_the_photo_or_none_gets_no_zoomed_in_pass() {
    let mut s = Session::with_demo();
    s.execute("mask.add", &json!({"kind": "object", "bitmap": block(400, 300, [0.05, 0.05, 0.95, 0.95])})).unwrap();
    assert_eq!(s.execute("mask.detailRegion", &json!({})).unwrap(), Value::Null);
    // a mask with no Object selection is an error, a damaged rect too
    s.execute("mask.add", &json!({"kind": "radial"})).unwrap();
    assert!(s.execute("mask.detailRegion", &json!({})).is_err());
    assert!(s.execute("mask.setDetail", &json!({"rect": "x", "bitmap": block(4, 4, [0.0, 0.0, 1.0, 1.0])})).is_err());
}

/// The selection of photo `id`'s first mask's first part (`None`: no such part, or not selected yet).
fn first_seg(s: &Session, id: crate::PhotoId) -> Option<SegMask> {
    match &s.develop_of(id)?.masks.first()?.components.first()?.shape {
        MaskShape::Object { seg, .. } => seg.clone(),
        _ => None,
    }
}

/// An Object mask on the first photo, copied and pasted onto the next two (the first of them shown): the paste's `ai`.
fn paste_a_selection(s: &mut Session) -> (crate::PhotoId, crate::PhotoId, Vec<Value>) {
    let ids = s.visible().to_vec();
    let (a, b, c) = (ids[0], ids[1], ids[2]);
    s.execute("library.select", &json!({"ids": [a.0]})).unwrap();
    s.execute("mask.add", &json!({"kind": "object", "bitmap": bitmap(32, 32, 8), "points": [[0.1, 0.5]]})).unwrap();
    s.execute("develop.copy", &json!({"groups": ["masks"]})).unwrap();
    s.execute("library.select", &json!({"ids": [b.0, c.0], "active": b.0})).unwrap();
    let work = s.execute("develop.paste", &json!({})).unwrap()["ai"].as_array().unwrap().clone();
    assert_eq!(work.len(), 2, "both photos have a selection to make again");
    assert!(first_seg(s, b).is_none() && first_seg(s, c).is_none(), "the paste left the pictures behind");
    (b, c, work)
}

/// Each photo's selection made again as a native frontend does after a paste: on that photo, joining the paste.
fn make_again(s: &mut Session, work: &[Value]) {
    for w in work {
        let part = &w["masks"][0];
        let p = json!({"photo": w["photo"], "id": part["mask"], "component": part["component"], "bitmap": bitmap(32, 32, 24), "join": true});
        s.execute("mask.setObject", &p).unwrap();
    }
}

/// The selections a paste left to be made again, made on the photo shown and on another one, are one undo step with the
/// paste: one Undo takes all of it back (not only the selections, which left them empty), one Redo brings it back (#898).
#[test]
fn a_paste_and_its_selections_made_again_are_one_undo_step() {
    let mut s = Session::with_demo();
    let (b, c, work) = paste_a_selection(&mut s);
    let steps = s.undo.len();
    make_again(&mut s, &work);
    assert!(first_seg(&s, b).is_some() && first_seg(&s, c).is_some(), "made again on both photos");
    assert_eq!(s.active(), Some(b), "the other photo was not made the active one for it");
    assert_eq!((s.undo.len(), s.undo.last().map(|e| e.label.as_str())), (steps, Some("Paste Settings")), "they joined the paste");
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(s.develop_of(b).unwrap().masks.is_empty() && s.develop_of(c).unwrap().masks.is_empty(), "one Undo takes back all of it");
    s.execute("edit.redo", &json!({})).unwrap();
    assert!(first_seg(&s, b).is_some() && first_seg(&s, c).is_some(), "one Redo brings all of it back");
    // a late answer for a part that has its selection (made already, or the paste undone and its mask back) is refused
    let part = &work[1]["masks"][0];
    let p = json!({"photo": c.0, "id": part["mask"], "component": part["component"], "bitmap": bitmap(32, 32, 4), "join": true});
    let e = s.execute("mask.setObject", &p).unwrap_err().to_string();
    assert!(e.contains("already"), "{e}");
}

/// An edit between the paste and the answers: they are a step of their own (Undo takes back only them), not folded into
/// the paste under that edit.
#[test]
fn selections_made_again_after_another_edit_are_their_own_step() {
    let mut s = Session::with_demo();
    let (b, c, work) = paste_a_selection(&mut s);
    s.execute("develop.set", &json!({"values": {"light.exposure": 0.5}})).unwrap();
    let steps = s.undo.len();
    make_again(&mut s, &work);
    assert_eq!(s.undo.len(), steps + 1, "one step for both answers, after the edit");
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(first_seg(&s, b).is_none() && first_seg(&s, c).is_none(), "Undo takes back the answers");
    assert_eq!(s.develop_of(b).unwrap().light.exposure, 0.5, "and leaves the edit");
    assert_eq!(s.develop_of(b).unwrap().masks.len(), 1, "and the paste");
}

/// A People part keeps what it selects (`people`: its parts and person) through a paste, which leaves its picture to be
/// made again, and through the selection made again, so a native frontend can ask its people models for the same (#909).
#[test]
fn a_people_part_keeps_what_it_selects_through_a_paste() {
    let mut s = Session::with_demo();
    let ids = s.visible().to_vec();
    let (a, b) = (ids[0], ids[1]);
    s.execute("library.select", &json!({"ids": [a.0]})).unwrap();
    let who = json!({"person": 1, "parts": ["hair", "", "x".repeat(65)]});
    s.execute("mask.add", &json!({"kind": "object", "bitmap": bitmap(32, 32, 8), "name": "Hair", "people": who})).unwrap();
    s.execute("develop.copy", &json!({"groups": ["masks"]})).unwrap();
    s.execute("library.select", &json!({"ids": [b.0]})).unwrap();
    let work = s.execute("develop.paste", &json!({})).unwrap()["ai"].as_array().unwrap().clone();
    let part = |s: &Session| match &s.develop_of(b).unwrap().masks[0].components[0].shape {
        MaskShape::Object { people, seg, .. } => (people.clone(), seg.is_some()),
        other => panic!("not an Object part: {other:?}"),
    };
    let hair = Some(PeopleSource { person: Some(1), parts: vec!["hair".into()] });
    assert_eq!(part(&s), (hair.clone(), false), "pasted with what it selects (empty and overlong names dropped), its picture left");
    make_again(&mut s, &work);
    assert_eq!(part(&s), (hair, true), "made again, it still says what it selects");
    let got = s.execute("develop.get", &json!({"id": b.0})).unwrap();
    assert_eq!(got["masks"][0]["components"][0]["shape"]["people"], json!({"person": 1, "parts": ["hair"]}), "as a frontend reads it");
}
