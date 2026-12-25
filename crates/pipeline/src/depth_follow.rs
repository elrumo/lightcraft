//! Drawn mask parts that follow the photo's depth ([`lightcraft_develop::DepthFollow`], `docs/depth-masks.md`): a brush, a
//! radial or a linear gradient that stays on the surface it was put on, bends over it and leaves out what is turned away
//! from the light.
//!
//! For a part placed at a point whose nearness is `a`, and an output pixel of nearness `n` (0 the farthest, 1 the nearest):
//! - **Follow Surface** draws the shape as a beam of light falling from the side at 45° and more: the ray that meets the
//!   surface at this pixel crosses the anchor's depth a little further from the light, so the shape is read at
//!   `p − light · lean · (n − a)` (long edges). A straight band then runs over a nose and round a cheek;
//! - **Depth Reach** scales the alpha by [`reach_weight`]`(n − a)`, from the depth snapped to the photo's edges
//!   ([`crate::lensblur::nearness_out`]), so it stops where the subject does;
//! - **Shading** scales it by how much the surface faces the light ([`facing`]), from the depth's slope.
//!
//! The bend and the slope read a smoother depth than the reach: a stored depth is 8-bit, and its steps would show as
//! terraces in both ([`crate::relight::levelled`], which Relight's own surface uses). Everything is in long edges and
//! nearness, so a preview and an export agree. A photo without depth draws the plain shape.

use lightcraft_develop::depth_follow::{facing, reach_weight};
use lightcraft_develop::{DepthFollow, MaskComponent};
use lightcraft_geom::Point;
use lightcraft_raster::{Plane, Rgb32f};
use std::sync::{Arc, Mutex, PoisonError};

use crate::for_rows;
use crate::geometry::Frame;
use crate::masks::{Mattes, bent_alpha, component_needs_image, shape_alpha_with, source_pair_to_out, source_to_out};
use crate::relight::{levelled, normal_sigma, smoothed_by};

/// The surface a depth makes: the smooth depth the bend reads, and its slope (change of nearness per long edge) across and
/// down the stored source, which the shading reads.
pub struct Surface {
    pub smooth: Plane,
    pub across: Plane,
    pub down: Plane,
}

impl Surface {
    /// The surface of `depth` (nearness over the EXIF-oriented source).
    pub fn new(depth: &Plane) -> Surface {
        let (w, h) = (depth.width, depth.height);
        let long = w.max(h);
        let smooth = smoothed_by(&levelled(depth), normal_sigma(long));
        // (central differences over two pixels, the edges extended, in long edges)
        let k = 0.5 * long as f32;
        let slope = |dx: isize, dy: isize| {
            let mut out = Plane::new(w, h);
            for_rows(&mut out.data, w, |y, row| {
                for (x, v) in row.iter_mut().enumerate() {
                    let (x, y) = (x as isize, y as isize);
                    *v = k * (smooth.get_clamped(x + dx, y + dy) - smooth.get_clamped(x - dx, y - dy));
                }
            });
            out
        };
        let (across, down) = (slope(1, 0), slope(0, 1));
        Surface { smooth, across, down }
    }

    /// [`Self::new`], kept for the last few depths ([`crate::relight::KEPT`]): every draft of a drag reads the same one, and
    /// it takes longer to make than the mask.
    pub fn of(depth: &Plane) -> Arc<Surface> {
        static MADE: Mutex<Vec<(u64, Arc<Surface>)>> = Mutex::new(Vec::new());
        // (by what is in it: an estimate stored with the edits is decoded anew for each render)
        let key = content(depth);
        let mut kept = MADE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = kept.iter().position(|(k, _)| *k == key) {
            let hit = kept.remove(i);
            let made = hit.1.clone();
            kept.insert(0, hit);
            return made;
        }
        drop(kept);
        let made = Arc::new(Surface::new(depth));
        let mut kept = MADE.lock().unwrap_or_else(PoisonError::into_inner);
        kept.insert(0, (key, made.clone()));
        kept.truncate(crate::relight::KEPT);
        made
    }
}

