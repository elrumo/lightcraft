use super::*;
use crate::masks::{evaluate_one, reads, shape_alpha};
use lightcraft_develop::{BrushStroke, DevelopSettings, Mask, MaskOp, MaskShape};
use lightcraft_geom::Orientation;

const W: usize = 240;
const H: usize = 160;

/// A ball (nearness 0.5 at its rim, 0.8 in its middle) in front of a far wall (0.1), over a `w` × `h` source.
fn ball(w: usize, h: usize) -> Plane {
    Plane::from_fn(w, h, |x, y| {
        let l = w.max(h) as f32;
        let (u, v) = ((x as f32 + 0.5 - w as f32 / 2.0) / l, (y as f32 + 0.5 - h as f32 / 2.0) / l);
        let r2 = (u * u + v * v) / (0.25 * 0.25);
        if r2 < 1.0 { 0.5 + 0.3 * (1.0 - r2).sqrt() } else { 0.1 }
    })
}

fn mattes(depth: Plane) -> Mattes {
    let mut m = Mattes::default();
    m.set_depth(depth);
    m
}

fn part(shape: MaskShape, depth: Option<DepthFollow>) -> MaskComponent {
    MaskComponent { name: None, op: MaskOp::Add, invert: false, shape, depth }
}

fn band() -> MaskShape {
    MaskShape::Radial { center: Point::new(0.5, 0.5), rx: 0.45, ry: 0.05, angle: 0.0, feather: 20.0, invert: false, roundness: 0.0 }
}

fn stroke(points: Vec<Point>, size: f64) -> BrushStroke {
    BrushStroke { points, size, feather: 60.0, ..Default::default() }
}

fn alpha_in(c: &MaskComponent, frame: &Frame, w: usize, h: usize, m: Option<&Mattes>) -> Plane {
    component_alpha(c, frame, w, h, &Rgb32f::new(w, h), &Plane::new(w, h), 0.0, m)
}

fn alpha(c: &MaskComponent, m: Option<&Mattes>) -> Plane {
    alpha_in(c, &Frame::new(W, H, &DevelopSettings::default(), true).for_mask(true), W, H, m)
}

fn at(p: &Plane, x: f64, y: f64) -> f32 {
    p.data[((y * p.height as f64) as usize).min(p.height - 1) * p.width + ((x * p.width as f64) as usize).min(p.width - 1)]
}

/// The row where column `x` of `p` is the strongest (the middle of what is within 1 % of it), away from the ball's rim.
fn crest(p: &Plane, x: f64) -> f64 {
    let col: Vec<f32> = (0..p.height).map(|y| at(p, x, (y as f64 + 0.5) / p.height as f64)).collect();
    let top = col.iter().copied().fold(0.0f32, f32::max);
    let on: Vec<usize> = (p.height / 5..p.height * 4 / 5).filter(|y| top > 0.0 && col[*y] >= 0.99 * top).collect();
    on.iter().map(|y| *y as f64 + 0.5).sum::<f64>() / on.len().max(1) as f64 / p.height as f64
}

