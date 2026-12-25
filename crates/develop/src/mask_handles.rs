//! Masks on the photo: where a component's handles and pin are, what a press takes and the shape a
//! drag leaves. Shared by the egui loupe and the engine's `mask.handles` / `mask.grab` /
//! `mask.drag` (native frontends). Points are normalized image coordinates; a radial mask's radii are
//! in long-edge units, so the functions take `long`: normalized units per long-edge unit in x and y
//! ([`long_units`]).

use crate::{Mask, MaskShape};
use lightcraft_geom::Point;

/// Normalized units per long-edge unit, in x and y, for a photo `w` × `h` (as oriented).
pub fn long_units(w: f64, h: f64) -> (f64, f64) {
    let (w, h) = (if w.is_finite() { w.max(1e-9) } else { 1.0 }, if h.is_finite() { h.max(1e-9) } else { 1.0 });
    let l = w.max(h);
    (l / w, l / h)
}

/// How far the rotation grip sits outside a radial's edge (long-edge units).
const ROTATE_ARM: f64 = 0.08;

/// A radial's point at `a` (radians, in its own frame) `r` long-edge units out along `rx`/`ry`.
fn radial_at(center: Point, rx: f64, ry: f64, angle: f64, a: f64, long: (f64, f64)) -> Point {
    radial_point(center, rx * a.cos(), ry * a.sin(), angle, long)
}

/// The point (`x`, `y`) long-edge units from a radial's centre, in its own (turned) frame.
fn radial_point(center: Point, x: f64, y: f64, angle: f64, long: (f64, f64)) -> Point {
    let (s, co) = angle.to_radians().sin_cos();
    Point::new(center.x + (x * co - y * s) * long.0, center.y + (x * s + y * co) * long.1)
}

/// The handles of a selected component: a radial's edge at 0°, 90°, 180° and 270° of its own frame
/// (1–4: 1 and 3 set `rx`, 2 and 4 `ry`) and its rotation grip (5); a linear gradient's start (1) and
/// end (2). Other shapes have none.
pub fn grips(shape: &MaskShape, long: (f64, f64)) -> Vec<(u8, Point)> {
    match shape {
        MaskShape::Radial { center, rx, ry, angle, .. } => {
            let mut out: Vec<(u8, Point)> =
                (0..4u8).map(|i| (i + 1, radial_at(*center, *rx, *ry, *angle, f64::from(i) * std::f64::consts::FRAC_PI_2, long))).collect();
            out.push((5, radial_at(*center, rx + ROTATE_ARM, 0.0, *angle, 0.0, long)));
            out
        }
        MaskShape::Linear { start, end } => vec![(1, *start), (2, *end)],
        _ => Vec::new(),
    }
}

/// A radial's outline as `n` points (empty for other shapes): its ellipse, or what its Roundness makes of it. A
/// closed line through them has the straight sides too: they run between two corners' points.
pub fn outline(shape: &MaskShape, long: (f64, f64), n: usize) -> Vec<Point> {
    let MaskShape::Radial { center, rx, ry, angle, roundness, .. } = shape else { return Vec::new() };
    let full = crate::radial::unit_roundness(*roundness) >= 1.0;
    (0..n)
        .map(|i| {
            let a = i as f64 / n as f64 * std::f64::consts::TAU;
            if full {
                return radial_at(*center, *rx, *ry, *angle, a, long);
            }
            let (x, y) = crate::radial::outline_at(*roundness, a);
            radial_point(*center, rx * x, ry * y, *angle, long)
        })
        .collect()
}

/// Where a component's pin sits, for shapes that have a place on the photo.
pub fn pin(shape: &MaskShape) -> Option<Point> {
    match shape {
        MaskShape::Radial { center, .. } => Some(*center),
        MaskShape::Linear { start, end } => Some(Point::new((start.x + end.x) / 2.0, (start.y + end.y) / 2.0)),
        MaskShape::Brush { strokes } => strokes.iter().find(|s| !s.erase).and_then(|s| s.points.first()).copied(),
        // an Object at its first click, a Describe mask on what its segmentation found (issue #3049)
        MaskShape::Object { hint, seg, .. } => hint.first().copied().or_else(|| seg.as_ref().and_then(seg_center)),
        MaskShape::Prompt { seg, .. } => seg.as_ref().and_then(seg_center),
        _ => None,
    }
}

