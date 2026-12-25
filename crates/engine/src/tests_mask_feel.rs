//! Masking feel (beta feedback #24): states the Masking screen left behind that did not match what
//! the render showed, and controls it was missing.

use lightcraft_develop::{MaskOp, MaskShape};
use serde_json::json;

use crate::Session;

fn masks(s: &Session) -> Vec<lightcraft_develop::Mask> {
    s.develop_of(s.active().unwrap()).unwrap().masks.clone()
}

/// The strokes of each brush part of the first mask.
fn strokes(s: &Session) -> Vec<usize> {
    masks(s)[0]
        .components
        .iter()
        .map(|c| match &c.shape {
            MaskShape::Brush { strokes } => strokes.len(),
            _ => 99,
        })
        .collect()
}

#[test]
fn deleting_the_first_part_does_not_leave_a_subtract_first() {
    let mut s = Session::with_demo();
    s.execute("mask.add", &json!({"kind": "radial"})).unwrap();
    s.execute("mask.addComponent", &json!({"kind": "linear", "op": "subtract"})).unwrap();
    s.execute("mask.component", &json!({"component": 0, "action": "delete"})).unwrap();
    let m = &masks(&s)[0];
    assert_eq!(m.components.len(), 1);
    assert_eq!(m.components[0].op, MaskOp::Add, "the first part always adds (the render reads it so)");
    // and the first part's mode cannot be set to something else
    let e = s.execute("mask.component", &json!({"component": 0, "action": "op", "op": "intersect"}));
    assert!(e.is_err(), "the first part always adds");
    assert_eq!(masks(&s)[0].components[0].op, MaskOp::Add);
}

#[test]
fn undoing_a_new_mask_leaves_none_selected() {
    let mut s = Session::with_demo();
    s.execute("mask.add", &json!({"kind": "radial"})).unwrap();
    assert!(s.active_mask.is_some());
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(masks(&s).is_empty());
    assert_eq!(s.active_mask, None, "no ghost selection");
    // redo brings the mask back, unselected
    s.execute("edit.redo", &json!({})).unwrap();
    assert_eq!(masks(&s).len(), 1);
    assert_eq!(s.active_mask, None);
}

#[test]
fn erasing_before_painting_makes_no_mask() {
    let mut s = Session::with_demo();
    s.execute("mask.select", &json!({"id": null})).unwrap();
    s.execute("mask.brushStroke", &json!({"points": [[0.4, 0.5], [0.6, 0.5]], "erase": true})).unwrap();
    assert!(masks(&s).is_empty(), "{:?}", masks(&s).iter().map(|m| &m.name).collect::<Vec<_>>());
    assert!(s.undo.is_empty(), "nothing to undo");
    // with paint on the mask, erasing is a stroke as before
    s.execute("mask.brushStroke", &json!({"points": [[0.4, 0.5], [0.6, 0.5]]})).unwrap();
    s.execute("mask.brushStroke", &json!({"points": [[0.5, 0.5]], "erase": true})).unwrap();
    assert_eq!(strokes(&s), [2]);
}

#[test]
fn a_stroke_goes_to_the_brush_part_asked_for() {
    let mut s = Session::with_demo();
    s.execute("mask.select", &json!({"id": null})).unwrap();
    s.execute("mask.brushStroke", &json!({"points": [[0.2, 0.5], [0.3, 0.5]]})).unwrap();
    s.execute("mask.addComponent", &json!({"kind": "brush", "op": "subtract"})).unwrap();
    // without `component`, the last brush part
    s.execute("mask.brushStroke", &json!({"points": [[0.4, 0.5], [0.5, 0.5]]})).unwrap();
    assert_eq!(strokes(&s), [1, 1]);
    // the first part, when asked for
    s.execute("mask.brushStroke", &json!({"points": [[0.6, 0.5], [0.7, 0.5]], "component": 0})).unwrap();
    assert_eq!(strokes(&s), [2, 1]);
    // a part that is not a brush is an error, not a stroke somewhere else
    s.execute("mask.addComponent", &json!({"kind": "linear", "op": "intersect"})).unwrap();
    assert!(s.execute("mask.brushStroke", &json!({"points": [[0.5, 0.5]], "component": 2})).is_err());
    assert!(s.execute("mask.brushStroke", &json!({"points": [[0.5, 0.5]], "component": 9})).is_err());
}