#[test]
fn off_or_without_a_depth_it_is_the_plain_shape() {
    let img = Rgb32f::new(W, H);
    let log_l = Plane::new(W, H);
    let binding = Frame::new(W, H, &DevelopSettings::default(), true);
    let frame = binding.for_mask(true);
    let scene = mattes(ball(120, 80));
    let shapes = [
        band(),
        MaskShape::Linear { start: Point::new(0.4, 0.2), end: Point::new(0.5, 0.7) },
        MaskShape::Brush { strokes: vec![stroke(vec![Point::new(0.2, 0.3), Point::new(0.8, 0.6)], 0.07)] },
    ];
    for shape in shapes {
        let plain = shape_alpha(&shape, &frame, W, H, &img, &log_l, 0.0, Some(&scene));
        let off = DepthFollow { angle: 40.0, at: Some(Point::new(0.1, 0.1)), ..Default::default() };
        assert_eq!(alpha(&part(shape.clone(), None), Some(&scene)), plain);
        assert_eq!(alpha(&part(shape.clone(), Some(off)), Some(&scene)), plain);
        let on = DepthFollow::for_new(&shape);
        assert_eq!(alpha(&part(shape.clone(), Some(on)), None), plain, "no depth");
        assert_eq!(alpha(&part(shape.clone(), Some(on)), Some(&Mattes::default())), plain, "no depth");
        assert_ne!(alpha(&part(shape.clone(), Some(on)), Some(&scene)), plain);
        // a flat scene has nothing to bend over, end at or turn away: the brush drawn at moved places is the brush
        let flat = mattes(Plane::from_fn(60, 40, |_, _| 0.4));
        let same = alpha(&part(shape, Some(DepthFollow { wrap: 60.0, ..on })), Some(&flat));
        for (a, b) in same.data.iter().zip(&plain.data) {
            assert!((a - b).abs() < 1e-5, "{a} {b}");
        }
    }
}

#[test]
fn depth_reach_keeps_it_on_the_surface_it_was_put_on() {
    let scene = mattes(ball(240, 160));
    let d = DepthFollow { reach: 40.0, ..Default::default() };
    let a = alpha(&part(band(), Some(d)), Some(&scene));
    let plain = alpha(&part(band(), None), Some(&scene));
    assert!(at(&a, 0.5, 0.5) > 0.99, "whole where it was put");
    assert!(at(&plain, 0.16, 0.5) > 0.9 && at(&a, 0.16, 0.5) < 0.01, "not on the wall behind");
    // put on the wall instead, it leaves the ball out
    let wall = DepthFollow { at: Some(Point::new(0.05, 0.5)), ..d };
    let b = alpha(&part(band(), Some(wall)), Some(&scene));
    assert!(at(&b, 0.16, 0.5) > 0.9 && at(&b, 0.5, 0.5) < 0.01);
}

#[test]
fn follow_surface_bends_a_straight_band_towards_the_light_where_the_surface_comes_nearer() {
    let scene = mattes(ball(240, 160));
    // put on the ball's side, light from above: the middle of the ball is nearer, so the beam meets it higher
    let d = DepthFollow { at: Some(Point::new(0.30, 0.5)), wrap: 40.0, ..Default::default() };
    let a = alpha(&part(band(), Some(d)), Some(&scene));
    let depth = ball(240, 160);
    let rise = (at(&depth, 0.5, 0.5) - at(&depth, 0.30, 0.5)) as f64;
    // lean long edges per unit of nearness, over the photo's height (its short edge)
    let want = 0.5 - d.lean() * rise * 1.5;
    assert!((crest(&a, 0.5) - want).abs() < 0.04, "{} {want}", crest(&a, 0.5));
    assert!((crest(&a, 0.30) - 0.5).abs() < 0.04 && at(&a, 0.30, 0.5) > 0.99, "it stays where it was put: {}", crest(&a, 0.30));
    let side = crest(&a, 0.4);
    assert!(side < crest(&a, 0.30) && side > crest(&a, 0.5), "a curve: {side}");
    // and from below, the other way
    let below = alpha(&part(band(), Some(DepthFollow { angle: 180.0, ..d })), Some(&scene));
    assert!((crest(&below, 0.5) + crest(&a, 0.5) - 1.0).abs() < 0.03);
}