/// The middle of what a segmentation selects (the mean of its cells inside the mask), else of the
/// part of the image it covers; `None` when it is damaged.
fn seg_center(seg: &crate::SegMask) -> Option<Point> {
    let [x0, y0, x1, y1] = seg.bounds()?;
    let logits = seg.logits()?;
    let side = seg.side as usize;
    let (mut sx, mut sy, mut n) = (0.0, 0.0, 0usize);
    for (i, _) in logits.iter().enumerate().filter(|(_, l)| **l > 0.0) {
        sx += (i % side.max(1)) as f64 + 0.5;
        sy += (i / side.max(1)) as f64 + 0.5;
        n += 1;
    }
    let cells = n as f64 * side as f64;
    let (u, v) = if n == 0 || cells <= 0.0 { (0.5, 0.5) } else { (sx / cells, sy / cells) };
    Some(Point::new(x0 + u * (x1 - x0), y0 + v * (y1 - y0)))
}

/// Whether `at` is inside a radial's outline (whatever its feather or inversion).
pub fn body_contains(shape: &MaskShape, at: Point, long: (f64, f64)) -> bool {
    let MaskShape::Radial { center, rx, ry, angle, roundness, .. } = shape else { return false };
    if !rx.is_finite() || !ry.is_finite() || *rx <= 0.0 || *ry <= 0.0 {
        return false;
    }
    let dx = (at.x - center.x) / long.0;
    let dy = (at.y - center.y) / long.1;
    let (s, co) = angle.to_radians().sin_cos();
    let x = (dx * co + dy * s) / rx;
    let y = (-dx * s + dy * co) / ry;
    crate::radial::inside(*roundness, x, y)
}

/// The centre and radii (long-edge units, at least 0.01) of an upright ellipse drawn from `a`, where
/// the drag began, to the pointer `b`, as Lightroom Classic draws one: centred on `a` with a corner of
/// its bounding box at `b`. `corners` puts `a` and `b` at opposite corners instead, and `circle` makes
/// it a circle.
pub fn drawn_radial(a: Point, b: Point, long: (f64, f64), corners: bool, circle: bool) -> (Point, f64, f64) {
    let (mut dx, mut dy) = ((b.x - a.x) / long.0, (b.y - a.y) / long.1);
    if circle {
        let side = dx.abs().max(dy.abs());
        (dx, dy) = (side.copysign(dx), side.copysign(dy));
    }
    if corners {
        (Point::new(a.x + dx / 2.0 * long.0, a.y + dy / 2.0 * long.1), (dx / 2.0).abs().max(0.01), (dy / 2.0).abs().max(0.01))
    } else {
        (a, dx.abs().max(0.01), dy.abs().max(0.01))
    }
}

