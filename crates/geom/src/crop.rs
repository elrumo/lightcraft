//! The crop model.
//!
//! The image (w × h pixels after orientation) is rotated by `angle` about its centre. The crop is an
//! axis-aligned rectangle in that rotated frame, stored *normalized* to the image size
//! (`x / w`, `y / h`), so it is independent of preview resolution. The crop must stay inside the
//! rotated image (Lightroom's "Constrain to image").
//!
//! With **Generative Expand** the crop may reach past the photo, up to [`EXPAND_MAX`] of its size
//! beyond each edge. That is the same rule on a bigger image: the photo grown by `EXPAND_MAX` on
//! every side, about the same centre ([`CropGeometry::grown`]). The `*_in` functions take an
//! `expand` flag and apply the plain rule on that image.

use serde::{Deserialize, Serialize};

use crate::{Affine, MIN_CROP_FRACTION, Point, Rect, Vec2};

/// How far Generative Expand lets a crop reach past the photo on each side, as a fraction of the
/// photo's width (left and right) and height (top and bottom): the canvas can be up to three times
/// the photo's size, enough for a landscape photo to become a 9 × 16 portrait.
pub const EXPAND_MAX: f64 = 1.0;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CropGeometry {
    /// Normalized crop rectangle in the rotated frame (0..1 when angle = 0).
    pub rect: Rect,
    /// Straighten angle in degrees, clockwise positive, −45..45.
    pub angle: f64,
}

impl Default for CropGeometry {
    fn default() -> Self {
        Self { rect: Rect::UNIT, angle: 0.0 }
    }
}

impl CropGeometry {
    pub fn is_identity(&self) -> bool {
        self.angle == 0.0 && self.rect == Rect::UNIT
    }

    /// Crop rectangle in pixels of the rotated frame for an image of `w × h`.
    pub fn rect_px(&self, w: f64, h: f64) -> Rect {
        self.rect.scale(w, h)
    }

    /// Transform from *output* (cropped) pixel coordinates to *source* (oriented image) pixel
    /// coordinates, for an output of `out_w × out_h` pixels rendered from a `w × h` source.
    pub fn output_to_source(&self, w: f64, h: f64, out_w: f64, out_h: f64) -> Affine {
        let r = self.rect_px(w, h);
        // output -> crop rect in rotated frame
        let to_rot = Affine::translate(Vec2::new(r.x0, r.y0)) * Affine::scale(r.width() / out_w, r.height() / out_h);
        // rotated frame -> source: inverse rotation about the image centre
        let c = Point::new(w / 2.0, h / 2.0);
        Affine::rotate_about(-self.angle.to_radians(), c) * to_rot
    }

    /// This crop with values no crop tool can produce taken out, for settings read from a file or an
    /// agent (issue #2555): the angle within ±45° (not finite: 0), and the rect clipped to the
    /// bounding box of the image turned by that angle, which holds every crop that stays on the
    /// photo, so a real crop is unchanged while one reaching far past the photo can no longer make
    /// a full-size output of billions of pixels. A rect with nothing left (reversed, or not finite)
    /// is the whole frame.
    pub fn bounded(&self, w: f64, h: f64) -> CropGeometry {
        let angle = if self.angle.is_finite() { self.angle.clamp(-45.0, 45.0) } else { 0.0 };
        let (sin, cos) = angle.to_radians().sin_cos();
        let (bw, bh) = (w * cos.abs() + h * sin.abs(), w * sin.abs() + h * cos.abs());
        let bbox = Rect::from_center(Point::new(w / 2.0, h / 2.0), bw, bh);
        let r = self.rect_px(w, h);
        let finite = [r.x0, r.y0, r.x1, r.y1].iter().all(|v| v.is_finite());
        let inside = r.x0 >= bbox.x0 && r.y0 >= bbox.y0 && r.x1 <= bbox.x1 && r.y1 <= bbox.y1;
        // a reversed rect (right edge left of its left edge, or bottom above top) has a negative size
        let ordered = r.x0 <= r.x1 && r.y0 <= r.y1;
        if finite && inside && ordered {
            // left exactly as stored: a round trip through pixels would change its last bits
            return CropGeometry { rect: self.rect, angle };
        }
        let rect = if finite { r.intersect(&bbox) } else { Rect::new(0.0, 0.0, 0.0, 0.0) };
        let rect = if rect.is_empty() || w <= 0.0 || h <= 0.0 { Rect::UNIT } else { rect.scale(1.0 / w, 1.0 / h) };
        CropGeometry { rect, angle }
    }

    /// Whether every crop corner lies within the rotated image.
    pub fn is_within_image(&self, w: f64, h: f64) -> bool {
        let r = self.rect_px(w, h);
        let back = Affine::rotate_about(-self.angle.to_radians(), Point::new(w / 2.0, h / 2.0));
        r.corners().iter().all(|p| {
            let q = back.apply(*p);
            q.x >= -1e-6 * w && q.y >= -1e-6 * h && q.x <= w * (1.0 + 1e-6) && q.y <= h * (1.0 + 1e-6)
        })
    }

    /// Shrink the crop (about its centre, keeping aspect) and then shift it until it fits inside the
    /// rotated image.
    pub fn constrained(&self, w: f64, h: f64) -> CropGeometry {
        if self.is_within_image(w, h) {
            return *self;
        }
        let r = self.rect_px(w, h);
        // Try moving towards the image centre first.
        let c = Point::new(w / 2.0, h / 2.0);
        let mut best = *self;
        for i in 1..=32 {
            let t = i as f64 / 32.0;
            let nc = r.center().lerp(c, t);
            let cand = CropGeometry { rect: Rect::from_center(nc, r.width(), r.height()).scale(1.0 / w, 1.0 / h), angle: self.angle };
            if cand.is_within_image(w, h) {
                return cand;
            }
            best = cand;
        }
        // Then shrink around the centre.
        let s = max_inscribed_scale(w, h, self.angle, r.width(), r.height());
        let nr = Rect::from_center(c, r.width() * s, r.height() * s);
        let _ = best;
        let out = CropGeometry { rect: nr.scale(1.0 / w, 1.0 / h), angle: self.angle };
        if [out.rect.x0, out.rect.y0, out.rect.x1, out.rect.y1].iter().all(|v| v.is_finite()) {
            return out;
        }
        // A rect too large for pixel maths (`inf * 0` above): the largest crop of its aspect that
        // fits, else of the image's own.
        let aspect = Some(self.rect.width() / self.rect.height() * (w / h)).filter(|a| a.is_finite() && *a > 0.0);
        crop_fit_angle(w, h, self.angle, aspect)
    }