/// A key of everything in `p` (FNV-1a over its values).
fn content(p: &Plane) -> u64 {
    let step = |h: u64, v: u64| (h ^ v).wrapping_mul(0x0000_0100_0000_01b3);
    p.data.iter().fold(step(step(0xcbf2_9ce4_8422_2325, p.width as u64), p.height as u64), |h, v| step(h, u64::from(v.to_bits())))
}

/// The depth a part placed at `at` (mask coordinates of `frame`) goes by: the median of the 5 × 5 pixels of the depth map
/// around it. From the map itself and not from the render, so every size and every part of the photo agrees.
pub fn anchor(depth: &Plane, frame: &Frame, at: Point) -> Option<f32> {
    let (w, h) = (depth.width, depth.height);
    if w == 0 || h == 0 || !(at.x.is_finite() && at.y.is_finite()) {
        return None;
    }
    // on the photo as shot, before the lens and perspective warp
    let p = if frame.masks_on_photo { at } else { frame.for_mask(true).norm_to_mask(at) };
    let (x, y) = frame.orient.inverse().map(p.x.clamp(0.0, 1.0), p.y.clamp(0.0, 1.0), 1.0, 1.0);
    let cell = |v: f64, n: usize| ((v * n as f64).floor().max(0.0) as usize).min(n - 1) as isize;
    let (cx, cy) = (cell(x, w), cell(y, h));
    let mut v: Vec<f32> = (-2..=2).flat_map(|j| (-2..=2).map(move |i| (i, j))).map(|(i, j)| depth.get_clamped(cx + i, cy + j)).collect();
    v.sort_by(f32::total_cmp);
    v.get(v.len() / 2).copied()
}

/// How far the shape moves at each output pixel: the smooth depth there from the part's own, times a vector.
pub(crate) struct Bend {
    /// Nearness past the anchor's.
    delta: Plane,
    /// Long edges per unit of it, away from the light.
    by: [f64; 2],
}

impl Bend {
    /// Where the shape is read for pixel `i` instead of `p` (long edges).
    #[inline]
    pub fn long(&self, p: Point, i: usize) -> Point {
        let d = f64::from(self.delta.data.get(i).copied().unwrap_or(0.0));
        Point::new(p.x - self.by[0] * d, p.y - self.by[1] * d)
    }

    /// The same in output pixels, for shapes drawn there (a brush): the frame's straight part, without the lens's own bend.
    pub fn in_px(&self, frame: &Frame, w: usize, h: usize) -> impl Fn(Point, usize) -> Point + Sync + Send + '_ {
        let long = frame.ow.max(frame.oh);
        let m = frame.norm_to_out(w, h).0;
        let (nx, ny) = (self.by[0] * long / frame.ow.max(1e-9), self.by[1] * long / frame.oh.max(1e-9));
        let by = [m[0] * nx + m[2] * ny, m[1] * nx + m[3] * ny];
        move |p, i| {
            let d = f64::from(self.delta.data.get(i).copied().unwrap_or(0.0));
            Point::new(p.x - by[0] * d, p.y - by[1] * d)
        }
    }
}

/// What following the depth does to one part's alpha at output resolution.
pub(crate) struct Follow {
    pub bend: Option<Bend>,
    /// Depth Reach and Shading, multiplied.
    weight: Option<Plane>,
}