/// `shape` dragged from `from` to `at` by `handle` (0 = the whole component, see [`grips`]); `alt`
/// keeps a radial's proportions while resizing. Radii snap to a circle within 5 %. A radial's handle 7 draws it
/// from where the drag began ([`drawn_radial`], `alt` from corner to corner).
pub fn moved(shape: &MaskShape, handle: u8, from: Point, at: Point, long: (f64, f64), alt: bool) -> MaskShape {
    let mv = |p: Point| Point::new(p.x + at.x - from.x, p.y + at.y - from.y);
    // A handle follows the pointer by how far it moved, not to where it is: a press lands up to the reach
    // (a finger's width) off the handle's centre, and the handle must not jump that far at the first move.
    let at = match grips(shape, long).into_iter().find(|(h, _)| *h == handle && handle > 0) {
        Some((_, grip)) => Point::new(at.x + grip.x - from.x, at.y + grip.y - from.y),
        None => at,
    };
    match shape.clone() {
        MaskShape::Radial { center, rx, ry, angle, feather, invert, roundness } => {
            let dx = (at.x - center.x) / long.0;
            let dy = (at.y - center.y) / long.1;
            let (s, co) = angle.to_radians().sin_cos();
            match handle {
                1 | 3 => {
                    let new_rx = (dx * co + dy * s).abs().max(0.01);
                    let mut new_ry = if alt { ry * (new_rx / rx.max(0.01)) } else { ry };
                    if (new_rx - new_ry).abs() / new_rx.max(new_ry) < 0.05 {
                        new_ry = new_rx;
                    }
                    MaskShape::Radial { center, rx: new_rx, ry: new_ry, angle, feather, invert, roundness }
                }
                2 | 4 => {
                    let new_ry = (-dx * s + dy * co).abs().max(0.01);
                    let mut new_rx = if alt { rx * (new_ry / ry.max(0.01)) } else { rx };
                    if (new_rx - new_ry).abs() / new_rx.max(new_ry) < 0.05 {
                        new_rx = new_ry;
                    }
                    MaskShape::Radial { center, rx: new_rx, ry: new_ry, angle, feather, invert, roundness }
                }
                5 => MaskShape::Radial { center, rx, ry, angle: dy.atan2(dx).to_degrees(), feather, invert, roundness },
                7 => {
                    let (center, rx, ry) = drawn_radial(from, at, long, alt, false);
                    MaskShape::Radial { center, rx, ry, angle, feather, invert, roundness }
                }
                _ => MaskShape::Radial { center: mv(center), rx, ry, angle, feather, invert, roundness },
            }
        }
        MaskShape::Linear { start, end } => match handle {
            1 => MaskShape::Linear { start: at, end },
            2 => MaskShape::Linear { start, end: at },
            _ => MaskShape::Linear { start: mv(start), end: mv(end) },
        },
        MaskShape::Brush { mut strokes } => {
            for st in &mut strokes {
                st.points.iter_mut().for_each(|p| *p = mv(*p));
            }
            MaskShape::Brush { strokes }
        }
        // a selection moves by its pin with what it found: its clicks and the boxes its segmentations cover
        // (a segmentation of the whole picture becomes one of the unit box moved)
        MaskShape::Object { hint, exclude, seg, detail, edge, people } => MaskShape::Object {
            hint: hint.into_iter().map(mv).collect(),
            exclude: exclude.into_iter().map(mv).collect(),
            seg: seg.map(|s| moved_seg(s, &mv)),
            detail: detail.into_iter().map(|s| moved_seg(s, &mv)).collect(),
            edge,
            people,
        },
        MaskShape::Prompt { text, seg, detail, edge } => {
            MaskShape::Prompt { text, seg: seg.map(|s| moved_seg(s, &mv)), detail: detail.into_iter().map(|s| moved_seg(s, &mv)).collect(), edge }
        }
        s => s,
    }
}

/// A segmentation whose box moved as `mv` moves its corners.
fn moved_seg(mut s: crate::SegMask, mv: &impl Fn(Point) -> Point) -> crate::SegMask {
    let [x0, y0, x1, y1] = s.rect.unwrap_or([0.0, 0.0, 1.0, 1.0]);
    let (a, b) = (mv(Point::new(x0, y0)), mv(Point::new(x1, y1)));
    s.rect = Some([a.x, a.y, b.x, b.y]);
    s
}

/// Something on the photo a press can take: a mask's component and its handle (0 = the pin, or the
/// whole component).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grip {
    pub mask: u32,
    pub component: usize,
    pub handle: u8,
    pub at: Point,
}

/// Everything that can be grabbed: the selected mask's handles, and with `pins` every component's
/// pin.
pub fn all_grips(masks: &[Mask], active: Option<u32>, long: (f64, f64), pins: bool) -> Vec<Grip> {
    let mut out = Vec::new();
    for m in masks {
        for (ci, c) in m.components.iter().enumerate() {
            if Some(m.id) == active {
                out.extend(grips(&c.shape, long).into_iter().map(|(handle, at)| Grip { mask: m.id, component: ci, handle, at }));
            }
            if pins && let Some(at) = pin(&c.shape) {
                out.push(Grip { mask: m.id, component: ci, handle: 0, at });
            }
        }
    }
    out
}

/// The handle of a part's depth point ([`depth_grips`]).
pub const DEPTH_POINT: u8 = 6;

/// The depth points of the selected mask's parts that follow the depth of a point of their own ([`crate::DepthFollow::at`]);
/// a part that goes by its pin has no other.
pub fn depth_grips(masks: &[Mask], active: Option<u32>) -> Vec<Grip> {
    let parts = masks.iter().filter(|m| Some(m.id) == active).flat_map(|m| m.components.iter().enumerate().map(|(i, c)| (m.id, i, c)));
    parts
        .filter(|(_, _, c)| crate::depth_follow::can_follow(&c.shape))
        .filter_map(|(mask, component, c)| Some(Grip { mask, component, handle: DEPTH_POINT, at: c.depth?.at? }))
        .collect()
}