    /// This crop turned to `angle_deg` on a `w × h` image: kept as it is when it still fits inside
    /// the rotated image, else shrunk about its own centre, keeping its aspect, until it fits
    /// (Lightroom's "Constrain to image"). The generic paths go through here (`develop.set` on
    /// `crop.angle`, `crop.straighten` without `from`, `crop.set {angle}`), so they all give the
    /// same crop (issue #742). The rotate handle, the Straighten slider and the Angle field send
    /// `from` and so reach [`with_angle_from`](Self::with_angle_from) directly: after their first
    /// step they measure against the crop the drag began with, not the previous step's. A crop that
    /// is the largest of its aspect at its own angle (the full photo, or one an earlier turn shrank
    /// to fit) stays the largest at the new angle, so it grows back as the angle returns towards 0°
    /// (issue #1388).
    /// Any other crop never grows: a crop dragged in from a corner still touches two edges of the
    /// photo, and turning it used to swap it for the largest crop of its aspect (issue #1794).
    pub fn with_angle(&self, angle_deg: f64, w: f64, h: f64) -> CropGeometry {
        self.with_angle_from(self.rect, self.angle, angle_deg, w, h)
    }

    /// [`with_angle`](Self::with_angle), but measured against `from` rather than the current
    /// rectangle.
    ///
    /// A rotate drag calls this on every pointer move, so by the second step `self.rect` is
    /// already the previous step's crop, which is by definition the largest of its aspect that fits
    /// and so grows back on the next step (issue #1794). Passing the rectangle the drag started
    /// from keeps every step measured against the crop the user drew. A drawn crop that is not the
    /// largest of its aspect is kept when it still fits, else shrunk about its own centre (which
    /// is not in general the largest crop of its aspect that fits); it never grows past what was
    /// drawn. A `from` that was the largest of its aspect is the fitted crop at each step, which
    /// grows past the drawn one as the angle returns towards 0°.
    ///
    /// `from_angle` is the angle `from` was drawn at. Whether `from` was the largest crop of its
    /// aspect is a property of the crop the user drew, not of where the drag has got to, so it is
    /// asked once, at that angle. Asking it at the running `self.angle` re-classified the crop
    /// mid-drag: a drag that began on the largest crop at a turned angle was declared "not the
    /// largest" on its second step and stopped growing back as the angle returned.
    pub fn with_angle_from(&self, from: Rect, from_angle: f64, angle_deg: f64, w: f64, h: f64) -> CropGeometry {
        let r = from.scale(w, h);
        // a degenerate rect has no aspect to keep: fall back to the image's own
        let aspect = Some(r.width() / r.height()).filter(|a| a.is_finite() && *a > 0.0);
        let largest = crop_fit_angle(w, h, from_angle, aspect).rect;
        let is_largest =
            [(from.x0, largest.x0), (from.y0, largest.y0), (from.x1, largest.x1), (from.y1, largest.y1)].iter().all(|(a, b)| (a - b).abs() < 1e-9);
        let cand = CropGeometry { rect: from, angle: angle_deg };
        if !is_largest && cand.is_within_image(w, h) {
            return cand;
        }
        let fitted = crop_fit_angle(w, h, angle_deg, aspect);
        if is_largest || aspect.is_none() {
            return fitted;
        }
        // shrunk in place, as long as that leaves a crop the drag model would allow
        let min_side = MIN_CROP_FRACTION * w.min(h);
        if let Some(s) = cand.fit_scale_about_centre(w, h).filter(|s| r.width().min(r.height()) * s >= min_side) {
            return CropGeometry { rect: Rect::from_center(r.center(), r.width() * s, r.height() * s).scale(1.0 / w, 1.0 / h), angle: angle_deg };
        }
        // its centre is off the turned photo (a sliver in a corner): centred, at its own size at most
        let f = fitted.rect_px(w, h);
        let Some(s) = Some(r.width() / f.width()).filter(|s| s.is_finite() && *s < 1.0) else {
            return fitted;
        };
        CropGeometry { rect: Rect::from_center(f.center(), f.width() * s, f.height() * s).scale(1.0 / w, 1.0 / h), angle: angle_deg }
    }

    /// The largest scale, at most 1, at which this crop shrunk about its own centre lies inside the
    /// rotated image; `None` when its centre is outside it.
    fn fit_scale_about_centre(&self, w: f64, h: f64) -> Option<f64> {
        let r = self.rect_px(w, h);
        let back = Affine::rotate_about(-self.angle.to_radians(), Point::new(w / 2.0, h / 2.0));
        let c = back.apply(r.center());
        if !(0.0..=w).contains(&c.x) || !(0.0..=h).contains(&c.y) {
            return None;
        }
        // each corner, in the image frame, is c + s·d: keep both coordinates in 0..w and 0..h
        let mut s: f64 = 1.0;
        for corner in r.corners() {
            let d = back.apply(corner) - c;
            for (q, dq, max) in [(c.x, d.x, w), (c.y, d.y, h)] {
                if dq > 0.0 {
                    s = s.min((max - q) / dq);
                } else if dq < 0.0 {
                    s = s.min(q / -dq);
                }
            }
        }
        Some(s).filter(|s| s.is_finite() && *s > 0.0)
    }

    /// This crop normalized to the photo grown by `e` of its size on every side (the same pixels:
    /// `(v + e) / (1 + 2e)`; the centre and the angle stay).
    pub fn grown(&self, e: f64) -> CropGeometry {
        let k = 1.0 + 2.0 * e;
        let f = |v: f64| (v + e) / k;
        let r = self.rect;
        CropGeometry { rect: Rect { x0: f(r.x0), y0: f(r.y0), x1: f(r.x1), y1: f(r.y1) }, angle: self.angle }
    }