impl Follow {
    /// `None` for a part that doesn't follow depth, or a photo without any.
    pub fn new(comp: &MaskComponent, frame: &Frame, w: usize, h: usize, log_l: &Plane, mattes: Option<&Mattes>) -> Option<Follow> {
        let (d, at) = comp.follows()?;
        let depth = mattes.and_then(Mattes::depth)?;
        let a = anchor(depth, frame, at)?;
        let surface = (d.lean() > 0.0 || d.shade() > 0.0).then(|| Surface::of(depth));
        let bend = surface.as_ref().filter(|_| d.lean() > 0.0).map(|s| {
            // (from the smooth depth there as well: the shape stays put under its own point)
            let a = anchor(&s.smooth, frame, at).unwrap_or(a);
            let mut delta = source_to_out(&s.smooth, frame, w, h);
            delta.map_in_place(|n| n - a);
            Bend { delta, by: d.light().map(|v| v * d.lean()) }
        });
        let mut weight = d.range().map(|r| {
            let mut p = crate::lensblur::nearness_out(depth, frame, w, h, log_l);
            let r = r as f32;
            p.map_in_place(|n| reach_weight(n - a, r));
            p
        });
        if let Some(s) = surface.as_ref().filter(|_| d.shade() > 0.0) {
            let lit = shade(&d, s, frame, w, h);
            weight = Some(match weight {
                Some(p) => p.zip_map(&lit, |a, b| a * b),
                None => lit,
            });
        }
        Some(Follow { bend, weight })
    }

    /// The part's alpha, drawn with [`Self::bend`], limited to the surface it follows.
    pub fn limit(&self, alpha: Plane) -> Plane {
        match &self.weight {
            Some(k) => alpha.zip_map(k, |a, k| a * k),
            None => alpha,
        }
    }
}

/// Shading at output resolution: 1 where the surface faces the light, down to `1 − shade` where it is turned away.
fn shade(d: &DepthFollow, s: &Surface, frame: &Frame, w: usize, h: usize) -> Plane {
    // the slopes are along the stored source's sides: the way to the light among them
    let l = d.light();
    let back = frame.orient.inverse();
    let (o, p) = (back.map(0.0, 0.0, 1.0, 1.0), back.map(l[0], l[1], 1.0, 1.0));
    let light = [(p.0 - o.0) as f32, (p.1 - o.1) as f32];
    let k = d.shade();
    let slopes = source_pair_to_out(&s.across, &s.down, frame, w, h);
    let mut out = Plane::new(w, h);
    for (v, g) in out.data.iter_mut().zip(&slopes) {
        *v = 1.0 - k * (1.0 - facing(*g, light));
    }
    out
}

/// The alpha of one part, before its invert: its shape ([`crate::masks::shape_alpha`]), following the photo's depth when
/// it does. What every renderer draws, and the one a renderer without a kernel for it calls.
#[allow(clippy::too_many_arguments)]
pub fn component_alpha(
    comp: &MaskComponent,
    frame: &Frame,
    w: usize,
    h: usize,
    img: &Rgb32f,
    log_l: &Plane,
    ev: f32,
    mattes: Option<&Mattes>,
) -> Plane {
    component_alpha_with(comp, frame, w, h, Some((img, log_l)), ev, mattes).unwrap_or_else(|| Plane::new(w, h))
}

/// [`component_alpha`] without the image, or `None` if the part needs it.
pub fn component_alpha_without_guide(comp: &MaskComponent, frame: &Frame, w: usize, h: usize, ev: f32, mattes: Option<&Mattes>) -> Option<Plane> {
    component_alpha_with(comp, frame, w, h, None, ev, mattes)
}

/// [`component_alpha`] with an optional image guide; `None` if the part needs it and there is none.
pub(crate) fn component_alpha_with(
    comp: &MaskComponent,
    frame: &Frame,
    w: usize,
    h: usize,
    guide: Option<(&Rgb32f, &Plane)>,
    ev: f32,
    mattes: Option<&Mattes>,
) -> Option<Plane> {
    if guide.is_none() && component_needs_image(comp, frame, w, mattes) {
        return None;
    }
    // (only a Depth Reach reads it, and that needs the guide)
    let none = Plane::new(0, 0);
    match Follow::new(comp, frame, w, h, guide.map_or(&none, |(_, log_l)| log_l), mattes) {
        None => shape_alpha_with(&comp.shape, frame, w, h, guide, ev, mattes),
        Some(f) => bent_alpha(&comp.shape, frame, w, h, guide, ev, mattes, f.bend.as_ref()).map(|a| f.limit(a)),
    }
}

#[cfg(test)]
mod tests;