/// `part` with its shape dragged to `shape`: a depth point of its own goes along when the whole shape moves (`handle` 0),
/// so the part goes by the depth of the same place in it.
pub fn set_moved(part: &mut crate::MaskComponent, shape: MaskShape, handle: u8) {
    if handle == 0
        && let (Some(a), Some(b)) = (pin(&part.shape), pin(&shape))
        && let Some(at) = part.depth.as_mut().and_then(|d| d.at.as_mut())
    {
        let p = Point::new(at.x + b.x - a.x, at.y + b.y - a.y);
        if p.x.is_finite() && p.y.is_finite() {
            *at = p;
        }
    }
    part.shape = shape;
}

/// The grip within `reach` (long-edge units) of `at`: the selected mask's first, then the nearest.
pub fn grip_at(grips: &[Grip], active: Option<u32>, at: Point, reach: f64, long: (f64, f64)) -> Option<Grip> {
    let dist = |g: &Grip| ((g.at.x - at.x) / long.0).hypot((g.at.y - at.y) / long.1);
    grips
        .iter()
        .filter(|g| dist(g) < reach)
        .min_by(|a, b| (Some(a.mask) != active, dist(a)).partial_cmp(&(Some(b.mask) != active, dist(b))).unwrap_or(std::cmp::Ordering::Equal))
        .copied()
}

/// What a drag starting at `at` takes: a grip within `reach`, else the selected mask's radial under
/// it, else (anywhere on the photo) the selected mask's linear gradient.
pub fn grab(masks: &[Mask], active: Option<u32>, at: Point, reach: f64, long: (f64, f64), pins: bool) -> Option<Grip> {
    if let Some(g) = grip_at(&all_grips(masks, active, long, pins), active, at, reach, long) {
        return Some(g);
    }
    let m = masks.iter().find(|m| Some(m.id) == active)?;
    if let Some(ci) = m.components.iter().position(|c| body_contains(&c.shape, at, long)) {
        return Some(Grip { mask: m.id, component: ci, handle: 0, at });
    }
    matches!(m.components.first()?.shape, MaskShape::Linear { .. }).then_some(Grip { mask: m.id, component: 0, handle: 0, at })
}