    /// Inverse of [`CropGeometry::grown`].
    pub fn shrunk(&self, e: f64) -> CropGeometry {
        let k = 1.0 + 2.0 * e;
        let f = |v: f64| v * k - e;
        let r = self.rect;
        CropGeometry { rect: Rect { x0: f(r.x0), y0: f(r.y0), x1: f(r.x1), y1: f(r.y1) }, angle: self.angle }
    }

    /// [`CropGeometry::is_within_image`], or with `expand` within the photo grown by [`EXPAND_MAX`].
    pub fn is_within(&self, w: f64, h: f64, expand: bool) -> bool {
        if !expand {
            return self.is_within_image(w, h);
        }
        let k = 1.0 + 2.0 * EXPAND_MAX;
        self.grown(EXPAND_MAX).is_within_image(w * k, h * k)
    }

    /// [`CropGeometry::constrained`] to the photo, or with `expand` to the photo grown by
    /// [`EXPAND_MAX`].
    pub fn constrained_in(&self, w: f64, h: f64, expand: bool) -> CropGeometry {
        if !expand {
            return self.constrained(w, h);
        }
        // (a crop that fits stays exactly as it is: the round trip through the grown frame isn't exact)
        if self.is_within(w, h, true) {
            return *self;
        }
        let k = 1.0 + 2.0 * EXPAND_MAX;
        self.grown(EXPAND_MAX).constrained(w * k, h * k).shrunk(EXPAND_MAX)
    }

    /// [`CropGeometry::with_angle`], or with `expand`: the crop turned as it is (the corners it
    /// uncovers are for the fill), only kept within the grown photo.
    pub fn with_angle_in(&self, angle_deg: f64, w: f64, h: f64, expand: bool) -> CropGeometry {
        if !expand {
            return self.with_angle(angle_deg, w, h);
        }
        CropGeometry { rect: self.rect, angle: angle_deg }.constrained_in(w, h, true)
    }

    /// This crop zoomed `by` about its own centre, as a pinch on Lightroom's crop does (`by` > 1
    /// zooms in: the crop shrinks): its shape kept, no smaller than a drag allows, and when it would
    /// reach past the photo (or with `expand`, past the grown photo), pulled in and shrunk as
    /// [`CropGeometry::constrained_in`] does. A `by` that is not a positive number changes nothing.
    pub fn zoomed_in(&self, by: f64, w: f64, h: f64, expand: bool) -> CropGeometry {
        let r = self.rect_px(w, h);
        let short = r.width().min(r.height());
        if !(by.is_finite() && by > 0.0 && short > 0.0) {
            return *self;
        }
        // (a crop already below the smallest is not grown by zooming in)
        let min_side = MIN_CROP_FRACTION * w.min(h);
        let s = (1.0 / by).max((min_side / short).min(1.0));
        let zoomed = CropGeometry { rect: Rect::from_center(r.center(), r.width() * s, r.height() * s).scale(1.0 / w, 1.0 / h), angle: self.angle };
        if !zoomed.rect.x0.is_finite() || !zoomed.rect.y1.is_finite() {
            return *self;
        }
        if zoomed.is_within(w, h, expand) { zoomed } else { zoomed.constrained_in(w, h, expand) }
    }

    /// Whether some of the crop lies outside the photo (there is area for Generative Expand to
    /// fill).
    pub fn reaches_past(&self, w: f64, h: f64) -> bool {
        !self.is_within_image(w, h)
    }
}

/// The smallest crop of `aspect` (width / height in pixels; the photo's own if `None`) at
/// `angle_deg` that holds the whole `w × h` photo, centred, kept within the photo grown by
/// [`EXPAND_MAX`]: what choosing an aspect ratio gives with Generative Expand on (a landscape photo
/// asked for 1 × 1 gains a strip above and below).
pub fn crop_cover_angle(w: f64, h: f64, angle_deg: f64, aspect: Option<f64>) -> CropGeometry {
    let a = aspect.filter(|a| a.is_finite() && *a > 0.0).unwrap_or(w / h);
    // the photo's corners in the straightened frame
    let c = Point::new(w / 2.0, h / 2.0);
    let turn = Affine::rotate_about(angle_deg.to_radians(), c);
    let pts = Rect::new(0.0, 0.0, w, h).corners().map(|p| turn.apply(p));
    let (mut hw, mut hh) = (0.0f64, 0.0f64);
    for p in pts {
        hw = hw.max((p.x - c.x).abs());
        hh = hh.max((p.y - c.y).abs());
    }
    // grow the short side to the aspect
    if hw / hh.max(1e-9) < a {
        hw = hh * a;
    } else {
        hh = hw / a;
    }
    let r = Rect::from_center(c, 2.0 * hw, 2.0 * hh);
    CropGeometry { rect: r.scale(1.0 / w, 1.0 / h), angle: angle_deg }.constrained_in(w, h, true)
}

/// Largest scale `s` such that a centred `cw·s × ch·s` rectangle fits inside a `w × h` image rotated
/// by `angle_deg` about its centre.
pub fn max_inscribed_scale(w: f64, h: f64, angle_deg: f64, cw: f64, ch: f64) -> f64 {
    let a = angle_deg.to_radians().abs();
    let (s, c) = a.sin_cos();
    // Half extents of the crop must satisfy, in the image frame (rotated back):
    // |x| c + |y| s <= w/2 and |x| s + |y| c <= h/2 for the crop corner (x, y) = (cw/2, ch/2)·scale.
    let (hx, hy) = (cw / 2.0, ch / 2.0);
    let s1 = (w / 2.0) / (hx * c + hy * s);
    let s2 = (h / 2.0) / (hx * s + hy * c);
    s1.min(s2)
}