/// A painted stroke is picked on the photo and its own Feather changed (a slider's drag is one undo step); the
/// mask's other strokes keep theirs.
#[test]
fn a_painted_stroke_is_picked_and_feathered_alone() {
    let mut s = Session::with_demo();
    s.execute("mask.select", &json!({"id": null})).unwrap();
    s.execute("mask.brushStroke", &json!({"points": [[0.2, 0.5], [0.3, 0.5]], "size": 0.02, "feather": 50})).unwrap();
    s.execute("mask.brushStroke", &json!({"points": [[0.6, 0.5], [0.7, 0.5]], "size": 0.02, "feather": 50})).unwrap();
    let hit = s.execute("mask.strokeAt", &json!({"at": [0.65, 0.5]})).unwrap();
    assert_eq!((hit["component"].as_u64(), hit["stroke"].as_u64()), (Some(0), Some(1)));
    assert!(s.execute("mask.strokeAt", &json!({"at": [0.45, 0.9]})).unwrap().is_null());
    let feathers = |s: &Session| match &masks(s)[0].components[0].shape {
        MaskShape::Brush { strokes } => strokes.iter().map(|st| st.feather).collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    s.execute("develop.beginInteraction", &json!({"label": "Edit Mask"})).unwrap();
    s.execute("mask.strokeUpdate", &json!({"component": 0, "stroke": 1, "feather": 10})).unwrap();
    s.execute("mask.strokeUpdate", &json!({"component": 0, "stroke": 1, "feather": 250})).unwrap();
    s.execute("develop.endInteraction", &json!({})).unwrap();
    assert_eq!(feathers(&s), [50.0, 100.0]);
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!(feathers(&s), [50.0, 50.0]);
    // a stroke or part that isn't there is an error
    assert!(s.execute("mask.strokeUpdate", &json!({"component": 0, "stroke": 2, "feather": 10})).is_err());
    assert!(s.execute("mask.strokeUpdate", &json!({"component": 1, "stroke": 0, "feather": 10})).is_err());
}

#[test]
fn a_radial_gradient_has_a_feather_control() {
    let mut s = Session::with_demo();
    s.execute("mask.add", &json!({"kind": "radial", "feather": 50})).unwrap();
    let c = s.execute("mask.shapeControls", &json!({})).unwrap();
    let ctl = &c["components"][0]["controls"][0];
    assert_eq!((ctl["id"].as_str(), ctl["value"].as_f64()), (Some("feather"), Some(50.0)), "{c}");
    s.execute("mask.setShapeControl", &json!({"component": 0, "control": "feather", "value": 120})).unwrap();
    let MaskShape::Radial { feather, .. } = masks(&s)[0].components[0].shape.clone() else { panic!("radial") };
    assert_eq!(feather, 100.0, "clamped");
}

/// HB-1028: a radial's Roundness, made with it, set on it, dragged with it, and kept by the sidecar's settings; the outline
/// `mask.handles` gives is the shape's.
#[test]
fn a_radial_gradient_has_a_roundness() {
    let mut s = Session::with_demo();
    s.execute("mask.add", &json!({"kind": "radial", "center": [0.5, 0.5], "rx": 0.2, "ry": 0.1})).unwrap();
    let stored = |s: &Session| s.develop_of(s.active().unwrap()).unwrap().to_json()["masks"][0]["components"][0]["shape"].clone();
    assert!(stored(&s).get("roundness").is_none(), "an ellipse is stored as it always was");
    let c = s.execute("mask.shapeControls", &json!({})).unwrap();
    let ctl = &c["components"][0]["controls"][1];
    assert_eq!((ctl["id"].as_str(), ctl["value"].as_f64(), ctl["default"].as_f64()), (Some("roundness"), Some(100.0), Some(100.0)), "{c}");
    let ellipse = s.execute("mask.handles", &json!({})).unwrap();
    s.execute("mask.setShapeControl", &json!({"component": 0, "control": "roundness", "value": 0})).unwrap();
    assert_eq!(stored(&s)["roundness"], 0.0);
    let square = s.execute("mask.handles", &json!({})).unwrap();
    assert_eq!(square["grips"], ellipse["grips"], "the handles stay where they are");
    assert_ne!(square["outlines"], ellipse["outlines"]);
    // a press in its corner takes it, as one in the ellipse does
    let long: Vec<f64> = serde_json::from_value(square["long"].clone()).unwrap();
    let corner = json!({"at": [0.5 + 0.19 * long[0], 0.5 + 0.095 * long[1]], "reach": 0.001, "pins": false});
    let grab = s.execute("mask.grab", &corner).unwrap();
    assert_eq!(grab["handle"], 0, "{grab}");
    s.execute("mask.drag", &json!({"id": grab["mask"], "component": 0, "handle": 0, "from": [0.5, 0.5], "to": [0.55, 0.5], "shape": grab["shape"]}))
        .unwrap();
    assert_eq!(stored(&s)["roundness"], 0.0);
    s.execute("edit.undo", &json!({})).unwrap();
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(s.execute("mask.grab", &corner).unwrap().is_null());
    // made with one
    s.execute("mask.addComponent", &json!({"kind": "radial", "op": "add", "roundness": -3})).unwrap();
    assert!(matches!(masks(&s)[0].components[1].shape, MaskShape::Radial { roundness, .. } if roundness == 0.0));
}

/// HB-1038: a drawn part follows the photo's depth: made with it, its sliders set, its depth point picked, dragged and taken
/// along, and taken off again; on a photo with depth the mask then leaves out what lies at other depths.
#[test]
fn a_drawn_part_follows_the_photos_depth() {
    let mut s = Session::with_demo();
    let mut d = (*s.develop_of(s.active().unwrap()).unwrap()).clone();
    // near on the left, far on the right
    let v: Vec<f32> = (0..32 * 24).map(|i| if i % 32 < 16 { 0.9 } else { 0.2 }).collect();
    d.lens_blur.depth = lightcraft_develop::DepthMap::from_nearness(32, 24, &v);
    let id = s.active().unwrap();
    s.set_develop(id, d, "Estimate Depth").unwrap();

    // a plain part is stored as it always was, and says that it can
    s.execute("mask.add", &json!({"kind": "linear"})).unwrap();
    let stored = |s: &Session, m: usize, k: usize| s.develop_of(s.active().unwrap()).unwrap().to_json()["masks"][m]["components"][k].clone();
    assert!(stored(&s, 0, 0).get("depth").is_none());
    let c = s.execute("mask.shapeControls", &json!({})).unwrap()["components"][0].clone();
    assert_eq!((c["canFollowDepth"].clone(), c["depth"].is_null(), c["controls"].as_array().map(Vec::len)), (json!(true), true, Some(0)), "{c}");

    // a line made to follow depth: a strip with its four sliders
    s.execute("mask.add", &json!({"kind": "line", "center": [0.3, 0.5], "rx": 0.6, "ry": 0.1, "depth": {"wrap": 0, "shading": 0}})).unwrap();
    assert!(matches!(masks(&s)[1].components[0].shape, MaskShape::Radial { roundness, .. } if roundness == 0.0));
    let on = masks(&s)[1].components[0].depth.unwrap();
    assert_eq!((on.at, on.reach, on.wrap, on.shading), (None, 30.0, 0.0, 0.0));
    let ids = |s: &mut Session| -> Vec<String> {
        let c = s.execute("mask.shapeControls", &json!({})).unwrap();
        c["components"][0]["controls"].as_array().unwrap().iter().map(|v| v["id"].as_str().unwrap().to_string()).collect()
    };
    assert_eq!(ids(&mut s), ["feather", "roundness", "depth_reach", "depth_wrap", "depth_shading", "depth_angle"]);
    s.execute("mask.setShapeControl", &json!({"component": 0, "control": "depth_reach", "value": -4})).unwrap();
    assert_eq!(masks(&s)[1].components[0].depth.unwrap().reach, 0.0);

    // what it selects: the near half, not the far one
    s.execute("mask.setShapeControl", &json!({"component": 0, "control": "depth_reach", "value": 40})).unwrap();
    s.execute("mask.adjust", &json!({"values": {"exposure": 3}})).unwrap();
    let bright = |s: &mut Session, on: bool| -> (f64, f64) {
        let mut d = (*s.develop_of(id).unwrap()).clone();
        if !on {
            d.masks.clear();
        }
        let src = s.source_now(id, crate::SourceLevel::Preview).unwrap();
        let info = s.source_info(id);
        let img = lightcraft_pipeline::render(&src, &info, &d, &lightcraft_pipeline::RenderRequest::fit(240, 240)).image;
        let row = img.height / 2;
        let mean = |a: usize, b: usize| (a..b).map(|x| f64::from(img.data[row * img.width + x][1])).sum::<f64>() / (b - a) as f64;
        (mean(img.width / 5, img.width * 2 / 5), mean(img.width * 3 / 5, img.width * 7 / 10))
    };
    let (with, without) = (bright(&mut s, true), bright(&mut s, false));
    assert!(with.0 > without.0 + 10.0 && (with.1 - without.1).abs() < 1.5, "{with:?} {without:?}");

    // its depth point: its pin until it has one of its own, which a press takes, a drag moves and a move of the part takes along
    let points = |s: &mut Session| -> Vec<serde_json::Value> {
        let h = s.execute("mask.handles", &json!({})).unwrap();
        h["grips"].as_array().unwrap().iter().filter(|g| g["handle"] == 6).cloned().collect()
    };
    assert!(points(&mut s).is_empty());
    let r = s.execute("mask.setDepth", &json!({"at": [0.8, 0.25]})).unwrap();
    assert_eq!((r["hasDepth"].clone(), r["depth"]["reach"].clone()), (json!(true), json!(40.0)), "{r}");
    let p = points(&mut s);
    assert_eq!((p.len(), p[0]["kind"].clone(), p[0]["at"].clone()), (1, json!("depth"), json!([0.8, 0.25])), "{p:?}");
    let grab = s.execute("mask.grab", &json!({"at": [0.81, 0.25], "reach": 0.03})).unwrap();
    assert_eq!((grab["handle"].clone(), grab["at"].clone()), (json!(6), json!([0.8, 0.25])), "{grab}");
    let drag = json!({"id": grab["mask"], "component": 0, "handle": 6, "from": [0.81, 0.25], "to": [0.61, 0.35], "grip": grab["at"], "shape": grab["shape"]});
    s.execute("mask.drag", &drag).unwrap();
    let at = |s: &Session| masks(s)[1].components[0].depth.unwrap().at.unwrap();
    assert!((at(&s).x - 0.6).abs() < 1e-9 && (at(&s).y - 0.35).abs() < 1e-9, "{:?}", at(&s));
    assert!(matches!(masks(&s)[1].components[0].shape, MaskShape::Radial { center, .. } if center.x == 0.3), "the part stays");
    let whole = json!({"id": grab["mask"], "component": 0, "handle": 0, "from": [0.3, 0.5], "to": [0.4, 0.5], "shape": grab["shape"]});
    s.execute("mask.drag", &whole).unwrap();
    s.execute("mask.drag", &whole).unwrap();
    assert!((at(&s).x - 0.7).abs() < 1e-9, "once, however often the drag is told: {:?}", at(&s));
    // the photo turned: the point and the light turn with it
    let angle = masks(&s)[1].components[0].depth.unwrap().angle;
    s.execute("photo.rotateRight", &json!({})).unwrap();
    assert!((at(&s).x - 0.65).abs() < 1e-9 && (at(&s).y - 0.7).abs() < 1e-9, "{:?}", at(&s));
    assert_eq!(masks(&s)[1].components[0].depth.unwrap().angle, angle + 90.0);
    s.execute("edit.undo", &json!({})).unwrap();

    // back to the pin, off, and on again with a new part's settings
    s.execute("mask.setDepth", &json!({"at": null})).unwrap();
    assert!(points(&mut s).is_empty());
    s.execute("mask.setDepth", &json!({"on": false})).unwrap();
    assert!(stored(&s, 1, 0).get("depth").is_none());
    s.execute("mask.setDepth", &json!({})).unwrap();
    assert_eq!(masks(&s)[1].components[0].depth, Some(lightcraft_develop::DepthFollow::for_new(&masks(&s)[1].components[0].shape)));

    // what can't: a selection, a word for a number, a point that isn't one
    s.execute("mask.addComponent", &json!({"kind": "brush", "op": "add", "depth": true})).unwrap();
    assert_eq!(masks(&s)[1].components[1].depth.map(|d| d.wrap), Some(0.0), "a brush lands where it is painted");
    assert!(s.execute("mask.add", &json!({"kind": "subject", "depth": true})).is_err());
    for bad in [json!({"reach": "far"}), json!({"at": 3}), json!({"component": 9})] {
        assert!(s.execute("mask.setDepth", &bad).is_err(), "{bad}");
    }
}

#[test]
fn a_whole_mask_has_refine_shift_edge_and_feather() {
    let mut s = Session::with_demo();
    s.execute("mask.add", &json!({"kind": "radial"})).unwrap();
    let c = s.execute("mask.shapeControls", &json!({})).unwrap();
    let ids: Vec<_> = c["mask"].as_array().unwrap().iter().map(|v| v["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(ids, ["refine", "shift", "feather"], "{c}");
    // (the field older frontends read stays)
    assert_eq!(c["refine"]["id"], "refine");
    s.execute("mask.setShapeControl", &json!({"control": "shift", "value": -150})).unwrap();
    s.execute("mask.setShapeControl", &json!({"control": "feather", "value": 30})).unwrap();
    let m = masks(&s)[0].clone();
    assert_eq!((m.shift, m.feather), (-100.0, 30.0), "clamped");
    let c = s.execute("mask.shapeControls", &json!({})).unwrap();
    assert_eq!((c["mask"][1]["value"].as_f64(), c["mask"][2]["value"].as_f64()), (Some(-100.0), Some(30.0)));
    assert!(s.execute("mask.setShapeControl", &json!({"control": "grow", "value": 1})).is_err());
    // one undo step each
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!((masks(&s)[0].shift, masks(&s)[0].feather), (-100.0, 0.0));
}

#[test]
fn new_gradients_go_in_the_picture_the_photo_shows() {
    let mut s = Session::with_demo();
    let id = s.active().unwrap();
    // whole photo: where they always were
    s.execute("mask.add", &json!({"kind": "radial"})).unwrap();
    s.execute("mask.add", &json!({"kind": "linear"})).unwrap();
    let whole = masks(&s);
    let MaskShape::Radial { center, rx, ry, .. } = whole[0].components[0].shape.clone() else { panic!("radial") };
    assert!([center.x - 0.5, center.y - 0.5, rx - 0.22, ry - 0.16].iter().all(|d| d.abs() < 1e-9), "{center:?} {rx} {ry}");
    let MaskShape::Linear { start, end } = whole[1].components[0].shape.clone() else { panic!("linear") };
    assert!([start.x - 0.5, start.y - 0.25, end.x - 0.5, end.y - 0.6].iter().all(|d| d.abs() < 1e-9), "{start:?} {end:?}");
    s.execute("mask.deleteAll", &json!({})).unwrap();
    // cropped to the lower right quarter: in the middle of that, half the size
    let mut d = (*s.develop_of(id).unwrap()).clone();
    d.crop.geometry.rect = lightcraft_geom::Rect::from_center(lightcraft_geom::Point::new(0.75, 0.75), 0.5, 0.5);
    s.set_develop(id, d, "Crop").unwrap();
    s.execute("mask.add", &json!({"kind": "radial"})).unwrap();
    s.execute("mask.add", &json!({"kind": "linear"})).unwrap();
    let cropped = masks(&s);
    let MaskShape::Radial { center, rx, ry, .. } = cropped[0].components[0].shape.clone() else { panic!("radial") };
    assert!((center.x - 0.75).abs() < 1e-6 && (center.y - 0.75).abs() < 1e-6, "{center:?}");
    assert!((rx - 0.11).abs() < 1e-6 && (ry - 0.08).abs() < 1e-6, "{rx} {ry}");
    let MaskShape::Linear { start, end } = cropped[1].components[0].shape.clone() else { panic!("linear") };
    assert!((start.x - 0.75).abs() < 1e-6 && (start.y - 0.625).abs() < 1e-6, "{start:?}");
    assert!((end.x - 0.75).abs() < 1e-6 && (end.y - 0.8).abs() < 1e-6, "{end:?}");
    // a caller that places it is obeyed
    s.execute("mask.add", &json!({"kind": "radial", "center": [0.1, 0.2], "rx": 0.3})).unwrap();
    let MaskShape::Radial { center, rx, .. } = masks(&s)[2].components[0].shape.clone() else { panic!("radial") };
    assert_eq!((center.x, center.y, rx), (0.1, 0.2, 0.3));
}

#[test]
fn a_mask_can_start_inverted_for_select_background() {
    use base64::Engine as _;
    let mut s = Session::with_demo();
    // the left half selected, on an 8 × 8 coverage picture
    let cov: Vec<u8> = (0..64).map(|i| if i % 8 < 4 { 255 } else { 0 }).collect();
    let bitmap = json!({"width": 8, "height": 8, "data": base64::engine::general_purpose::STANDARD.encode(cov)});
    s.execute("mask.add", &json!({"kind": "object", "bitmap": bitmap, "invert": true})).unwrap();
    s.execute("mask.add", &json!({"kind": "object", "bitmap": bitmap})).unwrap();
    let m = masks(&s);
    assert_eq!((m[0].components[0].invert, m[1].components[0].invert), (true, false));
    let (w, h) = (40, 20);
    let frame = lightcraft_pipeline::geometry::Frame::new(w, h, &lightcraft_develop::DevelopSettings::default(), true);
    let (img, l) = (lightcraft_raster::Rgb32f::new(w, h), lightcraft_raster::Plane::new(w, h));
    let alpha = |mask: &lightcraft_develop::Mask| lightcraft_pipeline::masks::evaluate_one(mask, &frame, w, h, &img, &l, 0.0, None);
    let (back, subject) = (alpha(&m[0]), alpha(&m[1]));
    assert!(subject.get(5, 10) > 0.99 && subject.get(35, 10) < 0.01);
    assert!(back.get(5, 10) < 0.01 && back.get(35, 10) > 0.99, "the background is what the subject is not");
}

/// Painting on an inverted mask adds to what it shows and erasing takes from it (beta feedback: the brush did the
/// opposite once a mask was inverted), and a Subtract part added after the inversion takes from what it shows.
#[test]
fn brushes_on_an_inverted_mask_act_on_what_it_shows() {
    let mut s = Session::with_demo();
    s.execute("mask.select", &json!({"id": null})).unwrap();
    s.execute("mask.brushStroke", &json!({"points": [[0.2, 0.5], [0.3, 0.5]]})).unwrap();
    s.execute("mask.invert", &json!({})).unwrap();
    let m = &masks(&s)[0];
    assert!(m.inverted() && !m.invert && m.components[0].invert, "the brush part carries the inversion");
    // painting adds to what the mask shows: paint taken from the inverted part
    s.execute("mask.brushStroke", &json!({"points": [[0.6, 0.5], [0.7, 0.5]]})).unwrap();
    s.execute("mask.brushStroke", &json!({"points": [[0.6, 0.6]], "erase": true})).unwrap();
    let erased: Vec<bool> = match &masks(&s)[0].components[0].shape {
        MaskShape::Brush { strokes } => strokes.iter().map(|st| st.erase).collect(),
        other => panic!("{other:?}"),
    };
    assert_eq!(erased, [false, true, false]);
    // a Subtract part added now takes from what the mask shows
    s.execute("mask.add", &json!({"kind": "radial"})).unwrap();
    s.execute("mask.invert", &json!({})).unwrap();
    s.execute("mask.addComponent", &json!({"kind": "brush", "op": "subtract"})).unwrap();
    s.execute("mask.brushStroke", &json!({"points": [[0.5, 0.5], [0.55, 0.5]]})).unwrap();
    let m = &masks(&s)[1];
    assert!(!m.invert && m.components[0].invert);
    assert_eq!(m.components[1].op, MaskOp::Subtract);
    assert!(matches!(&m.components[1].shape, MaskShape::Brush { strokes } if strokes.len() == 1 && !strokes[0].erase && !m.components[1].invert));
    // and inverting again turns the subtraction into an addition to the inverse: the mask it was, cut
    s.execute("mask.invert", &json!({})).unwrap();
    let m = &masks(&s)[1];
    assert!(!m.inverted() && m.components[1].op == MaskOp::Add);
}