/// The painted brush stroke of `mask` under `at`, the last painted first: (component, stroke). A stroke covers what its
/// dabs' radius (`size`, long-edge units) reaches from its line, plus `reach`. A stroke that erases is picked as one that paints.
pub fn stroke_at(mask: &Mask, at: Point, reach: f64, long: (f64, f64)) -> Option<(usize, usize)> {
    // the distance from `at` to the segment a–b, in long-edge units
    let dist = |a: &Point, b: &Point| {
        let (ax, ay, bx, by) = ((at.x - a.x) / long.0, (at.y - a.y) / long.1, (b.x - a.x) / long.0, (b.y - a.y) / long.1);
        let len = bx * bx + by * by;
        let t = if len > 0.0 { ((ax * bx + ay * by) / len).clamp(0.0, 1.0) } else { 0.0 };
        (ax - t * bx).hypot(ay - t * by)
    };
    mask.components.iter().enumerate().rev().find_map(|(ci, c)| {
        let MaskShape::Brush { strokes } = &c.shape else { return None };
        let hit = |st: &crate::BrushStroke| {
            // each point to the next, and the last to itself (a dab of one point)
            st.points.iter().zip(st.points.iter().skip(1).chain(st.points.last())).any(|(a, b)| dist(a, b) <= st.size + reach)
        };
        strokes.iter().rposition(hit).map(|k| (ci, k))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn radial() -> MaskShape {
        MaskShape::Radial { center: Point::new(0.5, 0.5), rx: 0.2, ry: 0.1, angle: 0.0, feather: 50.0, invert: false, roundness: 100.0 }
    }

    #[test]
    fn handles_resize_rotate_and_move_a_radial() {
        let long = long_units(3000.0, 2000.0);
        assert_eq!(long, (1.0, 1.5));
        let g = grips(&radial(), long);
        assert_eq!(g.len(), 5);
        // handle 1 sits on the right edge, rx out in long-edge units
        assert!((g[0].1.x - 0.7).abs() < 1e-9 && (g[0].1.y - 0.5).abs() < 1e-9);
        let wider = moved(&radial(), 1, g[0].1, Point::new(0.8, 0.5), long, false);
        assert!(matches!(wider, MaskShape::Radial { rx, ry, .. } if (rx - 0.3).abs() < 1e-9 && (ry - 0.1).abs() < 1e-9));
        let turned = moved(&radial(), 5, g[4].1, Point::new(0.5, 0.8), long, false);
        assert!(matches!(turned, MaskShape::Radial { angle, .. } if (angle - 90.0).abs() < 1e-6));
        let moved_c = moved(&radial(), 0, Point::new(0.5, 0.5), Point::new(0.6, 0.4), long, false);
        assert!(matches!(moved_c, MaskShape::Radial { center, .. } if (center.x - 0.6).abs() < 1e-9 && (center.y - 0.4).abs() < 1e-9));
        assert!(body_contains(&radial(), Point::new(0.65, 0.5), long));
        assert!(!body_contains(&radial(), Point::new(0.5, 0.7), long), "ry 0.1 long = 0.15 normalized");
    }

    /// A radial of less roundness (HB-1028): its outline is the shape drawn, its corners can be grabbed, and its handles are
    /// where the ellipse's are, on the middles of the sides. A drag keeps the roundness.
    #[test]
    fn a_square_radial_is_outlined_and_grabbed_as_one() {
        let long = long_units(3000.0, 2000.0);
        let mut square = radial();
        if let MaskShape::Radial { roundness, .. } = &mut square {
            *roundness = 0.0;
        }
        let corner = Point::new(0.69, 0.5 + 0.095 * 1.5);
        assert!(body_contains(&square, corner, long) && !body_contains(&radial(), corner, long));
        assert!(!body_contains(&square, Point::new(0.71, 0.5), long));
        assert_eq!(grips(&square, long), grips(&radial(), long));
        let line = outline(&square, long, 64);
        assert_eq!(line.len(), 64);
        for g in grips(&square, long).iter().take(4) {
            assert!(line.iter().any(|p| (p.x - g.1.x).abs() < 1e-9 && (p.y - g.1.y).abs() < 1e-9), "{g:?}");
        }
        // every point on the rectangle's border, and its corner among them
        assert!(line.iter().all(|p| ((p.x - 0.5).abs() - 0.2).abs() < 1e-9 || ((p.y - 0.5).abs() - 0.15).abs() < 1e-9));
        assert!(line.iter().any(|p| (p.x - 0.7).abs() < 1e-9 && (p.y - 0.65).abs() < 1e-9));
        for handle in 0..=5 {
            let m = moved(&square, handle, Point::new(0.5, 0.5), Point::new(0.52, 0.53), long, false);
            assert!(matches!(m, MaskShape::Radial { roundness, .. } if roundness == 0.0), "{handle}");
        }
    }

    /// A press off the handle's centre (a finger) moves the handle by the drag's length: it does not jump to the finger.
    #[test]
    fn a_handle_follows_the_drag_not_the_finger() {
        let long = (1.0, 1.0);
        // the right edge is at x 0.7; the finger came down 0.02 to its right, and went 0.05 further right
        let wider = moved(&radial(), 1, Point::new(0.72, 0.51), Point::new(0.77, 0.51), long, false);
        assert!(matches!(wider, MaskShape::Radial { rx, .. } if (rx - 0.25).abs() < 1e-9), "{wider:?}");
        let line = MaskShape::Linear { start: Point::new(0.2, 0.2), end: Point::new(0.2, 0.6) };
        let dragged = moved(&line, 2, Point::new(0.23, 0.58), Point::new(0.23, 0.78), long, false);
        assert!(matches!(dragged, MaskShape::Linear { end, .. } if (end.x - 0.2).abs() < 1e-9 && (end.y - 0.8).abs() < 1e-9), "{dragged:?}");
        // the rotation grip: the angle follows where the grip would be
        let turned = moved(&radial(), 5, Point::new(0.8, 0.52), Point::new(0.52, 0.82), long, false);
        assert!(matches!(turned, MaskShape::Radial { angle, .. } if (angle - 90.0).abs() < 1e-6), "{turned:?}");
    }

    /// A selection's pin moves the selection: its clicks and the boxes its segmentations cover.
    #[test]
    fn a_selection_moves_by_its_pin() {
        let seg = |rect| crate::SegMask { side: 1, data: "".into(), rect, grid: None };
        let object = MaskShape::Object {
            hint: vec![Point::new(0.5, 0.5)],
            exclude: vec![Point::new(0.6, 0.5)],
            seg: Some(seg(None)),
            detail: vec![seg(Some([0.4, 0.4, 0.6, 0.6]))],
            edge: 10.0,
            people: None,
        };
        let MaskShape::Object { hint, exclude, seg: Some(whole), detail, edge, .. } =
            moved(&object, 0, Point::new(0.5, 0.5), Point::new(0.6, 0.3), (1.0, 1.0), false)
        else {
            panic!("an object stays an object");
        };
        let near = |a: &[f64], b: &[f64]| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 1e-9);
        assert!(near(&[hint[0].x, hint[0].y, exclude[0].x, exclude[0].y], &[0.6, 0.3, 0.7, 0.3]));
        assert!(near(&whole.rect.unwrap_or_default(), &[0.1, -0.2, 1.1, 0.8]), "{:?}", whole.rect);
        assert!(near(&detail[0].rect.unwrap_or_default(), &[0.5, 0.2, 0.7, 0.4]));
        assert_eq!(edge, 10.0);
        let prompt = MaskShape::Prompt { text: "sky".into(), seg: Some(seg(Some([0.0, 0.0, 1.0, 0.5]))), detail: Vec::new(), edge: 0.0 };
        let MaskShape::Prompt { seg: Some(s), .. } = moved(&prompt, 0, Point::new(0.5, 0.2), Point::new(0.5, 0.3), (1.0, 1.0), false) else {
            panic!("a prompt stays a prompt");
        };
        assert!(near(&s.rect.unwrap_or_default(), &[0.0, 0.1, 1.0, 0.6]));
    }

    #[test]
    fn a_press_takes_a_handle_then_the_body_then_a_gradient() {
        let long = (1.0, 1.0);
        let mask = |id, shape| Mask {
            id,
            name: String::new(),
            visible: true,
            invert: false,
            components: vec![crate::MaskComponent { name: None, op: Default::default(), invert: false, shape, depth: None }],
            adjust: Default::default(),
            ..Default::default()
        };
        let masks = vec![mask(1, radial()), mask(2, MaskShape::Linear { start: Point::new(0.1, 0.1), end: Point::new(0.1, 0.4) })];
        let g = grab(&masks, Some(1), Point::new(0.701, 0.5), 0.02, long, true).unwrap();
        assert_eq!((g.mask, g.component, g.handle), (1, 0, 1));
        let body = grab(&masks, Some(1), Point::new(0.55, 0.52), 0.02, long, true).unwrap();
        assert_eq!((body.mask, body.handle), (1, 0));
        // another mask's pin, with pins shown
        let other = grab(&masks, Some(1), Point::new(0.1, 0.25), 0.02, long, true).unwrap();
        assert_eq!((other.mask, other.handle), (2, 0));
        assert!(grab(&masks, Some(1), Point::new(0.9, 0.9), 0.02, long, true).is_none());
        // a selected linear gradient goes with a press anywhere
        assert_eq!(grab(&masks, Some(2), Point::new(0.9, 0.9), 0.02, long, false).map(|g| g.mask), Some(2));
    }

    #[test]
    fn a_tap_picks_the_last_painted_stroke_under_it() {
        let stroke = |pts: &[(f64, f64)], erase| crate::BrushStroke {
            points: pts.iter().map(|&(x, y)| Point::new(x, y)).collect(),
            size: 0.05,
            erase,
            ..Default::default()
        };
        let brush =
            |strokes| crate::MaskComponent { name: None, op: Default::default(), invert: false, shape: MaskShape::Brush { strokes }, depth: None };
        let m = Mask {
            components: vec![
                brush(vec![stroke(&[(0.2, 0.5), (0.6, 0.5)], false), stroke(&[(0.5, 0.3), (0.5, 0.7)], false)]),
                brush(vec![stroke(&[(0.9, 0.9)], false), stroke(&[(0.2, 0.52)], true)]),
            ],
            ..Default::default()
        };
        let long = (1.0, 1.0);
        // along a stroke, within its radius
        assert_eq!(stroke_at(&m, Point::new(0.3, 0.54), 0.0, long), Some((0, 0)));
        // where two cross: the one painted last
        assert_eq!(stroke_at(&m, Point::new(0.5, 0.5), 0.0, long), Some((0, 1)));
        // a dab of one point, in a later part
        assert_eq!(stroke_at(&m, Point::new(0.92, 0.9), 0.0, long), Some((1, 0)));
        // a stroke that erases is picked too, over the paint under it
        assert_eq!(stroke_at(&m, Point::new(0.2, 0.52), 0.0, long), Some((1, 1)));
        // outside every stroke nothing, unless the finger's reach takes it
        assert_eq!(stroke_at(&m, Point::new(0.3, 0.6), 0.0, long), None);
        assert_eq!(stroke_at(&m, Point::new(0.3, 0.6), 0.06, long), Some((0, 0)));
    }
}