/// The biggest crop of the image's own aspect (or `aspect` if given) that fits at `angle_deg`.
pub fn crop_fit_angle(w: f64, h: f64, angle_deg: f64, aspect: Option<f64>) -> CropGeometry {
    let a = aspect.unwrap_or(w / h);
    let base = Rect::new(0.0, 0.0, w, h).fit_aspect(a);
    let s = max_inscribed_scale(w, h, angle_deg, base.width(), base.height()).min(1.0);
    let r = Rect::from_center(Point::new(w / 2.0, h / 2.0), base.width() * s, base.height() * s);
    CropGeometry { rect: r.scale(1.0 / w, 1.0 / h), angle: angle_deg }
}

/// The smallest crop `crop_around` makes, as a fraction of the largest crop that fits: a small subject is not cropped
/// down to a speck.
pub const AUTO_CROP_MIN_SCALE: f64 = 0.5;

/// A crop that frames `regions`: boxes on the `w × h` photo (normalized `[x0, y0, x1, y1]`, y down: what a detector
/// found, subjects and faces), at `angle_deg`, with the proportions `aspect` (width / height in pixels; the photo's own
/// if `None`). Their bounding box with `margin` of its size added on each side, grown to the aspect about its centre,
/// between [`AUTO_CROP_MIN_SCALE`] and the whole of the largest crop that fits at that angle, then moved (or, at an
/// angle, shrunk) until it lies inside the rotated photo. `None` when no region is usable, or when the result is hardly
/// tighter than the largest crop: the photo is framed as well as it can be.
pub fn crop_around(w: f64, h: f64, angle_deg: f64, aspect: Option<f64>, regions: &[Rect], margin: f64) -> Option<CropGeometry> {
    if !(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0) {
        return None;
    }
    let a = aspect.filter(|a| a.is_finite() && *a > 0.0).unwrap_or(w / h);
    let angle = if angle_deg.is_finite() { angle_deg.clamp(-45.0, 45.0) } else { 0.0 };
    let margin = if margin.is_finite() { margin.clamp(0.0, 1.0) } else { 0.0 };
    let turn = Affine::rotate_about(angle.to_radians(), Point::new(w / 2.0, h / 2.0));
    // the regions in the straightened frame, in pixels
    let mut span: Option<Rect> = None;
    for r in regions {
        let px = r.scale(w, h);
        if ![px.x0, px.y0, px.x1, px.y1].iter().all(|v| v.is_finite()) || px.width() <= 0.0 || px.height() <= 0.0 {
            continue;
        }
        for q in px.corners().map(|p| turn.apply(p)) {
            span = Some(match span {
                None => Rect::new(q.x, q.y, q.x, q.y),
                Some(s) => Rect::new(s.x0.min(q.x), s.y0.min(q.y), s.x1.max(q.x), s.y1.max(q.y)),
            });
        }
    }
    let span = span?;
    let largest = crop_fit_angle(w, h, angle, Some(a)).rect.scale(w, h);
    // the room around them, then the aspect: the short side grows
    let (mut cw, mut ch) = (span.width() * (1.0 + 2.0 * margin), span.height() * (1.0 + 2.0 * margin));
    if cw / ch.max(1e-9) < a {
        cw = ch * a;
    } else {
        ch = cw / a;
    }
    // (`largest` has the aspect, so one scale takes both sides)
    let scale = (cw / largest.width()).max(ch / largest.height()).clamp(AUTO_CROP_MIN_SCALE, 1.0);
    if scale > 0.97 {
        return None;
    }
    let (hw, hh) = (largest.width() * scale / 2.0, largest.height() * scale / 2.0);
    let centre = slide_inside(span.center(), hw, hh, angle, w, h);
    let frame = Rect::from_center(centre, 2.0 * hw, 2.0 * hh);
    Some(CropGeometry { rect: frame.scale(1.0 / w, 1.0 / h), angle }.constrained(w, h))
}