#[test]
fn shading_takes_the_side_turned_away_from_the_light() {
    let scene = mattes(ball(240, 160));
    let whole = MaskShape::Radial { center: Point::new(0.5, 0.5), rx: 0.5, ry: 0.5, angle: 0.0, feather: 0.0, invert: false, roundness: 0.0 };
    let d = DepthFollow { shading: 100.0, angle: -90.0, ..Default::default() };
    let a = alpha(&part(whole.clone(), Some(d)), Some(&scene));
    assert!(at(&a, 0.38, 0.5) > 0.99, "facing it");
    assert!(at(&a, 0.62, 0.5) < 0.45, "turned away: {}", at(&a, 0.62, 0.5));
    assert!((at(&a, 0.5, 0.5) - 1.0).abs() < 0.02 && at(&a, 0.05, 0.1) > 0.99, "facing the camera");
    let half = alpha(&part(whole, Some(DepthFollow { shading: 50.0, ..d })), Some(&scene));
    assert!((f64::from(at(&half, 0.62, 0.5)) - (1.0 - 0.5 * (1.0 - f64::from(at(&a, 0.62, 0.5))))).abs() < 1e-5);
}

/// A brush and a gradient lie over the surface in the same way: a painted straight line is bent as the band is.
#[test]
fn a_painted_line_bends_as_a_band_does() {
    let scene = mattes(ball(240, 160));
    let d = DepthFollow { at: Some(Point::new(0.30, 0.5)), wrap: 40.0, ..Default::default() };
    let line = MaskShape::Brush { strokes: vec![stroke(vec![Point::new(-0.2, 0.5), Point::new(1.2, 0.5)], 0.05)] };
    let a = alpha(&part(line, Some(d)), Some(&scene));
    let b = alpha(&part(band(), Some(d)), Some(&scene));
    for x in [0.30, 0.4, 0.5, 0.6] {
        assert!((crest(&a, x) - crest(&b, x)).abs() < 0.02, "{x}: {} {}", crest(&a, x), crest(&b, x));
    }
    // paint that lies off the photo comes in where the surface brings it
    let above = MaskShape::Brush { strokes: vec![stroke(vec![Point::new(0.3, 1.1), Point::new(0.7, 1.1)], 0.05)] };
    let up = DepthFollow { at: Some(Point::new(0.02, 0.02)), wrap: 20.0, ..d };
    let c = alpha(&part(above.clone(), Some(up)), Some(&scene));
    assert!(at(&c, 0.5, 0.72) > 0.3 || c.data.iter().any(|v| *v > 0.5));
    assert!(alpha(&part(above, None), Some(&scene)).data.iter().all(|v| *v == 0.0));
}

#[test]
fn a_preview_and_an_export_agree() {
    let scene = mattes(ball(120, 80));
    let d = DepthFollow { at: Some(Point::new(0.35, 0.5)), reach: 60.0, wrap: 30.0, shading: 60.0, angle: -60.0 };
    let line = MaskShape::Brush { strokes: vec![stroke(vec![Point::new(0.1, 0.45), Point::new(0.9, 0.55)], 0.06)] };
    for shape in [band(), line, MaskShape::Linear { start: Point::new(0.4, 0.3), end: Point::new(0.6, 0.7) }] {
        let c = part(shape, Some(d));
        let small = alpha(&c, Some(&scene));
        let frame = Frame::new(960, 640, &DevelopSettings::default(), true);
        let large = alpha_in(&c, &frame.for_mask(true), 960, 640, Some(&scene));
        let mut worst = (0.0f64, 0.0f32);
        for y in 0..H {
            for x in 0..W {
                let mean: f32 = (0..16).map(|k| large.data[(y * 4 + k / 4) * 960 + x * 4 + k % 4]).sum::<f32>() / 16.0;
                let e = (mean - small.data[y * W + x]).abs();
                worst = (worst.0 + f64::from(e), worst.1.max(e));
            }
        }
        let mean = worst.0 / (W * H) as f64;
        // (the reach's edge is the depth's own, enlarged or not: it may land a pixel apart)
        assert!(mean < 0.006, "mean {mean} worst {}", worst.1);
    }
}

/// The photo turned or flipped with its masks shows the same mask turned: the depth stays with the file, the point, the
/// shape and the way to the light turn.
#[test]
fn it_turns_with_the_photo() {
    let scene = mattes(ball(240, 160));
    let d = DepthFollow { at: Some(Point::new(0.35, 0.45)), reach: 60.0, wrap: 40.0, shading: 80.0, angle: -60.0 };
    let line = MaskShape::Brush { strokes: vec![stroke(vec![Point::new(0.2, 0.4), Point::new(0.8, 0.6)], 0.06)] };
    for shape in [band(), line, MaskShape::Linear { start: Point::new(0.4, 0.3), end: Point::new(0.6, 0.7) }] {
        let mask = Mask { components: vec![part(shape, Some(d))], on_photo: true, ..Default::default() };
        let eval = |m: &Mask, o: Orientation| {
            let s = DevelopSettings { orientation: o, ..Default::default() };
            let f = Frame::new(W, H, &s, true);
            let (w, h) = if o.swaps_axes() { (H, W) } else { (W, H) };
            evaluate_one(m, &f, w, h, &Rgb32f::new(w, h), &Plane::new(w, h), 0.0, Some(&scene))
        };
        let upright = eval(&mask, Orientation::Normal);
        for o in [
            Orientation::Rotate90,
            Orientation::Rotate180,
            Orientation::Rotate270,
            Orientation::FlipH,
            Orientation::FlipV,
            Orientation::Transpose,
            Orientation::Transverse,
        ] {
            let mut m = mask.clone();
            crate::mask_space::turn(&mut m, o);
            let (got, want) = (eval(&m, o), upright.oriented(o));
            let worst = got.data.iter().zip(&want.data).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
            assert!(worst < 2e-3, "{o:?}: {worst}");
        }
    }
}

#[test]
fn a_mask_that_follows_depth_asks_for_it_and_for_the_photo_its_edges_are_snapped_to() {
    let with = |d: Option<DepthFollow>| Mask { components: vec![part(band(), d)], ..Default::default() };
    let settings = |m: Mask| DevelopSettings { masks: vec![m], ..Default::default() };
    let on = DepthFollow::for_new(&band());
    assert!(!crate::lensblur::wants_depth(&settings(with(None))));
    assert!(!crate::lensblur::wants_depth(&settings(with(Some(DepthFollow::default())))));
    assert!(crate::lensblur::wants_depth(&settings(with(Some(on)))));
    assert!(!crate::lensblur::wants_depth(&settings(Mask { visible: false, ..with(Some(on)) })));
    assert_eq!(reads(&with(None)), (false, false));
    assert_eq!(reads(&with(Some(on))), (true, false));
    assert_eq!(reads(&with(Some(DepthFollow { reach: 100.0, ..on }))), (false, false));
}

#[test]
fn hostile_numbers_are_a_mask_and_not_a_panic() {
    let bad = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e300, -1e300, 0.0];
    let scene = mattes(Plane::from_fn(3, 2, |x, _| x as f32 / 2.0));
    for v in bad {
        for d in [
            DepthFollow { at: Some(Point::new(v, v)), reach: 20.0, wrap: 100.0, shading: 100.0, angle: v },
            DepthFollow { at: None, reach: v, wrap: v, shading: v, angle: v },
        ] {
            for shape in [
                MaskShape::Radial { center: Point::new(v, 0.5), rx: v, ry: v, angle: v, feather: v, invert: false, roundness: v },
                MaskShape::Linear { start: Point::new(0.5, 0.5), end: Point::new(v, 0.5) },
                MaskShape::Brush { strokes: vec![stroke(vec![Point::new(0.5, 0.5), Point::new(v, 0.5)], v)] },
                MaskShape::Brush { strokes: vec![stroke(vec![Point::new(0.5, 0.5), Point::new(0.6, 0.5)], 0.1)] },
            ] {
                let a = alpha(&part(shape, Some(d)), Some(&scene));
                assert_eq!(a.data.len(), W * H);
            }
        }
    }
    assert_eq!(anchor(&Plane::new(0, 0), &Frame::new(4, 4, &DevelopSettings::default(), true), Point::new(0.5, 0.5)), None);
}