/// The centre `c` (in the straightened frame) of a `2·hw × 2·hh` crop, moved the shortest way that brings its corners
/// back inside the `w × h` photo rotated by `angle_deg`: flush against the edge it reached past, not pulled towards the
/// middle. Each corner's overshoot is turned back by the angle and taken in turn; a few rounds settle it.
fn slide_inside(mut c: Point, hw: f64, hh: f64, angle_deg: f64, w: f64, h: f64) -> Point {
    let back = Affine::rotate_about(-angle_deg.to_radians(), Point::new(w / 2.0, h / 2.0));
    let turn = Affine::rotate_about(angle_deg.to_radians(), Point::new(0.0, 0.0));
    let over = |v: f64, max: f64| {
        if v < 0.0 {
            -v
        } else if v > max {
            max - v
        } else {
            0.0
        }
    };
    for _ in 0..16 {
        let mut moved = false;
        for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            let q = back.apply(Point::new(c.x + sx * hw, c.y + sy * hh));
            let (dx, dy) = (over(q.x, w), over(q.y, h));
            if dx != 0.0 || dy != 0.0 {
                let d = turn.apply(Point::new(dx, dy));
                c = Point::new(c.x + d.x, c.y + d.y);
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }
    c
}

/// The straighten angle (degrees, as `CropGeometry::angle` takes it) that makes a line drawn on the
/// photo, from one end to the other `(dx, dy)` apart (y down), level, or plumb when it is closer to
/// vertical. `None` for a line of no length.
pub fn straighten_for_line(dx: f64, dy: f64) -> Option<f64> {
    if !(dx.is_finite() && dy.is_finite()) || dx.hypot(dy) < 1e-9 {
        return None;
    }
    // fold to the nearest axis: within ±45° of level or of plumb
    let deg = dy.atan2(dx).to_degrees();
    let folded = deg - 90.0 * (deg / 90.0).round();
    Some((-folded * 100.0).round() / 100.0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_drawn_line_straightens_to_the_nearest_axis() {
        let a = super::straighten_for_line(100.0, 10.0).unwrap();
        assert!((a + 5.71).abs() < 0.01, "{a}");
        // closer to vertical: made plumb
        let b = super::straighten_for_line(10.0, 100.0).unwrap();
        assert!((b - 5.71).abs() < 0.01, "{b}");
        // drawn right to left is the same line
        assert_eq!(super::straighten_for_line(-100.0, -10.0), Some(a));
        assert_eq!(super::straighten_for_line(0.0, 0.0), None);
        assert_eq!(super::straighten_for_line(f64::NAN, 1.0), None);
    }

    use super::*;

    /// Issue #2555: `bounded` leaves every crop that stays on the photo exactly as it was, and
    /// clips one reaching far past it to the turned photo's bounding box.
    #[test]
    fn bounded_keeps_real_crops_and_clips_the_rest() {
        for (w, h) in [(6000.0, 4000.0), (4000.0, 6000.0), (9000.0, 1000.0)] {
            for angle in [-45.0, -12.5, 0.0, 0.1, 7.0, 45.0] {
                for aspect in [None, Some(1.0), Some(3.0), Some(0.25)] {
                    let real = crop_fit_angle(w, h, angle, aspect);
                    assert_eq!(real.bounded(w, h), real, "{w}x{h} {angle} {aspect:?}");
                }
            }
            assert_eq!(CropGeometry::default().bounded(w, h), CropGeometry::default());
        }
        let (w, h) = (6000.0, 4000.0);
        let wild = CropGeometry { rect: Rect::new(0.0, 0.0, 1000.0, 1000.0), angle: 5.0 };
        let b = wild.bounded(w, h).rect_px(w, h);
        assert!(b.width() <= w * 1.5 && b.height() <= h * 1.5, "{b:?}");
        // angle beyond the tools' range, or not a number; a rect that is not a number
        assert_eq!(CropGeometry { rect: Rect::UNIT, angle: 400.0 }.bounded(w, h).angle, 45.0);
        assert_eq!(CropGeometry { rect: Rect::UNIT, angle: f64::NAN }.bounded(w, h).angle, 0.0);
        let nan = CropGeometry { rect: Rect::new(f64::NAN, 0.0, 1.0, 1.0), angle: 3.0 }.bounded(w, h);
        assert_eq!(nan.rect, Rect::UNIT);
        // a crop entirely off the turned photo has nothing left: the whole frame
        let off = CropGeometry { rect: Rect::new(50.0, 50.0, 60.0, 60.0), angle: 10.0 }.bounded(w, h);
        assert_eq!(off.rect, Rect::UNIT);
        // a reversed rect inside the photo is the whole frame, never a negative size
        let reversed = CropGeometry { rect: Rect::new(0.8, 0.2, 0.2, 0.8), angle: 0.0 }.bounded(w, h);
        assert_eq!(reversed.rect, Rect::UNIT);
        let flipped = CropGeometry { rect: Rect::new(0.2, 0.8, 0.8, 0.2), angle: 3.0 }.bounded(w, h);
        assert_eq!(flipped.rect, Rect::UNIT);
        // a zero-size crop is left as it was
        let line = CropGeometry { rect: Rect::new(0.5, 0.2, 0.5, 0.8), angle: 0.0 };
        assert_eq!(line.bounded(w, h), line);
    }

    #[test]
    fn grown_and_shrunk_are_inverse_and_keep_the_centre() {
        let c = CropGeometry { rect: Rect::new(-0.2, 0.1, 0.9, 1.3), angle: 7.0 };
        let g = c.grown(EXPAND_MAX);
        let back = g.shrunk(EXPAND_MAX);
        for (a, b) in [(c.rect.x0, back.rect.x0), (c.rect.y0, back.rect.y0), (c.rect.x1, back.rect.x1), (c.rect.y1, back.rect.y1)] {
            assert!((a - b).abs() < 1e-12);
        }
        assert!((CropGeometry::default().grown(0.5).rect.center().x - 0.5).abs() < 1e-12);
        assert_eq!(g.angle, 7.0);
    }

    #[test]
    fn expand_widens_the_bounds() {
        let past = CropGeometry { rect: Rect::new(-0.3, 0.0, 1.0, 1.0), angle: 0.0 };
        assert!(!past.is_within(600.0, 400.0, false) && past.reaches_past(600.0, 400.0));
        assert!(past.is_within(600.0, 400.0, true));
        let too_far = CropGeometry { rect: Rect::new(-1.5, 0.0, 1.0, 1.0), angle: 0.0 };
        assert!(!too_far.is_within(600.0, 400.0, true));
        let k = too_far.constrained_in(600.0, 400.0, true);
        assert!(k.is_within(600.0, 400.0, true) && k.rect.x0 >= -EXPAND_MAX - 1e-6, "{k:?}");
        // without expand the same crop is pulled back inside the photo
        assert!(past.constrained_in(600.0, 400.0, false).is_within_image(600.0, 400.0));
        // turning keeps the crop (its corners are for the fill), unlike the plain rule
        let full = CropGeometry::default();
        let turned = full.with_angle_in(10.0, 600.0, 400.0, true);
        assert_eq!(turned.rect, full.rect);
        assert!(turned.reaches_past(600.0, 400.0));
        assert!(full.with_angle_in(10.0, 600.0, 400.0, false).is_within_image(600.0, 400.0));
    }

    #[test]
    fn a_cover_crop_holds_the_photo_at_its_aspect() {
        // a 3 × 2 photo asked for 1 × 1: a strip above and below
        let c = crop_cover_angle(600.0, 400.0, 0.0, Some(1.0));
        let r = c.rect_px(600.0, 400.0);
        assert!((r.width() - 600.0).abs() < 1e-6 && (r.height() - 600.0).abs() < 1e-6, "{r:?}");
        assert!((r.y0 + 100.0).abs() < 1e-6);
        // 9 × 16 from 3 × 2 stays within the grown photo
        let tall = crop_cover_angle(600.0, 400.0, 0.0, Some(9.0 / 16.0));
        assert!(tall.is_within(600.0, 400.0, true));
        let tr = tall.rect_px(600.0, 400.0);
        assert!((tr.width() / tr.height() - 9.0 / 16.0).abs() < 1e-6);
        // turned, it still covers every corner of the photo
        let t = crop_cover_angle(600.0, 400.0, 12.0, None);
        let back = Affine::rotate_about(12.0f64.to_radians(), Point::new(300.0, 200.0));
        let r = t.rect_px(600.0, 400.0);
        for p in Rect::new(0.0, 0.0, 600.0, 400.0).corners() {
            let q = back.apply(p);
            assert!(q.x >= r.x0 - 1e-6 && q.x <= r.x1 + 1e-6 && q.y >= r.y0 - 1e-6 && q.y <= r.y1 + 1e-6, "{q:?} outside {r:?}");
        }
        // hostile aspect: the photo's own
        let own = crop_cover_angle(600.0, 400.0, 0.0, Some(f64::NAN));
        assert!((own.rect.width() - 1.0).abs() < 1e-9 && (own.rect.height() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn zooming_scales_the_crop_about_its_centre_within_the_photo() {
        let (w, h) = (600.0, 400.0);
        let c = CropGeometry { rect: Rect::new(0.2, 0.2, 0.6, 0.8), angle: 5.0 };
        let aspect = c.rect_px(w, h).aspect();
        // in: half the size, same centre and shape
        let z = c.zoomed_in(2.0, w, h, false);
        assert!((z.rect.width() - 0.2).abs() < 1e-9 && (z.rect.height() - 0.3).abs() < 1e-9, "{z:?}");
        assert!((z.rect.center().x - 0.4).abs() < 1e-9 && (z.rect.center().y - 0.5).abs() < 1e-9);
        assert_eq!(z.angle, 5.0);
        // out, far: no bigger than fits, its shape kept
        let out = c.zoomed_in(0.1, w, h, false);
        assert!(out.is_within_image(w, h), "{out:?}");
        assert!((out.rect_px(w, h).aspect() - aspect).abs() < 1e-6);
        assert!(out.rect.width() > c.rect.width());
        // in, far: stops at the smallest crop a drag allows
        let tiny = c.zoomed_in(1e6, w, h, false);
        assert!(tiny.rect_px(w, h).width().min(tiny.rect_px(w, h).height()) >= MIN_CROP_FRACTION * h - 1e-6, "{tiny:?}");
        // hostile factors change nothing
        for by in [0.0, -2.0, f64::NAN, f64::INFINITY] {
            assert_eq!(c.zoomed_in(by, w, h, false), c, "{by}");
        }
        // with Expand the crop may grow past the photo
        assert!(CropGeometry::default().zoomed_in(0.8, w, h, true).reaches_past(w, h));
    }

    #[test]
    fn identity_maps_pixels() {
        let c = CropGeometry::default();
        let t = c.output_to_source(400.0, 300.0, 400.0, 300.0);
        let p = t.apply(Point::new(10.0, 20.0));
        assert!((p.x - 10.0).abs() < 1e-9 && (p.y - 20.0).abs() < 1e-9);
    }

    #[test]
    fn rotated_fit_is_inside() {
        for ang in [-45.0, -10.0, 0.0, 3.5, 30.0, 45.0] {
            let c = crop_fit_angle(600.0, 400.0, ang, None);
            assert!(c.is_within_image(600.0, 400.0), "{ang}");
            // and maximal: 1% bigger does not fit (except angle 0 where it equals the image)
            let big = CropGeometry { rect: Rect::from_center(c.rect.center(), c.rect.width() * 1.01, c.rect.height() * 1.01), angle: ang };
            assert!(!big.is_within_image(600.0, 400.0), "{ang}");
        }
    }

    #[test]
    fn constrain_pulls_crop_inside() {
        let c = CropGeometry { rect: Rect::new(0.5, 0.5, 1.4, 1.2), angle: 12.0 };
        let k = c.constrained(300.0, 200.0);
        assert!(k.is_within_image(300.0, 200.0));
    }

    #[test]
    fn with_angle_keeps_a_crop_that_still_fits() {
        // a small centred crop fits at a few degrees: the angle changes, the rect does not
        let c = CropGeometry { rect: Rect::new(0.3, 0.3, 0.7, 0.7), angle: 0.0 };
        for ang in [-3.0, 0.5, 2.0, 5.0] {
            let t = c.with_angle(ang, 600.0, 400.0);
            assert_eq!(t.rect, c.rect, "{ang}°");
            assert_eq!(t.angle, ang);
        }
    }

    #[test]
    fn with_angle_shrinks_a_crop_that_no_longer_fits_keeping_its_aspect() {
        for (rect, ang) in [(Rect::UNIT, 15.0), (Rect::new(0.0, 0.1, 0.8, 0.9), -20.0), (Rect::new(0.2, 0.0, 0.8, 1.0), 45.0)] {
            let c = CropGeometry { rect, angle: 0.0 };
            let t = c.with_angle(ang, 600.0, 400.0);
            assert!(t.is_within_image(600.0, 400.0), "{rect:?} at {ang}°");
            let (a, b) = (c.rect_px(600.0, 400.0), t.rect_px(600.0, 400.0));
            assert!((a.aspect() - b.aspect()).abs() < 1e-9, "aspect kept: {} vs {}", a.aspect(), b.aspect());
            assert_eq!(t.angle, ang);
        }
    }

    #[test]
    fn with_angle_grows_a_fitted_crop_back_as_the_angle_returns() {
        // issue #1388: the crop a turn shrank to fit is the largest of its aspect; turning back
        // gives the largest at the new angle, not the shrunk one again
        for aspect in [None, Some(1.0), Some(16.0 / 9.0)] {
            let mut c = crop_fit_angle(600.0, 400.0, 0.0, aspect);
            for ang in [10.0, 25.0, -25.0, 7.0, 0.0] {
                c = c.with_angle(ang, 600.0, 400.0);
                let want = crop_fit_angle(600.0, 400.0, ang, aspect);
                assert!(
                    (c.rect.width() - want.rect.width()).abs() < 1e-9 && (c.rect.height() - want.rect.height()).abs() < 1e-9,
                    "{aspect:?} at {ang}°: {c:?} vs {want:?}"
                );
            }
        }
    }

    #[test]
    fn with_angle_from_keeps_the_drawn_crop_across_a_round_trip() {
        // issue #1794: a rotate drag re-enters with_angle on every pointer move, so each step must
        // be measured against the crop the drag started from. Measuring against the previous step's
        // shrunken crop made it "the largest of its aspect", and the next step grew it back — so a
        // centred 0.1..0.9 crop came home as the whole photo.
        let (w, h) = (1000.0_f64, 667.0_f64);
        let drawn = Rect::new(0.1, 0.1, 0.9, 0.9);
        let width_of = |r: Rect| r.scale(w, h).width();
        let mut c = CropGeometry { rect: drawn, angle: 0.0 };
        for ang in [10.0, 20.0, 25.0, 30.0, 20.0, 10.0, 5.0, 0.0] {
            c = c.with_angle_from(drawn, 0.0, ang, w, h);
            assert!(c.is_within_image(w, h), "{ang}°: {c:?}");
        }
        let end = width_of(c.rect);
        assert!((end - width_of(drawn)).abs() < 1e-6, "the drawn crop must come home whole: {} -> {end}", width_of(drawn));
        // and the path is symmetric: reaching 10° directly or by way of 30° gives the same crop,
        // because every step is measured against the same drawn rect
        let mut direct = CropGeometry { rect: drawn, angle: 0.0 };
        direct = direct.with_angle_from(drawn, 0.0, 10.0, w, h);
        let mut via = CropGeometry { rect: drawn, angle: 0.0 };
        for ang in [30.0, 20.0] {
            via = via.with_angle_from(drawn, 0.0, ang, w, h);
        }
        via = via.with_angle_from(drawn, 0.0, 10.0, w, h);
        assert!((direct.rect.width() - via.rect.width()).abs() < 1e-9, "{direct:?} vs {via:?}");
    }

    #[test]
    fn with_angle_from_still_grows_a_fitted_crop_back() {
        // issue #1388 still holds when the drag passes its starting crop: a crop that was the
        // largest of its aspect when the drag began is still the largest after it
        let (w, h) = (600.0_f64, 400.0_f64);
        for aspect in [None, Some(1.0)] {
            let start = crop_fit_angle(w, h, 0.0, aspect).rect;
            let mut c = CropGeometry { rect: start, angle: 0.0 };
            for ang in [10.0, 25.0, -25.0, 0.0] {
                c = c.with_angle_from(start, 0.0, ang, w, h);
                let want = crop_fit_angle(w, h, ang, aspect).rect;
                assert!((c.rect.width() - want.width()).abs() < 1e-9, "{aspect:?} at {ang}°: {c:?} vs {want:?}");
            }
        }
    }

    #[test]
    fn with_angle_from_grows_a_crop_back_when_the_drag_starts_turned() {
        // the crop the drag began on is the largest of its aspect, but the drag starts at 30°, not
        // at 0°: the classification belongs to the crop the user drew, so it is asked once, at the
        // angle that crop was drawn at. Re-deriving it against the angle each step happens to be at
        // (issue #1388's test above asks at 0°, where the two agree) calls the crop "not the
        // largest" from the second step, and it stays shrunk when the angle comes home
        // (PR #1876 review: 413.017532, 371.281292, 371.281292 where the answer is 413, 481, 600)
        let (w, h) = (600.0_f64, 400.0_f64);
        for aspect in [None, Some(1.0)] {
            let start = crop_fit_angle(w, h, 30.0, aspect).rect;
            let mut c = CropGeometry { rect: start, angle: 30.0 };
            for ang in [20.0, 10.0, 0.0] {
                c = c.with_angle_from(start, 30.0, ang, w, h);
                let want = crop_fit_angle(w, h, ang, aspect).rect;
                // the whole rect, not just its width: a larger crop with a moved centre is not the fit
                let moved =
                    (c.rect.x0 - want.x0).abs().max((c.rect.y0 - want.y0).abs()).max((c.rect.x1 - want.x1).abs()).max((c.rect.y1 - want.y1).abs());
                assert!(moved < 1e-9, "{aspect:?} at {ang}°: {:?} vs {want:?}", c.rect);
                assert!(c.is_within_image(w, h), "{aspect:?} at {ang}°: {c:?}");
            }
        }
    }

    #[test]
    fn with_angle_shrinks_a_crop_against_the_edge_about_its_own_centre() {
        // issue #1794: a crop dragged in from one corner keeps the opposite corner on the photo's,
        // so it stops fitting at the first fraction of a degree; it used to become the largest crop
        // of its aspect, nearly the whole photo
        let (w, h) = (600.0, 400.0);
        let c = CropGeometry { rect: Rect::new(0.0, 0.0, 0.6, 0.6), angle: 0.0 };
        let a = c.rect_px(w, h);
        for ang in [-10.0, -1.0, 0.5, 3.0, 20.0] {
            let t = c.with_angle(ang, w, h);
            let b = t.rect_px(w, h);
            assert!(t.is_within_image(w, h), "{ang}°");
            assert_eq!(t.angle, ang);
            assert!(b.width() <= a.width() + 1e-9, "{ang}°: never larger than the crop made, {} vs {}", b.width(), a.width());
            assert!((a.aspect() - b.aspect()).abs() < 1e-9, "{ang}°: aspect kept");
            assert!(b.center().dist(a.center()) < 1e-9, "{ang}°: shrunk about its own centre");
            // as large as fits there: 1 % bigger about the same centre does not
            let big = CropGeometry { rect: Rect::from_center(t.rect.center(), t.rect.width() * 1.01, t.rect.height() * 1.01), angle: ang };
            assert!(!big.is_within_image(w, h), "{ang}°: the largest about its centre");
        }
        // a small turn is a small change, not a jump
        let t = c.with_angle(0.5, w, h).rect_px(w, h);
        assert!(t.width() > 0.97 * a.width(), "0.5° keeps nearly all of the crop: {} of {}", t.width(), a.width());
    }

    #[test]
    fn with_angle_never_grows_a_crop_whose_centre_leaves_the_photo() {
        // a sliver in the corner: at 45° its centre is outside the turned photo, so it can't shrink
        // in place; it moves to the centre at its own size, not at the largest of its aspect
        let (w, h) = (600.0, 400.0);
        let c = CropGeometry { rect: Rect::new(0.0, 0.0, 0.05, 0.05), angle: 0.0 };
        let a = c.rect_px(w, h);
        let t = c.with_angle(45.0, w, h);
        let b = t.rect_px(w, h);
        assert!(t.is_within_image(w, h));
        assert!(b.width() <= a.width() + 1e-9 && (a.aspect() - b.aspect()).abs() < 1e-9, "{b:?} from {a:?}");
        assert!(b.center().dist(Point::new(w / 2.0, h / 2.0)) < 1e-9, "centred: {b:?}");
    }

    #[test]
    fn with_angle_survives_a_degenerate_crop() {
        // zero height: no aspect to keep (width / height = ∞)
        let c = CropGeometry { rect: Rect::new(0.0, 0.5, 1.0, 0.5), angle: 0.0 };
        let t = c.with_angle(30.0, 600.0, 400.0);
        assert!(t.is_within_image(600.0, 400.0));
        assert!([t.rect.x0, t.rect.y0, t.rect.x1, t.rect.y1].iter().all(|v| v.is_finite()));
    }

    #[test]
    fn half_crop_maps_to_centre_quadrant() {
        let c = CropGeometry { rect: Rect::new(0.25, 0.25, 0.75, 0.75), angle: 0.0 };
        let t = c.output_to_source(100.0, 100.0, 50.0, 50.0);
        let p = t.apply(Point::new(0.0, 0.0));
        assert!((p.x - 25.0).abs() < 1e-9 && (p.y - 25.0).abs() < 1e-9);
    }

    #[test]
    fn constrained_huge_rect_is_finite_and_inside() {
        for rect in [Rect::new(0.0, 0.0, 1e308, 1e308), Rect::new(-1e308, -1e308, 1e308, 1e308), Rect::new(0.0, 0.0, 1e308, 0.5)] {
            for angle in [0.0, 30.0] {
                let c = CropGeometry { rect, angle }.constrained(400.0, 300.0);
                let r = c.rect;
                assert!([r.x0, r.y0, r.x1, r.y1].iter().all(|v| v.is_finite()), "{rect:?} {angle}: {r:?}");
                assert!(c.is_within_image(400.0, 300.0), "{rect:?} {angle}: {r:?}");
            }
        }
    }

    /// A crop's rect in pixels of a 3000 × 2000 photo, and whether it holds `region`.
    fn holds(g: &CropGeometry, region: Rect) -> bool {
        let (r, q) = (g.rect.scale(3000.0, 2000.0), region.scale(3000.0, 2000.0));
        r.x0 <= q.x0 + 1e-6 && r.y0 <= q.y0 + 1e-6 && r.x1 >= q.x1 - 1e-6 && r.y1 >= q.y1 - 1e-6
    }

    #[test]
    fn a_subject_is_framed_with_room_in_the_photos_own_proportions() {
        let subject = Rect::new(0.4, 0.35, 0.6, 0.65);
        let g = crop_around(3000.0, 2000.0, 0.0, None, &[subject], 0.25).unwrap();
        assert!(holds(&g, subject), "{g:?}");
        assert!(g.is_within_image(3000.0, 2000.0));
        let r = g.rect.scale(3000.0, 2000.0);
        assert!((r.width() / r.height() - 1.5).abs() < 1e-9, "{r:?}");
        assert!(g.rect.width() < 0.97 && g.rect.width() >= AUTO_CROP_MIN_SCALE - 1e-9, "{g:?}");
    }

    #[test]
    fn a_subject_in_a_corner_gets_a_crop_in_that_corner() {
        let subject = Rect::new(0.02, 0.02, 0.25, 0.4);
        let g = crop_around(3000.0, 2000.0, 0.0, None, &[subject], 0.2).unwrap();
        assert!(holds(&g, subject) && g.is_within_image(3000.0, 2000.0), "{g:?}");
        assert!(g.rect.x0 >= -1e-9 && g.rect.y0 >= -1e-9, "{g:?}");
    }

    #[test]
    fn a_small_subject_is_not_cropped_to_a_speck() {
        let g = crop_around(3000.0, 2000.0, 0.0, None, &[Rect::new(0.49, 0.49, 0.51, 0.51)], 0.25).unwrap();
        assert!((g.rect.width() - AUTO_CROP_MIN_SCALE).abs() < 1e-9, "{g:?}");
    }

    #[test]
    fn a_locked_aspect_is_kept() {
        let g = crop_around(3000.0, 2000.0, 0.0, Some(1.0), &[Rect::new(0.4, 0.3, 0.6, 0.7)], 0.25).unwrap();
        let r = g.rect.scale(3000.0, 2000.0);
        assert!((r.width() / r.height() - 1.0).abs() < 1e-9 && holds(&g, Rect::new(0.4, 0.3, 0.6, 0.7)), "{g:?}");
    }

    #[test]
    fn a_photo_already_framed_or_without_regions_is_left_alone() {
        assert!(crop_around(3000.0, 2000.0, 0.0, None, &[Rect::new(0.05, 0.05, 0.95, 0.95)], 0.25).is_none());
        assert!(crop_around(3000.0, 2000.0, 0.0, None, &[], 0.25).is_none());
        assert!(crop_around(3000.0, 2000.0, 0.0, None, &[Rect::new(f64::NAN, 0.0, 1.0, 1.0), Rect::new(0.5, 0.5, 0.5, 0.9)], 0.25).is_none());
        assert!(crop_around(0.0, 2000.0, 0.0, None, &[Rect::new(0.4, 0.4, 0.6, 0.6)], 0.25).is_none());
    }

    #[test]
    fn at_an_angle_the_crop_still_lies_inside_the_photo() {
        for angle in [-6.0, 3.5, 12.0] {
            let g = crop_around(3000.0, 2000.0, angle, None, &[Rect::new(0.05, 0.1, 0.3, 0.5)], 0.25).unwrap();
            assert_eq!(g.angle, angle);
            assert!(g.is_within_image(3000.0, 2000.0), "{angle}: {g:?}");
        }
    }
}
