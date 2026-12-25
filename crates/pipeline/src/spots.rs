//! Remove / Heal / Clone spots, rendered at output resolution in scene-linear light.
//!
//! - **Clone** copies the source patch with a feathered edge.
//! - **Heal** copies the source's *detail* and keeps the target's *tone*: the source patch is matched to the photo along
//!   the edge of the spot and that match is spread over the patch as a membrane ([`boundary_match`]), so no seam is left.
//!   A source that does not fit (the match differs widely along the edge, [`MISFIT`]) keeps only its grain, on the tones
//!   of the photo around the stroke. From process V15 ([`HealMethod`]) a patch from the photo is pinned to it on the
//!   spot's edge by a membrane fill of the log ratio, with the source's fine detail matched to its surroundings
//!   ([`pinned`], upstream's V14 heal).
//! - **Remove** fills the stroke with texture synthesized from around it ([`crate::inpaint`]), seeded
//!   by and searching the spot's source too; it heals from the source (matched like Heal's patch) when nothing around fits.
//!   With **AI Remove** the spot carries what a model painted under it ([`SpotFill`], made by
//!   [`erase_input`] and [`EraseInput::finish`] around the model), matched to the photo along the stroke's edge as Heal
//!   does. The model is given the photo in its plain light (the decode with its Denoise, before the Camera Matching
//!   look, the camera's local tone map, the white balance, Defringe and red eye) and the fill is stored in that light
//!   ([`SpotFill::plain`]): a render puts on it the look, the local tone gain and the white balance the photo got,
//!   in their order ([`FillLight`]), and every edit after the retouching stage applies to it as to the photo, so an
//!   edit made after the fill follows.
//!   Automatic sources: candidate offsets on rings around the spot are scored by how well the
//!   source's surrounding annulus matches the target's. A new or refreshed source ([`pick_source`]) also stays inside the
//!   photo where it can, keeps off the stroke's own path, and fits the window a windowed render reads.
//! - **Fill** (content-aware) rebuilds the spot from patches of its surroundings instead of one
//!   source: PatchMatch-based completion ([`lightcraft_inpaint::complete`]), coarse to fine, so the
//!   structure is chosen at a scale set by the spot's size (the same at preview and export size).
//!   Deterministic; the source offset is ignored.

use lightcraft_develop::{DevelopSettings, Process, Spot, SpotFill, SpotMode};
use lightcraft_geom::{Affine, CropGeometry, Point, Rect, Vec2};
use lightcraft_raster::resample::{Filter, fit};
use lightcraft_raster::{PixelView, Rgb32f};

use crate::geometry::Frame;

mod pinned;

/// How Heal and Remove spots blend their source in: chosen by the photo's process
/// (`docs/process-versions.md`), so a photo keeps its look until it is updated. Every spot reads its
/// source at whole pixels, on every process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HealMethod {
    /// V1 to V14: this fork's heal, the patch matched to the photo along the spot's edge by a gain
    /// spread as a membrane ([`boundary_match`]), and a source that does not fit keeping only its grain
    /// ([`MISFIT`]). (Upstream's name: there it is the Gaussian-weighted average of the difference.)
    Averaged,
    /// V15 on (upstream's V14): a patch from the photo is pinned to it on the spot's edge in log space,
    /// the source's fine detail matched to its surroundings ([`pinned`]).
    Pinned,
}

impl HealMethod {
    /// The method `s`'s process renders spots with.
    pub fn of(s: &DevelopSettings) -> HealMethod {
        if s.process.process() >= Process::V15 { HealMethod::Pinned } else { HealMethod::Averaged }
    }
}

#[inline]
pub(crate) fn smooth(e0: f32, e1: f32, x: f32) -> f32 {
    // Zero feather is a hard edge, including when the pixel lies exactly on the radius.
    // Dividing 0 by 0 here would give that pixel a NaN alpha, even at zero opacity.
    if e0 >= e1 {
        return if x < e1 { 0.0 } else { 1.0 };
    }
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Most a spot's size counts for, in long edges: a size read from a sidecar isn't held to the slider's range, and one
/// far past the picture (or infinite) made the radius, the blur it heals with and the patch it reads from unbounded
/// (issue #1519). Two long edges cover the whole frame from anywhere in it.
const MAX_SPOT_SIZE: f64 = 2.0;

/// A spot's radius in output pixels, `ppl` output pixels to the long edge: at least a pixel (a size that is not a
/// number too), at most [`MAX_SPOT_SIZE`] long edges.
pub(crate) fn radius_px(size: f64, ppl: f64) -> f64 {
    let size = if size.is_nan() { 0.0 } else { size.min(MAX_SPOT_SIZE) };
    (size * ppl).max(1.0)
}

/// Directions (cos, sin) of the 24 spokes [`ring_stats`] samples along.
pub fn ring_dirs() -> [(f32, f32); 24] {
    std::array::from_fn(|i| {
        let a = i as f32 / 24.0 * std::f32::consts::TAU;
        (a.cos(), a.sin())
    })
}

/// The radii (inner, middle, outer) of the rings a source is scored on for a spot of radius `r`:
/// the surroundings (compared between target and source) and the inside of the source.
pub fn score_radii(r: f32) -> [[f32; 3]; 2] {
    let ring = |r0: f32, r1: f32| [r0, (r0 + r1) / 2.0, r1];
    [ring(r * 1.05, r * 1.6), ring(r * 0.2, r * 0.9)]
}

/// Samples of `img` along the spokes at three radii (spoke by spoke); `None` for one outside the image.
fn ring_stats(img: &Rgb32f, c: (f32, f32), radii: [f32; 3]) -> Vec<Option<[f32; 3]>> {
    let mut out = Vec::with_capacity(72);
    for (cos, sin) in ring_dirs() {
        for rr in radii {
            let (x, y) = (c.0 + cos * rr, c.1 + sin * rr);
            let on = x >= 0.0 && y >= 0.0 && x < img.width as f32 && y < img.height as f32;
            out.push(on.then(|| img.sample_bilinear(x, y)));
        }
    }
    out
}

/// How much the inside of a source counts against its rings in [`score`]: half as much.
const INSIDE_WEIGHT: f32 = 0.5;

/// How well the patch at `source` stands in for a spot of radius `r` at `target` (lower is better; `f32::MAX`: it
/// can't; `None`: nothing of the target's surroundings to compare). The rings around the two are compared where the
/// target's are in the image and not `under` the stroke (what the stroke replaces is no guide), and the source must
/// have every one of those places in the image too: a spot on the edge of the picture, or past it, is scored on the
/// part of it the picture holds (it used to get no candidate at all, and its patch came from a fixed place, off the
/// picture on the right edge, where the edge's own pixels were smeared in). The inside of the source must then continue
/// those surroundings spoke by spoke, on the spokes that have some: compared with their mean alone, a source whose rings
/// fit and whose inside held something else (a face, beside a wall lit on one side and dark on the other) was copied in.
/// A source whose inside lies under the stroke can't stand in: it would copy back what the stroke replaces.
fn score(img: &Rgb32f, target: (f32, f32), source: (f32, f32), r: f32, under: &dyn Fn((f32, f32)) -> bool) -> Option<f32> {
    let [around, within] = score_radii(r);
    let (a, b) = (ring_stats(img, target, around), ring_stats(img, source, around));
    let mut s = 0.0;
    // the target's surroundings on each spoke (square roots, summed) and how many samples
    let dirs = ring_dirs();
    let mut spokes = [([0f32; 3], 0u32); 24];
    for (k, (p, q)) in a.iter().zip(&b).enumerate() {
        let Some(p) = p else { continue };
        let ((cos, sin), rr) = (dirs.get(k / 3).copied().unwrap_or_default(), around.get(k % 3).copied().unwrap_or_default());
        if under((target.0 + cos * rr, target.1 + sin * rr)) {
            continue;
        }
        let Some(q) = q else { return Some(f32::MAX) };
        let u = p.map(|c| c.max(0.0).sqrt());
        for c in 0..3 {
            let v = q[c].max(0.0).sqrt();
            s += (u[c] - v) * (u[c] - v);
        }
        if let Some((sum, n)) = spokes.get_mut(k / 3) {
            (0..3).for_each(|c| sum[c] += u[c]);
            *n += 1;
        }
    }
    if spokes.iter().all(|(_, n)| *n == 0) {
        return None;
    }
    // the inside of the source against those surroundings, spoke by spoke, where the spot is in the image
    for (k, (t, q)) in ring_stats(img, target, within).iter().zip(ring_stats(img, source, within)).enumerate() {
        if t.is_none() {
            continue;
        }
        // a source reading what the stroke replaces copies it back (a long stroke's own shadow, card #917)
        let ((cos, sin), rr) = (dirs.get(k / 3).copied().unwrap_or_default(), within.get(k % 3).copied().unwrap_or_default());
        if under((source.0 + cos * rr, source.1 + sin * rr)) {
            return Some(f32::MAX);
        }
        let Some(q) = q else { return Some(f32::MAX) };
        let Some((sum, n)) = spokes.get(k / 3).filter(|(_, n)| *n > 0) else { continue };
        for c in 0..3 {
            let d = q[c].max(0.0).sqrt() - sum[c] / *n as f32;
            s += INSIDE_WEIGHT * d * d;
        }
    }
    Some(s)
}

/// The most places along a stroke a source is scored at.
const MAX_SCORED_ALONG: usize = 16;

/// Where a source for the stroke through `pts` (radius `r`) is scored: its first point, then evenly along it, about a
/// radius apart (at most [`MAX_SCORED_ALONG`]); a dab's point alone.
pub fn scored_along(pts: &[(f32, f32)], r: f32) -> Vec<(f32, f32)> {
    let Some(&first) = pts.first() else { return Vec::new() };
    let seg = |w: &[(f32, f32)]| if let [a, b] = w { ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt() } else { 0.0 };
    let len: f32 = pts.windows(2).map(seg).sum();
    let gaps = if len.is_finite() && r > 0.0 { (len / r).floor().min((MAX_SCORED_ALONG - 1) as f32) as usize } else { 0 };
    let mut out = vec![first];
    // walk the stroke, a point `len · k / gaps` along it for each k (the last at its end)
    let at = |k: usize| if k == gaps { len } else { len * k as f32 / gaps as f32 };
    let (mut walked, mut k) = (0.0f32, 1usize);
    for w in pts.windows(2) {
        let [a, b] = w else { continue };
        let l = seg(w);
        while k <= gaps && walked + l >= at(k) {
            let t = if l > 0.0 { ((at(k) - walked) / l).clamp(0.0, 1.0) } else { 0.0 };
            out.push((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
            k += 1;
        }
        walked += l;
    }
    out
}

/// Candidate source offsets (output pixels) for a spot of radius `r` along the stroke through `pts`, best first
/// (candidates reaching outside the image are left out). Each is scored at points along the whole stroke
/// ([`scored_along`]), on the surroundings the stroke leaves (a long stroke's rings mostly lie on what it covers): one
/// scored at the first point alone could copy anything along the rest (a face over a wall).
pub fn ranked_sources(img: &Rgb32f, pts: &[(f32, f32)], r: f32) -> Vec<(f32, f32)> {
    ranked(img, pts, r, &candidates(pts, r))
}

/// [`ranked_sources`] over the offsets `cands`.
fn ranked(img: &Rgb32f, pts: &[(f32, f32)], r: f32, cands: &[(f32, f32)]) -> Vec<(f32, f32)> {
    let along = scored_along(pts, r);
    let under = |q: (f32, f32)| dist_to_path(pts, q) < r;
    let scores: Vec<f32> = cands
        .iter()
        .map(|d| {
            let mut total: Option<f32> = None;
            for p in &along {
                match score(img, *p, (p.0 + d.0, p.1 + d.1), r, &under) {
                    Some(f32::MAX) => return f32::MAX,
                    Some(s) => total = Some(total.unwrap_or(0.0) + s),
                    None => {}
                }
            }
            total.unwrap_or(f32::MAX)
        })
        .collect();
    rank(cands, &scores)
}

/// How well the patch at `source` stands in for a spot at `target`, over the samples that lie inside the image for both,
/// as a mean so that fewer samples don't score better; `f32::MAX` when they share none. For a spot at the photo's edge
/// no source of which holds everything [`score`] compares.
fn score_partial(img: &Rgb32f, target: (f32, f32), source: (f32, f32), r: f32) -> f32 {
    let [around, within] = score_radii(r);
    let (mut sum, mut mean_a, mut n) = (0.0f32, 0.0f32, 0usize);
    for (p, q) in ring_stats(img, target, around).into_iter().zip(ring_stats(img, source, around)) {
        let (Some(p), Some(q)) = (p, q) else { continue };
        for c in 0..3 {
            let (u, v) = (p[c].max(0.0).sqrt(), q[c].max(0.0).sqrt());
            sum += (u - v) * (u - v);
        }
        mean_a += p[1].max(0.0).sqrt();
        n += 1;
    }
    if n == 0 {
        return f32::MAX;
    }
    let (n, mut s) = (n as f32, sum / n as f32);
    mean_a /= n;
    let inside: Vec<f32> = ring_stats(img, source, within).into_iter().flatten().map(|p| p[1].max(0.0).sqrt()).collect();
    if !inside.is_empty() {
        s += inside.iter().map(|g| (g - mean_a).powi(2)).sum::<f32>() / inside.len() as f32 * INSIDE_WEIGHT;
    }
    s
}

/// The source offsets [`ranked_sources`] tries for a spot of radius `r` along the stroke through `pts`, in order: 16
/// directions on each of three rings, then, in each direction the stroke runs more than half a radius, its length that
/// way and two radii more: the rings' sources there would read what the stroke replaces (a source can't, [`score`]).
pub fn candidates(pts: &[(f32, f32)], r: f32) -> Vec<(f32, f32)> {
    let mut c = ring_candidates(r);
    c.extend(past_candidates(pts, r, 2.0 * r));
    c
}

/// The 16 directions the candidates lie in, as (sin, cos).
fn sixteen() -> impl Iterator<Item = (f32, f32)> + Clone {
    (0..16).map(|i| (i as f32 / 16.0 * std::f32::consts::TAU).sin_cos())
}

/// [`candidates`]' rings, around the stroke's own place.
fn ring_candidates(r: f32) -> Vec<(f32, f32)> {
    [2.4f32, 3.2, 4.2].into_iter().flat_map(|ring| sixteen().map(move |(sin, cos)| (cos * r * ring, sin * r * ring))).collect()
}

/// [`candidates`] past the stroke: in each direction it runs more than half a radius, its length that way and `gap`.
fn past_candidates(pts: &[(f32, f32)], r: f32, gap: f32) -> Vec<(f32, f32)> {
    sixteen()
        .filter_map(|(sin, cos)| {
            let along = pts.iter().map(|p| p.0 * cos + p.1 * sin);
            let len = along.clone().fold(f32::MIN, f32::max) - along.fold(f32::MAX, f32::min);
            (len > 0.5 * r).then_some((cos * (len + gap), sin * (len + gap)))
        })
        .collect()
}

/// `candidates` ordered by `scores` (best first, ties in candidate order), leaving out those
/// that scored `f32::MAX` (they reach outside the image).
pub fn rank(candidates: &[(f32, f32)], scores: &[f32]) -> Vec<(f32, f32)> {
    let mut c: Vec<(f32, (f32, f32))> = scores.iter().zip(candidates).filter(|(s, _)| **s < f32::MAX).map(|(s, d)| (*s, *d)).collect();
    c.sort_by(|a, b| a.0.total_cmp(&b.0));
    c.into_iter().map(|(_, d)| d).collect()
}

/// The offset used when no candidate fits in the image.
pub fn fallback_source(r: f32) -> (f32, f32) {
    (r * 2.5, 0.0)
}

/// Pick a source offset (in output pixels) for a remove/heal spot along the stroke through `pts`.
pub fn auto_source(img: &Rgb32f, pts: &[(f32, f32)], r: f32) -> (f32, f32) {
    ranked_sources(img, pts, r).first().copied().unwrap_or_else(|| fallback_source(r))
}

/// A source offset (normalized, as [`Spot::source_offset`]) for `spot` on `src` developed with
/// `s`: the best match, or with `avoid` (the current offset) the best one at least a spot radius
/// away from it ("refresh source"). Unlike the render of a saved spot without a source (which keeps
/// its look), the source stays inside the photo where it can, keeps off the
/// stroke's own path, and fits the window a windowed render reads. If none does, the best nearby
/// offset still gives the user a source to drag. `None` when the spot misses the photo.
pub fn pick_source<'a>(
    src: impl Into<PixelView<'a>>,
    info: &crate::SourceInfo,
    s: &lightcraft_develop::DevelopSettings,
    spot: &Spot,
    avoid: Option<Point>,
) -> Option<Point> {
    SourceProxy::new(src, info, s)?.pick_for_stroke(spot, avoid, s, info)
}

/// The normalized offset `offset` in the pixels of the output `to_out` maps to.
fn pixel_offset(to_out: &Affine, offset: Point) -> (f32, f32) {
    let (a, b) = (to_out.apply(Point::new(0.0, 0.0)), to_out.apply(offset));
    ((b.x - a.x) as f32, (b.y - a.y) as f32)
}

/// The small render of a photo that sources are picked on, made once for all of its spots.
pub(crate) struct SourceProxy {
    img: Rgb32f,
    frame: Frame,
}

/// A spot on a [`SourceProxy`]: its radius and points, the offset to avoid and the conversions to and from the proxy's
/// pixels.
struct PickSetup {
    to_out: Affine,
    to_norm: Affine,
    r: f32,
    pts: Vec<Point>,
    avoid: Option<(f32, f32)>,
}

impl PickSetup {
    fn far(&self, d: &(f32, f32)) -> bool {
        self.avoid.is_none_or(|a| ((d.0 - a.0).powi(2) + (d.1 - a.1).powi(2)).sqrt() > self.r)
    }

    /// The normalized offset of pixel offset `d` at pixel `t`.
    fn offset(&self, t: Point, d: (f32, f32)) -> Point {
        let (n0, n1) = (self.to_norm.apply(t), self.to_norm.apply(Point::new(t.x + d.0 as f64, t.y + d.1 as f64)));
        Point::new(n1.x - n0.x, n1.y - n0.y)
    }
}

impl SourceProxy {
    /// `None` when there is nothing to render.
    pub(crate) fn new<'a>(src: impl Into<PixelView<'a>>, info: &crate::SourceInfo, s: &DevelopSettings) -> Option<SourceProxy> {
        let src: PixelView<'a> = src.into();
        let frame = crate::frame_for(src, info, s, true);
        let (w, h) = frame.fit(512, 512);
        if w == 0 || h == 0 {
            return None;
        }
        let mut img = frame.sample(src, w, h);
        // The spot renders on the positive, so its source is chosen there. (Before V16 this fork's own Negative chose it
        // on the scan, and a saved spot without a source keeps the one it has.)
        if s.process.process() >= Process::V16 || !crate::negative::density_active(s) {
            crate::negative::apply_in(&mut img, s, Some(&frame));
        }
        Some(SourceProxy { img, frame })
    }

    fn setup(&self, spot: &Spot, avoid: Option<Point>) -> PickSetup {
        let (frame, w, h) = (&self.frame, self.img.width, self.img.height);
        let (to_out, to_norm) = (frame.norm_to_out(w, h), frame.out_to_norm(w, h));
        let r = radius_px(spot.size, frame.px_per_long(w)) as f32;
        let pts = spot.points.iter().map(|p| to_out.apply(*p)).collect();
        let avoid = avoid.map(|o| pixel_offset(&to_out, o));
        PickSetup { to_out, to_norm, r, pts, avoid }
    }

    /// The source a saved spot without one renders with. It must not change, so that such spots keep their look and
    /// windowed renders match the whole one; new and refreshed sources use [`SourceProxy::pick_for_stroke`].
    pub(crate) fn pick(&self, spot: &Spot, avoid: Option<Point>) -> Option<Point> {
        let s = self.setup(spot, avoid);
        let t = *s.pts.first()?;
        let pts: Vec<(f32, f32)> = s.pts.iter().map(|q| (q.x as f32, q.y as f32)).collect();
        let d = ranked_sources(&self.img, &pts, s.r).into_iter().find(|d| s.far(d))?;
        Some(s.offset(t, d))
    }

    /// [`SourceProxy::pick`] for a new or refreshed source. A stroke of several points gets the offset
    /// that keeps the stroke's box (what it writes, clipped to the photo) inside the photo, keeps the
    /// shifted stroke two radii off its own path at the proxy and native sizes, and matches along
    /// the stroke; one that stays clear down to half the proxy size is preferred. The rings around
    /// the stroke are tried together with the places past its ends; when no ring clears the stroke,
    /// those places and rings sized to the stroke are, each checked against the native read window
    /// ([`read_boxes`], [`MAX_SPOT_SPAN`]). For single points, or when no clear source fits, the best
    /// source that takes the box inside the photo. Near an edge, the candidate with the smallest
    /// overrun, then the best score in the photo. A nearby fallback keeps the source draggable when
    /// the read window cannot hold the target and any candidate.
    fn pick_for_stroke(&self, spot: &Spot, avoid: Option<Point>, settings: &DevelopSettings, info: &crate::SourceInfo) -> Option<Point> {
        let img = &self.img;
        let s = self.setup(spot, avoid);
        let first = *s.pts.first()?;
        if !s.pts.iter().all(|p| p.x.is_finite() && p.y.is_finite()) {
            return None;
        }
        let (w, h, r) = (img.width as f64, img.height as f64, s.r as f64);
        let fold = |f: fn(f64, f64) -> f64, init: f64, g: fn(&Point) -> f64| s.pts.iter().map(g).fold(init, f);
        let x0 = (fold(f64::min, f64::INFINITY, |p| p.x) - r).max(0.0);
        let y0 = (fold(f64::min, f64::INFINITY, |p| p.y) - r).max(0.0);
        let x1 = (fold(f64::max, f64::NEG_INFINITY, |p| p.x) + r).min(w);
        let y1 = (fold(f64::max, f64::NEG_INFINITY, |p| p.y) + r).min(h);
        if !(x0 < x1 && y0 < y1) {
            return None;
        }
        // A thumbnail can have rounded dimensions of its own, so lay out the read window using
        // the original photo's framing when its dimensions are available.
        let native_frame = self
            .frame
            .native_size
            .filter(|&(w, h)| w > 0 && h > 0 && (w, h) != (self.frame.src_w, self.frame.src_h))
            .map(|(w, h)| Frame::with_lens(w, h, settings, true, info.lens.as_ref()));
        let full_frame = native_frame.as_ref().unwrap_or(&self.frame);
        let (fw, fh) = full_frame.native_size();
        let (fw, fh) = (fw.round().max(1.0) as usize, fh.round().max(1.0) as usize);
        let full = layout(spot, full_frame, fw, fh, full_frame.px_per_long(fw))?;
        if !full.pts.iter().all(|(x, y)| x.is_finite() && y.is_finite()) {
            return None;
        }
        let to_full = full_frame.norm_to_out(fw, fh);
        let full_offset = |d| pixel_offset(&to_full, s.offset(first, d));
        let fits = |d: &(f32, f32)| {
            read_boxes(spot, &full, Some(full_offset(*d)), (fw, fh)).is_some_and(|([tx0, ty0, tx1, ty1], [sx0, sy0, sx1, sy1])| {
                tx1.max(sx1).min(fw as f64) - tx0.min(sx0).max(0.0) <= MAX_SPOT_SPAN as f64
                    && ty1.max(sy1).min(fh as f64) - ty0.min(sy0).max(0.0) <= MAX_SPOT_SPAN as f64
            })
        };
        // how far the box moved by `d` passes a side of the photo
        let overrun = |d: &(f32, f32)| {
            let (dx, dy) = (d.0 as f64, d.1 as f64);
            (-(x0 + dx)).max(-(y0 + dy)).max(x1 + dx - w).max(y1 + dy - h).max(0.0)
        };
        // the stroke as it is scored and checked against itself: straight runs of points as one segment
        let as_drawn = |p: Point| Point::new(f64::from(p.x as f32), f64::from(p.y as f32));
        let proxy_pts = collision_path(s.pts.iter().map(|p| as_drawn(*p)));
        // (a scored path of more vertices than this would take seconds: every sample is measured against all of them)
        let step = proxy_pts.len().div_ceil(MAX_PATH_GROUPS).max(1);
        let path: Vec<(f32, f32)> = proxy_pts.iter().step_by(step).chain(proxy_pts.last()).map(|p| (p.x as f32, p.y as f32)).collect();
        // In proxy pixels, half-size rendering needs four pixels for two minimum radii
        // and up to one pixel per axis for rounding.
        let reduced_clearance = (2.0 * r).max(4.0) + std::f64::consts::SQRT_2;
        // If every nearby offset exceeds the span, keep checking clearance and give the
        // user a draggable pin. The renderer still enforces its own window limit.
        let rings = ring_candidates(s.r);
        let require_fit = rings.iter().any(|d| s.far(d) && fits(d));
        // (past the stroke's ends by enough to stay clear of it at any size; always within the span)
        let past: Vec<(f32, f32)> = past_candidates(&path, s.r, reduced_clearance as f32 + 0.5).into_iter().filter(|d| s.far(d) && fits(d)).collect();
        let rings: Vec<(f32, f32)> = rings.into_iter().filter(|d| s.far(d) && (!require_fit || fits(d))).collect();
        let inside = |d: &(f32, f32)| overrun(d) == 0.0;
        let nearby: Vec<(f32, f32)> = rings.iter().chain(&past).copied().collect();
        if s.pts.len() > 1 {
            let native_pts = collision_path(full.pts.iter().map(|&(x, y)| Point::new(f64::from(x), f64::from(y))));
            let native_path = collision_groups(&native_pts);
            let proxy_path = collision_groups(&proxy_pts);
            // (sources are read at whole pixels)
            let read = |d: (f32, f32)| (d.0.round(), d.1.round());
            // Each axis can round by half a pixel. At larger render sizes this error is at most
            // sqrt(0.5) proxy pixels, even when the two endpoint sizes round favourably.
            let check_rounding = fw > img.width || fh > img.height;
            let proxy_clearance = 2.0 * r;
            let native_clearance = 2.0 * f64::from(full.r);
            let proxy_offset = |d| pixel_offset(&s.to_out, s.offset(first, d));
            let clear = |d: &(f32, f32)| {
                let offset = proxy_offset(*d);
                inside(d)
                    && !overlaps_itself(&proxy_path, read(offset), proxy_clearance)
                    && (!check_rounding || !overlaps_itself(&proxy_path, offset, proxy_clearance + 0.5_f64.sqrt()))
                    && !overlaps_itself(&native_path, read(full_offset(*d)), native_clearance)
            };
            let safe_to_reduce = |d: &(f32, f32)| !overlaps_itself(&proxy_path, proxy_offset(*d), reduced_clearance) && clear(d);
            let half_size = img.width.max(img.height).div_ceil(2);
            let (hw, hh) = self.frame.fit(half_size, half_size);
            let to_half = self.frame.norm_to_out(hw, hh);
            let half_pts = collision_path(spot.points.iter().map(|&p| as_drawn(to_half.apply(p))));
            let half_path = collision_groups(&half_pts);
            let half_clearance = 2.0 * f64::from(radius_px(spot.size, self.frame.px_per_long(hw)) as f32);
            let clear_at_half = |d: &(f32, f32)| {
                let offset = read(pixel_offset(&to_half, s.offset(first, *d)));
                !overlaps_itself(&half_path, offset, half_clearance) && clear(d)
            };
            // (the places past the stroke's ends are clear at every size: they are weighed against the rings, and
            // tried alone only when no ring will do)
            let checks: [&dyn Fn(&(f32, f32)) -> bool; 3] = [&safe_to_reduce, &clear_at_half, &clear];
            for ok in checks {
                if rings.iter().any(ok)
                    && let Some(d) = best_along_stroke(img, s.r, &path, &nearby, ok)
                {
                    return Some(s.offset(first, d));
                }
            }
            let far: Vec<(f32, f32)> = past.iter().copied().chain(far_candidates(s.r, &s.pts).into_iter().filter(|d| s.far(d) && fits(d))).collect();
            if let Some(d) = best_along_stroke(img, s.r, &path, &far, &clear) {
                return Some(s.offset(first, d));
            }
        }
        if let Some(d) = ranked(img, &path, s.r, &nearby).into_iter().find(inside) {
            return Some(s.offset(first, d));
        }
        let at = s.pts.iter().find(|p| p.x >= 0.0 && p.y >= 0.0 && p.x < w && p.y < h).unwrap_or(&first);
        let at = (at.x as f32, at.y as f32);
        nearby
            .into_iter()
            .map(|d| ((overrun(&d), score_partial(img, at, (at.0 + d.0, at.1 + d.1), s.r)), d))
            .min_by(|(a, _), (b, _)| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)))
            .map(|(_, d)| s.offset(first, d))
    }
}

/// The most groups of consecutive segments in a path.
const MAX_PATH_GROUPS: usize = 256;
/// The most exact segment comparisons per candidate.
const MAX_SEGMENT_PAIRS: usize = MAX_PATH_GROUPS * MAX_PATH_GROUPS;

struct PathGroup<'a> {
    bounds: Rect,
    chord: [Point; 2],
    deviation: f64,
    points: &'a [Point],
}

/// Merge consecutive collinear segments heading the same way. Keep turns and reversals so the
/// collision check sees the same path, including its extrema.
fn collision_path(pts: impl Iterator<Item = Point>) -> Vec<Point> {
    let mut path: Vec<Point> = Vec::new();
    for p in pts {
        if let [.., a, b] = path.as_mut_slice() {
            let (ab, bp) = (*b - *a, p - *b);
            if ab.cross(bp) == 0.0 && ab.dot(bp) >= 0.0 {
                *b = p;
                continue;
            }
        }
        path.push(p);
    }
    path
}

/// Keep both ends of every segment in a group so that nearby bounds can be checked against the
/// original path, including bends inside a group.
fn collision_groups(pts: &[Point]) -> Vec<PathGroup<'_>> {
    let n = pts.len().saturating_sub(1);
    let step = n.div_ceil(MAX_PATH_GROUPS).max(1);
    (0..n)
        .step_by(step)
        .filter_map(|start| {
            let points = pts.get(start..=(start + step).min(n))?;
            let chord = [*points.first()?, *points.last()?];
            let bounds = points.iter().fold(Rect::from_points(chord[0], chord[0]), |b, &p| b.union(&Rect::from_points(p, p)));
            let chord_vec = chord[1] - chord[0];
            let deviation = points.iter().map(|&p| point_segment_dist2(p, chord[0], chord_vec)).fold(0.0, f64::max).sqrt();
            Some(PathGroup { bounds, chord, deviation, points })
        })
        .collect()
}

fn point_segment_dist2(p: Point, start: Point, v: Vec2) -> f64 {
    let diff = p - start;
    let len2 = v.dot(v);
    let t = if len2 > 0.0 { (diff.dot(v) / len2).clamp(0.0, 1.0) } else { 0.0 };
    let gap = diff - v * t;
    gap.dot(gap)
}

/// Test interior crossings first, then the four endpoint distances (also covering collinear
/// and zero-length segments).
fn segments_within([a, b]: [Point; 2], [c, d]: [Point; 2], limit2: f64) -> bool {
    let (ab, cd, ac) = (b - a, d - c, c - a);
    let cross = ab.cross(cd);
    if cross != 0.0 && (0.0..=1.0).contains(&(ac.cross(cd) / cross)) && (0.0..=1.0).contains(&(ac.cross(ab) / cross)) {
        return true;
    }
    let near = |p, start, v| point_segment_dist2(p, start, v) < limit2;
    near(a, c, cd) || near(b, c, cd) || near(c, a, ab) || near(d, a, ab)
}

/// Whether the shifted path comes within `clearance` of itself. If the exact checks would exceed
/// the comparison budget, treat the unverified candidate as a collision.
fn overlaps_itself(path: &[PathGroup<'_>], d: (f32, f32), clearance: f64) -> bool {
    let shift = Vec2::new(f64::from(d.0), f64::from(d.1));
    let limit2 = clearance.powi(2);
    let mut remaining = MAX_SEGMENT_PAIRS;
    for a in path {
        let moved = a.bounds.translate(shift);
        let moved_chord = a.chord.map(|p| p + shift);
        for b in path {
            let dx = (moved.x0 - b.bounds.x1).max(b.bounds.x0 - moved.x1).max(0.0);
            let dy = (moved.y0 - b.bounds.y1).max(b.bounds.y0 - moved.y1).max(0.0);
            if dx * dx + dy * dy >= limit2 {
                continue;
            }
            // Each chord's capsule encloses every vertex and, by convexity, every segment.
            if !segments_within(moved_chord, b.chord, (clearance + a.deviation + b.deviation).powi(2)) {
                continue;
            }
            let pairs = a.points.len().saturating_sub(1).saturating_mul(b.points.len().saturating_sub(1));
            if pairs == 1 {
                return true;
            }
            let Some(left) = remaining.checked_sub(pairs) else {
                return true;
            };
            remaining = left;
            for (p, q) in a.points.iter().zip(a.points.iter().skip(1)) {
                let moved = [*p + shift, *q + shift];
                if b.points.iter().zip(b.points.iter().skip(1)).any(|(p, q)| segments_within(moved, [*p, *q], limit2)) {
                    return true;
                }
            }
        }
    }
    false
}

/// Candidate offsets for a stroke too long for the rings around its first point to clear it: 16
/// directions at its extent (the furthest its path gets from its first point) plus 2.4 and plus 4.2
/// radii.
fn far_candidates(r: f32, path: &[Point]) -> Vec<(f32, f32)> {
    let first = path.first().copied().unwrap_or_default();
    let extent = path.iter().map(|&p| p.dist(first)).fold(0.0, f64::max) as f32;
    [2.4f32, 4.2].into_iter().flat_map(|ring| sixteen().map(move |(sin, cos)| (cos * (extent + r * ring), sin * (extent + r * ring)))).collect()
}

/// The candidate that passes `ok` and stands in best along the stroke through `pts` ([`ranked`]); where the photo's
/// edge leaves none everything that compares, the best over the samples in the photo.
fn best_along_stroke(img: &Rgb32f, r: f32, pts: &[(f32, f32)], cands: &[(f32, f32)], ok: &dyn Fn(&(f32, f32)) -> bool) -> Option<(f32, f32)> {
    let cands: Vec<(f32, f32)> = cands.iter().copied().filter(ok).collect();
    if let Some(d) = ranked(img, pts, r, &cands).first() {
        return Some(*d);
    }
    let along = scored_along(pts, r);
    cands
        .into_iter()
        .filter_map(|d| {
            let scores: Vec<f32> = along.iter().map(|p| score_partial(img, *p, (p.0 + d.0, p.1 + d.1), r)).filter(|s| *s < f32::MAX).collect();
            (!scores.is_empty()).then(|| (scores.iter().sum::<f32>() / scores.len() as f32, d))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, d)| d)
}

/// Distance from `q` to the stroke through `pts`: to its segments, so that a stroke painted fast
/// (a finger's samples far apart) heals along its whole length, not in dabs; a lone point is a dab.
pub(crate) fn dist_to_path(pts: &[(f32, f32)], q: (f32, f32)) -> f32 {
    let seg = |a: (f32, f32), b: (f32, f32)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len2 = dx * dx + dy * dy;
        let t = if len2 > 0.0 { (((q.0 - a.0) * dx + (q.1 - a.1) * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
        ((q.0 - a.0 - t * dx).powi(2) + (q.1 - a.1 - t * dy).powi(2)).sqrt()
    };
    match pts {
        [] => f32::MAX,
        [p] => seg(*p, *p),
        _ => pts.windows(2).filter_map(|w| if let [a, b] = w { Some(seg(*a, *b)) } else { None }).fold(f32::MAX, f32::min),
    }
}

/// Distance, in pixels, from each pixel of a `w × h` box to the nearest pixel that is `inside` (0 in it): a
/// two-pass chamfer, close enough to round for a spot's feathered edge.
pub(crate) fn distance_to_inside(w: usize, h: usize, inside: &[bool]) -> Vec<f32> {
    const DIAG: f32 = std::f32::consts::SQRT_2;
    let mut d: Vec<f32> = inside.iter().map(|i| if *i { 0.0 } else { f32::MAX / 4.0 }).collect();
    let at = |d: &[f32], x: usize, y: usize, add: f32| d.get(y * w + x).map_or(f32::MAX, |v| v + add);
    for y in 0..h {
        for x in 0..w {
            let mut v = at(&d, x, y, 0.0);
            if x > 0 {
                v = v.min(at(&d, x - 1, y, 1.0));
            }
            if y > 0 {
                v = v.min(at(&d, x, y - 1, 1.0));
                if x > 0 {
                    v = v.min(at(&d, x - 1, y - 1, DIAG));
                }
                if x + 1 < w {
                    v = v.min(at(&d, x + 1, y - 1, DIAG));
                }
            }
            if let Some(c) = d.get_mut(y * w + x) {
                *c = v;
            }
        }
    }
    for y in (0..h).rev() {
        for x in (0..w).rev() {
            let mut v = at(&d, x, y, 0.0);
            if x + 1 < w {
                v = v.min(at(&d, x + 1, y, 1.0));
            }
            if y + 1 < h {
                v = v.min(at(&d, x, y + 1, 1.0));
                if x + 1 < w {
                    v = v.min(at(&d, x + 1, y + 1, DIAG));
                }
                if x > 0 {
                    v = v.min(at(&d, x - 1, y + 1, DIAG));
                }
            }
            if let Some(c) = d.get_mut(y * w + x) {
                *c = v;
            }
        }
    }
    d
}

/// The most a window grows to take in the spots that touch it.
const MAX_SPOT_SPAN: usize = if cfg!(target_arch = "wasm32") { 4096 } else { 8192 };
/// Strokes with more dabs than this are not examined dab by dab (the render would be too slow anyway).
const MAX_DABS_CONSIDERED: usize = 200_000;

/// The pixels (x0, y0, x1, y1) that `spot`, laid out as `l` in a `full` (width, height) output, works on and those it
/// reads its source from at `offset` (`None`: chosen as the spot renders); `None` when they are not numbers.
fn read_boxes(spot: &Spot, l: &SpotLayout, offset: Option<(f32, f32)>, full: (usize, usize)) -> Option<([f64; 4], [f64; 4])> {
    // (Remove's synthesis also reads two radii of the hole and a patch around the box `apply` works in: [`mirror_rect`])
    let [x0, y0, x1, y1] = l.whole.map(|v| v as f64);
    let hole = if spot.shape.is_some() { ((x1 - x0) * (y1 - y0) / std::f64::consts::PI).sqrt() } else { 0.0 };
    let m = if spot.mode == SpotMode::Remove { (2.0 * f64::from(l.r).max(hole)).ceil() + 5.0 } else { 0.0 };
    let t = [x0 - m, y0 - m, x1 + m, y1 + m];
    let s = match offset {
        // (sources are read at whole pixels)
        Some((dx, dy)) => {
            let (dx, dy) = (f64::from(dx.round()), f64::from(dy.round()));
            [t[0] + dx, t[1] + dy, t[2] + dx, t[3] + dy]
        }
        // the source is chosen as the spot renders, up to 4.2 radii away
        None => {
            let d = 4.2 * f64::from(l.r) + 1.0;
            [t[0] - d, t[1] - d, t[2] + d, t[3] + d]
        }
    };
    // (a spot past the output's edge works on its surroundings mirrored back into it: [`apply_lit`])
    let (fw, fh) = (full.0 as f64, full.1 as f64);
    let folded = |b: [f64; 4]| [b[0].min(2.0 * fw - b[2]), b[1].min(2.0 * fh - b[3]), b[2].max(-b[0]), b[3].max(-b[1])];
    Some((folded(t), folded(s))).filter(|(t, s)| t.iter().chain(s).all(|v| v.is_finite()))
}

/// `win` (a window of the `full_w × full_h` output of `frame`) grown to hold, for every spot (or
/// Auto Mask stroke) that reaches into it, the whole spot and the patch it reads from: [`apply`] works on the pixels it
/// is given, so a spot cut by the window's edge, or whose source lies outside it, would come out
/// different from the same spot in the whole render. Spots with an automatic source (`None`)
/// search up to 4.2 radii around themselves. Growth that would pass [`MAX_SPOT_SPAN`] pixels is not
/// done (the window comes back as asked; see [`window_for_reads_checked`] to know).
pub fn window_for_reads(
    s: &lightcraft_develop::DevelopSettings,
    frame: &Frame,
    full_w: usize,
    full_h: usize,
    ppl: f64,
    win: crate::PixelWindow,
) -> crate::PixelWindow {
    window_for_reads_checked(s, frame, full_w, full_h, ppl, win).unwrap_or(win)
}

/// [`window_for_reads`], or `None` when holding everything the window reads would take more than
/// [`MAX_SPOT_SPAN`] pixels along an axis: a caller that can show something else (the loupe's
/// whole-frame render) must, because the window alone would come out wrong.
pub fn window_for_reads_checked(
    s: &lightcraft_develop::DevelopSettings,
    frame: &Frame,
    full_w: usize,
    full_h: usize,
    ppl: f64,
    win: crate::PixelWindow,
) -> Option<crate::PixelWindow> {
    let spots = &s.spots;
    // (with whether its mask's coordinates are on the photo before the warp)
    let autos: Vec<(bool, &lightcraft_develop::BrushStroke)> = s
        .masks
        .iter()
        .filter(|m| m.visible)
        .flat_map(|m| m.components.iter().map(move |c| (m.on_photo, c)))
        .filter_map(|(on, c)| match &c.shape {
            lightcraft_develop::MaskShape::Brush { strokes } => Some(strokes.iter().map(move |st| (on, st))),
            _ => None,
        })
        .flatten()
        .filter(|(_, st)| st.auto_mask)
        .collect();
    if spots.is_empty() && autos.is_empty() {
        return Some(win);
    }
    // (target box, source box) of each spot, in output pixels: [x0, y0, x1, y1), the pixels `apply` reads with a weight,
    // worked out as it lays the spot out (a pixel more would refuse a window that fits at the span limit, a pixel less
    // would read the window's edge instead)
    let boxes: Vec<([f64; 4], [f64; 4])> = spots
        .iter()
        .filter_map(|spot| {
            let l = layout(spot, frame, full_w, full_h, ppl)?;
            read_boxes(spot, &l, l.offset, (full_w, full_h))
        })
        .collect();
    // Auto Mask strokes weigh each dab by its similarity to the pixel under the dab's centre and
    // refine the stroke over a couple of radii: each dab matters to pixels within 2.5 radii
    let mut dab_boxes: Vec<[f64; 4]> = Vec::new();
    for (on_photo, st) in autos {
        // One more than the window takes, so a stroke past it is still recognised as past it
        // without the other 1.8 million dabs being built first (#1520).
        let dabs = crate::masks::brush_dabs_within(st, &frame.for_mask(on_photo), full_w, full_h, MAX_DABS_CONSIDERED + 1);
        let r = dabs.reach();
        if dabs.dabs.len() > MAX_DABS_CONSIDERED {
            continue;
        }
        for d in &dabs.dabs {
            let b = [d.x - 2.5 * r, d.y - 2.5 * r, d.x + 2.5 * r, d.y + 2.5 * r];
            if b.iter().all(|v| v.is_finite()) {
                dab_boxes.push(b);
            }
        }
    }
    let (fw, fh) = (full_w as f64, full_h as f64);
    let mut r = [win.x as f64, win.y as f64, (win.x + win.w) as f64, (win.y + win.h) as f64];
    let touches = |r: &[f64; 4], b: &[f64; 4]| b[0] < r[2] && b[2] > r[0] && b[1] < r[3] && b[3] > r[1];
    // a dab reaching the requested window needs its surroundings, once: the pixels that brings in
    // are only read, not drawn on (unlike spots, whose patches other spots may read)
    let asked = r;
    for b in dab_boxes.iter().filter(|b| touches(&asked, b)) {
        r = [r[0].min(b[0]), r[1].min(b[1]), r[2].max(b[2]), r[3].max(b[3])];
    }
    r = [r[0].max(0.0), r[1].max(0.0), r[2].min(fw), r[3].min(fh)];
    if r[2] - r[0] > MAX_SPOT_SPAN as f64 || r[3] - r[1] > MAX_SPOT_SPAN as f64 {
        return None;
    }
    for _ in 0..=boxes.len() {
        let mut grown = r;
        for (t, s) in &boxes {
            if touches(&r, t) {
                for b in [t, s] {
                    grown = [grown[0].min(b[0]), grown[1].min(b[1]), grown[2].max(b[2]), grown[3].max(b[3])];
                }
            }
        }
        let grown = [grown[0].max(0.0), grown[1].max(0.0), grown[2].min(fw), grown[3].min(fh)];
        if grown == r {
            break;
        }
        if grown[2] - grown[0] > MAX_SPOT_SPAN as f64 || grown[3] - grown[1] > MAX_SPOT_SPAN as f64 {
            return None;
        }
        r = grown;
    }
    let (x, y) = (r[0].floor() as usize, r[1].floor() as usize);
    Some(
        crate::PixelWindow { x, y, w: (r[2].ceil() as usize).saturating_sub(x).max(1), h: (r[3].ceil() as usize).saturating_sub(y).max(1) }
            .clamped(full_w, full_h),
    )
}

/// How far past the brush a Heal, Remove or Fill blends into the photo at 100 % feather, in radii.
const FEATHER_OUT: f32 = 0.3;

/// Where a spot of `mode` and radius `r` starts to blend into the photo and where it ends (its alpha falls from 1 to 0
/// between them), for a feather of `feather` %. A Clone softens inside the brush, as it always did. Heal, Remove and Fill
/// replace everything under the brush and soften past it: inside it the blend mixed the photo back in, so what was
/// painted over showed as a ring at its edge (of a dark object under a 50 % feather, 16 % of it; measured with
/// `remove_eval --objects`), while past it there is only the photo, which a Heal's matched patch, a Remove's synthesis and
/// a Fill continue.
pub fn edge_radii(mode: SpotMode, r: f32, feather: f64) -> (f32, f32) {
    let f = if feather.is_nan() { 0.0 } else { (feather / 100.0).clamp(0.0, 1.0) as f32 };
    match mode {
        SpotMode::Clone => (r * (1.0 - f * 0.8), r),
        _ => (r, r * (1.0 + FEATHER_OUT * f)),
    }
}

/// One spot as both renderers lay it out, in output pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct SpotLayout {
    /// Radius.
    pub r: f32,
    /// The stroke's points.
    pub pts: Vec<(f32, f32)>,
    /// Where the patch is read from, relative to the target; `None`: chosen automatically
    /// ([`auto_source`] along the stroke, on the image as the earlier spots left it).
    pub offset: Option<(f32, f32)>,
    /// The box the spot works in: left, top, width, height (inside the image, never empty).
    pub bx: usize,
    pub by: usize,
    pub bw: usize,
    pub bh: usize,
    /// That box before it was cut to the image (x0, y0, x1, y1): past the image where the spot is on or near its edge.
    pub whole: [i64; 4],
    /// Alpha at distance d from the stroke: `(1 − smoothstep(inner, outer, d)) · opacity`.
    pub inner: f32,
    pub outer: f32,
    pub opacity: f32,
    /// Heal / Remove (tone from the surroundings) rather than Clone or Fill.
    pub heal: bool,
    /// Content-aware Fill: the stroke is rebuilt from the box around it (CPU only; the GPU
    /// renderer leaves photos with a Fill spot to the CPU).
    pub fill: bool,
}

/// `spot`'s layout in a `w × h` output of `frame` (`ppl` = output pixels per long-edge unit);
/// `None` when it has no points or its box misses the image.
pub fn layout(spot: &Spot, frame: &Frame, w: usize, h: usize, ppl: f64) -> Option<SpotLayout> {
    let to_out = frame.norm_to_out(w, h);
    let r = radius_px(spot.size, ppl) as f32;
    let pts: Vec<(f32, f32)> = spot
        .points
        .iter()
        .map(|p| {
            let q = to_out.apply(*p);
            (q.x as f32, q.y as f32)
        })
        .collect();
    pts.first()?;
    let fill = spot.mode == SpotMode::Fill;
    let offset = if fill { Some((0.0, 0.0)) } else { spot.source_offset.map(|o| pixel_offset(&to_out, o)) };
    // Bounding box of the stroke.
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for p in &pts {
        x0 = x0.min(p.0 - r);
        y0 = y0.min(p.1 - r);
        x1 = x1.max(p.0 + r);
        y1 = y1.max(p.1 + r);
    }
    // content-aware fill reads the spot's surroundings (the window holds 2 radii around it)
    let pad = if fill { 2.0 * r } else { r };
    let (bx0, by0) = (((x0 - pad).floor().max(0.0)) as usize, ((y0 - pad).floor().max(0.0)) as usize);
    let (bx1, by1) = (((x1 + pad).ceil() as usize).min(w), ((y1 + pad).ceil() as usize).min(h));
    if bx1 <= bx0 || by1 <= by0 {
        return None;
    }
    // (finite: the box would be empty otherwise; held near the image, which a spot can't reach farther past than
    // `MAX_SPOT_SIZE` long edges)
    let lim = 4 * w.max(h) as i64 + 4;
    let whole = [(x0 - pad).floor(), (y0 - pad).floor(), (x1 + pad).ceil(), (y1 + pad).ceil()].map(|v| (v as i64).clamp(-lim, lim));
    let (inner, outer) = edge_radii(spot.mode, r, spot.feather);
    Some(SpotLayout {
        r,
        pts,
        offset,
        bx: bx0,
        by: by0,
        bw: bx1 - bx0,
        bh: by1 - by0,
        whole,
        inner,
        outer,
        // (one that is not a number changes nothing, like 0)
        opacity: if spot.opacity.is_nan() { 0.0 } else { (spot.opacity / 100.0).clamp(0.0, 1.0) as f32 },
        heal: matches!(spot.mode, SpotMode::Remove | SpotMode::Heal),
        fill,
    })
}

/// Content-aware fill of the box: `src` becomes `tgt` with every pixel under the stroke (`alpha > 0`)
/// rebuilt from the rest of the box. Falls back to a smooth membrane fill when the box holds no whole
/// patch to copy from.
fn fill_box(src: &mut [[f32; 3]], tgt: &[[f32; 3]], alpha: &[f32], bw: usize, bh: usize) {
    let hole: Vec<bool> = alpha.iter().map(|a| *a > 0.0).collect();
    let flat: Vec<f32> = tgt.iter().flatten().copied().collect();
    let out = lightcraft_inpaint::complete(bw, bh, 3, &flat, &hole, &lightcraft_inpaint::CompleteParams::default())
        .unwrap_or_else(|| lightcraft_inpaint::membrane_fill(bw, bh, 3, &flat, &hole));
    let (pixels, _) = out.as_chunks::<3>();
    for (d, v) in src.iter_mut().zip(pixels) {
        *d = *v;
    }
}

/// How far the correction looks past the edge of the filled area, and how wide the band of the area along the edge that
/// carries it is, in radii (at least a pixel). Measured with `remove_eval` (Heal, Remove and AI Remove on the two CC0
/// photos and the demo scenes): the smaller, the less of the photo's own gradient across the edge counts as a mismatch,
/// and the median seam error fell from 0.116 (the Gaussian offset this replaced) to 0.037 for Heal at this size, against
/// 0.058 at four times it. Smaller still lets the grain decide.
const EDGE_REACH: f32 = 0.03;

/// How far, in log gain (0.45 is about ±55 % at one spread, softly), the mismatch at one place on the edge may differ from the edge's usual
/// one before it is held back. The usual one (the median) is applied whole: it is the light the fill was made in
/// against the photo's now (an exposure or white balance change). A place far from it is a different thing meeting
/// the edge (a neighbour's coat, what is left of the object), and forcing the fill to match that colours the whole area.
const GAIN_SPREAD: f32 = 0.45;

/// How widely, in log gain, the middle half of the mismatches along the edge may lie (their interquartile range, in the
/// channel where it is widest) before a patch of the photo itself (a heal's source) counts as not fitting, from the
/// first value to the second. Such a source holds something else than the photo around the stroke (a shadow, a lit
/// edge): the gain that matches it to the edge is no light to follow, and put on the patch it lit up what was bright in
/// it (a Heal down a shadow by a portrait copied a dark wall and the body's lit rim and came out as a bright blob, card
/// #917). A source that does not fit keeps only its grain, on the tones of the photo around the stroke.
const MISFIT: (f32, f32) = (1.0, 2.0);
/// The grain a source that does not fit keeps ([`MISFIT`]): its detail finer than this many pixels, turned down where the
/// source is brighter than the tone it lands on (grain is as loud as the light it is in: a lit edge's, put on a dark wall
/// as it was, showed as dark specks).
const GRAIN_SIGMA: f32 = 1.5;

/// Change `src`, the fill, so it meets the photo `tgt` all along the edge of the area it covers (where `alpha` is not 0),
/// and spread what that takes over the area as a membrane (harmonic: no seam is left, however the photo's tones change
/// along the edge). The fill just inside the edge is compared with the photo just outside it, each averaged over
/// [`EDGE_REACH`] radii `r` so grain doesn't decide; the difference is a gain per channel (a ratio, so a white balance
/// or exposure change made after a fill was baked, or a source in other light, is followed in the shadows and the
/// highlights alike), applied to the fill's tones and not to its grain. `own`: the fill is a patch of the photo itself
/// (a heal's source), which gives way to the photo around the edge as far as it does not fit ([`MISFIT`]). `false` when
/// there is no edge to match.
fn boundary_match(src: &mut [[f32; 3]], tgt: &[[f32; 3]], alpha: &[f32], (bw, bh): (usize, usize), r: f32, own: bool) -> bool {
    let n = bw * bh;
    if src.len() != n || tgt.len() != n || alpha.len() != n {
        return false;
    }
    let hole: Vec<bool> = alpha.iter().map(|a| *a >= 0.02).collect();
    let covered_px = hole.iter().filter(|h| **h).count();
    if covered_px == 0 || covered_px == n {
        return false;
    }
    let reach = (r * EDGE_REACH).max(1.0);
    let blur = |v: &[[f32; 3]], sigma: f32| lightcraft_raster::blur::gaussian(&Rgb32f { width: bw, height: bh, data: v.to_vec() }, sigma);
    let blur_plane = |w: Vec<f32>, sigma: f32| lightcraft_raster::blur::gaussian(&lightcraft_raster::Plane { width: bw, height: bh, data: w }, sigma);
    // the average of `v` over the pixels that are (`keep`) in the area or not, at every pixel (normalized convolution)
    let average = |v: &[[f32; 3]], keep: bool| -> Vec<[f32; 3]> {
        let w: Vec<f32> = hole.iter().map(|h| if *h == keep { 1.0 } else { 0.0 }).collect();
        let weighted: Vec<[f32; 3]> = v.iter().zip(&w).map(|(p, w)| p.map(|c| c * w)).collect();
        let (num, den) = (blur(&weighted, reach), blur_plane(w, reach));
        num.data.iter().zip(&den.data).map(|(p, d)| p.map(|c| c / d.max(1e-4))).collect()
    };
    let (around, covered) = (average(tgt, false), average(src, true));
    // the band along the edge carries the mismatch; the rest of the area is solved for
    let outside: Vec<bool> = hole.iter().map(|h| !*h).collect();
    let to_edge = distance_to_inside(bw, bh, &outside);
    let interior: Vec<bool> = hole.iter().zip(&to_edge).map(|(h, d)| *h && *d > reach).collect();
    let band: Vec<bool> = hole.iter().zip(&interior).map(|(h, i)| *h && !*i).collect();
    const EPS: f32 = 1e-4;
    let mut gain: Vec<[f32; 3]> = band
        .iter()
        .zip(around.iter().zip(&covered))
        .map(|(b, (a, c))| if *b { std::array::from_fn(|k| (a[k].max(EPS) / c[k].max(EPS)).ln()) } else { [0.0; 3] })
        .collect();
    // per channel: the median and the interquartile range of the mismatches along the edge
    let quartiles: [[f32; 3]; 3] = std::array::from_fn(|k| {
        let mut v: Vec<f32> = gain.iter().zip(&band).filter(|(_, b)| **b).map(|(g, _)| g[k]).collect();
        v.sort_unstable_by(f32::total_cmp);
        let at = |i: usize| v.get(i).copied().unwrap_or(0.0);
        [at(v.len() / 4), at(v.len() / 2), at(v.len() * 3 / 4)]
    });
    let median = quartiles.map(|q| q[1]);
    let misfit = if own { smooth(MISFIT.0, MISFIT.1, quartiles.iter().map(|q| q[2] - q[0]).fold(0.0, f32::max)) } else { 0.0 };
    for (g, _) in gain.iter_mut().zip(&band).filter(|(_, b)| **b) {
        for k in 0..3 {
            g[k] = median[k] + GAIN_SPREAD * ((g[k] - median[k]) / GAIN_SPREAD).tanh();
        }
    }
    // The solver takes every pixel that isn't solved for as a known value, and averages them at its coarse levels, so the
    // photo outside the area must carry the gain too (the edge's, carried outward) or it would pull the area's towards 0.
    let spread = (r * 0.1).max(2.0);
    let (num, den) = (blur(&gain, spread), blur_plane(band.iter().map(|b| if *b { 1.0 } else { 0.0 }).collect(), spread));
    let total = num.data.iter().fold([0f32; 3], |a, p| [a[0] + p[0], a[1] + p[1], a[2] + p[2]]);
    let mean = total.map(|t| t / den.data.iter().sum::<f32>().max(1e-4));
    for ((g, h), (nu, d)) in gain.iter_mut().zip(&hole).zip(num.data.iter().zip(&den.data)) {
        if !*h {
            *g = if *d > 1e-3 { nu.map(|c| c / d) } else { mean };
        }
    }
    let solved = lightcraft_inpaint::membrane_fill(bw, bh, 3, gain.as_flattened(), &interior);
    let (solved, _) = solved.as_chunks::<3>();
    // the gain is for the tones, not the grain: a gain would make a darker source's grain louder than the photo's
    let low = blur(src, (r * 0.1).max(3.0));
    if misfit <= 0.0 {
        for ((p, h), (low, g)) in src.iter_mut().zip(&hole).zip(low.data.iter().zip(solved)) {
            if *h {
                for k in 0..3 {
                    p[k] = low[k] * g[k].exp() + (p[k] - low[k]);
                }
            }
        }
        return true;
    }
    // a source that does not fit: as far as it doesn't, the tones of the photo around the stroke (spread over it as a
    // membrane) with the source's grain alone
    let plain = lightcraft_inpaint::membrane_fill(bw, bh, 3, around.as_flattened(), &hole);
    let (plain, _) = plain.as_chunks::<3>();
    let fine = blur(src, GRAIN_SIGMA);
    for (i, p) in src.iter_mut().enumerate() {
        let (Some(true), Some(low), Some(g), Some(t), Some(f)) = (hole.get(i), low.data.get(i), solved.get(i), plain.get(i), fine.data.get(i)) else {
            continue;
        };
        for k in 0..3 {
            let tone = low[k] * g[k].exp() * (1.0 - misfit) + t[k] * misfit;
            // (grain is as loud as the light it is in: a lit part's put on a dark wall is turned down to it, a dark part's never up)
            let grain = (p[k] - f[k]) * (tone / f[k].max(EPS)).min(1.0);
            p[k] = tone + (p[k] - low[k]) * (1.0 - misfit) + grain * misfit;
        }
    }
    true
}

/// Apply all spots to `img` (output resolution). `ppl` = output pixels per long-edge unit; `method`
/// is [`HealMethod::of`] the photo's settings.
pub fn apply(img: &mut Rgb32f, spots: &[Spot], frame: &Frame, ppl: f64, method: HealMethod) {
    apply_lit(img, spots, frame, ppl, method, &FillLight::default());
}

/// The per-pixel steps a picture got before the retouching stage, which an AI fill stored in the plain light
/// ([`SpotFill::plain`]) gets too, in the order the photo got them (`lin_cpu`): the Camera Matching look (the engine
/// puts it on the source), the camera's local tone gain at the pixel's place, the white balance. Each `None`: the
/// picture didn't get it.
#[derive(Default)]
pub struct FillLight<'a> {
    pub look: Option<crate::camera_look::MatchLook<'a>>,
    pub tone: Option<crate::local_tone::Gains<'a>>,
    /// Linear Rec.2020 ([`crate::local::wb_matrix_for`]).
    pub wb: Option<[[f32; 3]; 3]>,
}

/// [`apply`] on a picture that got `light` before the retouching stage.
pub fn apply_lit(img: &mut Rgb32f, spots: &[Spot], frame: &Frame, ppl: f64, method: HealMethod, light: &FillLight<'_>) {
    apply_around(img, spots, frame, ppl, method, None, light, &|_| None);
}

/// The photo around the output, past its edge: what a crop leaves out ([`around`]).
pub struct Around {
    /// Its top-left pixel in the whole output's pixels (left of or above the output's where it reaches past it).
    pub at: (i64, i64),
    pub img: Rgb32f,
    /// Whether each of its pixels shows the photo (not the blank canvas past it).
    pub shows: Vec<bool>,
}

impl Around {
    /// Its pixel at (`x`, `y`) of the whole output, where that shows the photo.
    fn get(&self, x: i64, y: i64) -> Option<[f32; 3]> {
        let (ax, ay) = (usize::try_from(x - self.at.0).ok()?, usize::try_from(y - self.at.1).ok()?);
        let i = (ax < self.img.width && ay < self.img.height).then(|| ay * self.img.width + ax)?;
        self.shows.get(i).copied()?.then(|| self.img.get(ax, ay))
    }
}

/// The photo over `r` (x0, y0, x1, y1 in `p`'s whole output's pixels; it reaches past the output) at the retouching
/// stage, for a spot by the output's edge: where a crop leaves the photo out, the spot works on it there instead of on a
/// mirror of what the crop shows. `None` when nothing of `r` past the output shows the photo, under Generative Expand
/// (past the photo is its fill) and past [`MIRROR_MAX`] pixels.
pub fn around(src: PixelView<'_>, info: &crate::SourceInfo, p: &crate::Plan<'_>, r: [i64; 4]) -> Option<Around> {
    let (w, h) = (r[2].checked_sub(r[0])?, r[3].checked_sub(r[1])?);
    if p.full_frame.0.expands() || w < 1 || h < 1 || w.checked_mul(h)? > MIRROR_MAX {
        return None;
    }
    let (img, shows) = crate::around_crop(src, info, p, r)?;
    Some(Around { at: (r[0], r[1]), img, shows })
}

/// [`apply_lit`] with the photo past the output's edge: `around` gives it over a rectangle of the whole output's pixels
/// (asked only for a spot whose work reaches past the output, see [`Around`]).
///
/// `black` is given for an image that keeps signed sensor noise until colour noise reduction (process V20,
/// [`crate::Plan::signed_nr`]): its noise at black ([`crate::black_noise`]). The spots then keep the sign of what they
/// copy, so a spot in a deep shadow averages like the shadow around it instead of carrying noise clamped to black.
#[allow(clippy::too_many_arguments)]
pub fn apply_around(
    img: &mut Rgb32f,
    spots: &[Spot],
    frame: &Frame,
    ppl: f64,
    method: HealMethod,
    black: Option<f32>,
    light: &FillLight<'_>,
    around: &dyn Fn([i64; 4]) -> Option<Around>,
) {
    if spots.is_empty() {
        return;
    }
    let (w, h) = (img.width, img.height);
    let to_norm = frame.out_to_norm(w, h);
    // the picture's edges in `img`'s pixels: a window of a larger output mirrors at the output's, not its own
    let (lo, size) = match frame.view {
        Some(v) => ((-(v.x as i64), -(v.y as i64)), (v.full_w as usize, v.full_h as usize)),
        None => ((0, 0), (w, h)),
    };
    for spot in spots {
        // (a spot that shows nothing changes nothing)
        let Some(lay) = layout(spot, frame, w, h, ppl).filter(|l| l.opacity > 0.0) else { continue };
        // whole pixels: a patch read between pixels is a blend of four, with half the photo's grain or less (a Heal's
        // was 0.57 of the grain around it at the median on `remove_eval`)
        let offset = lay.offset.unwrap_or_else(|| auto_source(img, &lay.pts, lay.r));
        let offset = (offset.0.round(), offset.1.round());
        let [x0, y0, x1, y1] = lay.whole;
        let plain = Mirror { origin: (0, 0), lo, size, img: (w, h), around: None };
        if x0 >= 0 && y0 >= 0 && x1 <= w as i64 && y1 <= h as i64 {
            retouch(img, spot, &lay, offset, &plain, &to_norm, method, black, light);
            continue;
        }
        // On or past the image's edge: the spot works on its surroundings mirrored past the edge, so a fill, a heal's
        // match and a synthesis see the photo on every side of the stroke (the stroke is mirrored with them), and what
        // lands in the image is kept. Without it a synthesis at the edge had context on one side only (a lighter or
        // darker disc in a corner), a patch read past the edge smeared the edge's pixels in, and the match met nothing.
        // (a spot too big to copy is cut to the image, as it used to be)
        let Some([ox, oy, ox1, oy1]) = mirror_rect(spot, &lay, offset) else {
            retouch(img, spot, &lay, offset, &plain, &to_norm, method, black, light);
            continue;
        };
        let (ww, wh) = ((ox1 - ox) as usize, (oy1 - oy) as usize);
        // (past the whole output: the photo a crop leaves out, where there is some)
        let whole = [ox - lo.0, oy - lo.1, ox1 - lo.0, oy1 - lo.1];
        let past = whole[0] < 0 || whole[1] < 0 || whole[2] > size.0 as i64 || whole[3] > size.1 as i64;
        let photo = if past { around(whole) } else { None };
        let mirror = Mirror { origin: (ox, oy), lo, size, img: (w, h), around: photo.as_ref() };
        let mut work = Rgb32f::from_fn(ww, wh, |x, y| {
            mirror.real(x, y).unwrap_or_else(|| {
                let (px, py) = mirror.pixel(x, y);
                img.get(px, py)
            })
        });
        let local = SpotLayout { bx: (x0 - ox) as usize, by: (y0 - oy) as usize, bw: (x1 - x0) as usize, bh: (y1 - y0) as usize, ..lay.clone() };
        retouch(&mut work, spot, &local, offset, &mirror, &to_norm, method, black, light);
        for y in lay.by..lay.by + lay.bh {
            for x in lay.bx..lay.bx + lay.bw {
                let (wx, wy) = (x as i64 - ox, y as i64 - oy);
                if wx >= 0 && wy >= 0 && (wx as usize) < ww && (wy as usize) < wh {
                    img.set(x, y, work.get(wx as usize, wy as usize));
                }
            }
        }
    }
}

/// How the pixels a spot works on sit in the image: work pixel (x, y) is image pixel `origin + (x, y)`, and one past
/// the picture (`size` pixels from `lo`, in the image's pixels: a window's picture is the whole output) is the photo
/// there when `around` shows it, else the picture's pixel mirrored back into it.
struct Mirror<'a> {
    origin: (i64, i64),
    lo: (i64, i64),
    size: (usize, usize),
    /// The image's size.
    img: (usize, usize),
    around: Option<&'a Around>,
}

impl Mirror<'_> {
    /// Work pixel (`x`, `y`)'s photo past the picture, where `around` shows it.
    fn real(&self, x: usize, y: usize) -> Option<[f32; 3]> {
        let a = self.around?;
        if self.inside(x, y) {
            return None;
        }
        a.get(self.origin.0 + x as i64 - self.lo.0, self.origin.1 + y as i64 - self.lo.1)
    }

    /// Pixel index `i` folded into `lo..lo + n` by mirroring at the edges (…, 1, 0 | 0, 1, …, n − 1 | n − 1, …).
    fn fold(i: i64, lo: i64, n: usize) -> i64 {
        let n = n.max(1) as i64;
        let t = (i - lo).rem_euclid(2 * n);
        lo + if t >= n { 2 * n - 1 - t } else { t }
    }

    /// Coordinate `v` (pixel centres at `k + 0.5`) folded into `lo..=lo + n` the same way.
    fn fold_f(v: f32, lo: i64, n: usize) -> f32 {
        let (lo, n) = (lo as f32, n.max(1) as f32);
        let t = (v - lo).rem_euclid(2.0 * n);
        lo + if t > n { 2.0 * n - t } else { t }
    }

    /// The image position (pixel centre) of work pixel (`x`, `y`): folded into the picture, unless it is the photo
    /// past it ([`Mirror::real`]).
    fn place(&self, x: usize, y: usize) -> (f32, f32) {
        let (px, py) = ((self.origin.0 + x as i64) as f32 + 0.5, (self.origin.1 + y as i64) as f32 + 0.5);
        if self.real(x, y).is_some() {
            return (px, py);
        }
        (Self::fold_f(px, self.lo.0, self.size.0), Self::fold_f(py, self.lo.1, self.size.1))
    }

    /// The image pixel work pixel (`x`, `y`) folds onto (held to the image).
    fn pixel(&self, x: usize, y: usize) -> (usize, usize) {
        let fx = Self::fold(self.origin.0 + x as i64, self.lo.0, self.size.0);
        let fy = Self::fold(self.origin.1 + y as i64, self.lo.1, self.size.1);
        (fx.clamp(0, self.img.0.max(1) as i64 - 1) as usize, fy.clamp(0, self.img.1.max(1) as i64 - 1) as usize)
    }

    /// Whether work pixel (`x`, `y`) is in the picture (not a mirrored one).
    fn inside(&self, x: usize, y: usize) -> bool {
        let (px, py) = (self.origin.0 + x as i64 - self.lo.0, self.origin.1 + y as i64 - self.lo.1);
        px >= 0 && py >= 0 && px < self.size.0 as i64 && py < self.size.1 as i64
    }
}

/// Most pixels a spot past the picture's edge copies to work on ([`mirror_rect`]).
const MIRROR_MAX: i64 = 16_000_000;

/// The pixels a spot past the picture's edge works on (x0, y0, x1, y1, in the image's pixels): its whole box, what Remove's
/// synthesis reads around it (two radii of the hole it fills and a patch, [`crate::inpaint::fill`]) and the source patch
/// (a patch more, which holds the bilinear taps and the synthesis' seed). `None` past [`MIRROR_MAX`] pixels.
fn mirror_rect(spot: &Spot, lay: &SpotLayout, offset: (f32, f32)) -> Option<[i64; 4]> {
    let [x0, y0, x1, y1] = lay.whole.map(|v| v as f64);
    let synth = if spot.mode == SpotMode::Remove {
        // (a tapped object's hole is at most its box)
        let fill_r =
            if spot.shape.is_some() { f64::from(lay.r).max(((x1 - x0) * (y1 - y0) / std::f64::consts::PI).sqrt()) } else { f64::from(lay.r) };
        (2.0 * fill_r).ceil() + 5.0
    } else {
        0.0
    };
    let (dx, dy) = (f64::from(offset.0), f64::from(offset.1));
    let rect = [
        (x0 - synth).min((x0 + dx).floor() - 4.0),
        (y0 - synth).min((y0 + dy).floor() - 4.0),
        (x1 + synth).max((x1 + dx).ceil() + 4.0),
        (y1 + synth).max((y1 + dy).ceil() + 4.0),
    ];
    let (w, h) = (rect[2] - rect[0], rect[3] - rect[1]);
    (rect.iter().all(|v| v.is_finite()) && w >= 1.0 && h >= 1.0 && w * h <= MIRROR_MAX as f64).then(|| rect.map(|v| v as i64))
}

/// One spot on `img`, over the layout's box (in `img`'s pixels; `at` says where they are in the image): the stroke's (or
/// the tapped object's) feathered alpha, the source patch, the fill (synthesized, rebuilt or the stored AI one), the match
/// to the photo along the edge, and the blend. `black`: see [`apply_around`].
#[allow(clippy::too_many_arguments)]
fn retouch(
    img: &mut Rgb32f,
    spot: &Spot,
    lay: &SpotLayout,
    offset: (f32, f32),
    at: &Mirror,
    to_norm: &Affine,
    method: HealMethod,
    black: Option<f32>,
    light: &FillLight<'_>,
) {
    let SpotLayout { r, ref pts, bx: bx0, by: by0, bw, bh, inner, outer, opacity, fill, .. } = *lay;
    // alpha of the stroke and source patch in the box
    let mut alpha = vec![0.0f32; bw * bh];
    let remove = spot.mode == SpotMode::Remove;
    let mut hole = vec![false; if remove { bw * bh } else { 0 }];
    let mut src = vec![[0.0f32; 3]; bw * bh];
    let mut tgt = vec![[0.0f32; 3]; bw * bh];
    // each pixel's distance to the stroke, which only the pinned heal reads (empty otherwise)
    let pinned_heal = method == HealMethod::Pinned && matches!(spot.mode, SpotMode::Remove | SpotMode::Heal) && pinned::fits(bw, bh);
    let mut dist = Vec::with_capacity(if pinned_heal { bw * bh } else { 0 });
    // Tap to Remove: the object's own shape is the area, so the distance is to it, not to a path
    // (and the fill is synthesized at the scale of the hole it leaves: a big object is not a small spot)
    let mut fill_r = r;
    let shape_dist = match &spot.shape {
        Some(seg) => {
            // (a damaged shape selects nothing)
            let Some(grid) = crate::masks::SegGrid::new(seg) else { return };
            let mut count = 0usize;
            let inside: Vec<bool> = (0..bw * bh)
                .map(|i| {
                    let (x, y) = (bx0 + i % bw, by0 + i / bw);
                    let (px, py) = at.place(x, y);
                    let n = to_norm.apply(Point::new(f64::from(px), f64::from(py)));
                    let on = grid.contains(n) && grid.logit(n) > 0.0;
                    count += usize::from(on && at.inside(x, y));
                    on
                })
                .collect();
            fill_r = fill_r.max((count as f32 / std::f32::consts::PI).sqrt());
            Some(distance_to_inside(bw, bh, &inside))
        }
        None => None,
    };
    for y in 0..bh {
        for x in 0..bw {
            let (px, py) = ((bx0 + x) as f32 + 0.5, (by0 + y) as f32 + 0.5);
            let d = match &shape_dist {
                Some(sd) => sd.get(y * bw + x).copied().unwrap_or(f32::MAX),
                None => dist_to_path(pts, at.place(bx0 + x, by0 + y)),
            };
            alpha[y * bw + x] = (1.0 - smooth(inner, outer, d)) * opacity;
            if pinned_heal {
                dist.push(d);
            }
            // (the feather past the brush is synthesized too, and blended)
            if let Some(m) = hole.get_mut(y * bw + x) {
                *m = d < outer;
            }
            src[y * bw + x] = img.sample_bilinear(px + offset.0, py + offset.1);
            tgt[y * bw + x] = img.get(bx0 + x, by0 + y);
        }
    }
    if fill {
        fill_box(&mut src, &tgt, &alpha, bw, bh);
    }
    // AI Remove: the stored fill, matched to the photo along its edge below like a heal
    let baked = if remove {
        spot.fill.as_ref().and_then(|f| {
            sample_fill(
                f,
                |i| {
                    let (x, y) = (bx0 + i % bw, by0 + i / bw);
                    let (px, py) = at.place(x, y);
                    (at.pixel(x, y), to_norm.apply(Point::new(f64::from(px), f64::from(py))))
                },
                &tgt,
                light,
            )
        })
    } else {
        None
    };
    let model_fill = baked.is_some();
    // Remove: synthesize; the seed follows the spot, so a fill doesn't change when others do
    let seed = spot.points.first().map_or(0, |p| p.x.to_bits() ^ p.y.to_bits().rotate_left(32));
    let synthesize = if black.is_some() { crate::inpaint::fill_signed } else { crate::inpaint::fill };
    let filled = match baked {
        // the model's fill gives the structure, the synthesized one the photo's grain and fine texture
        Some(ai) => Some(match synthesize(img, bx0, by0, bw, bh, &hole, fill_r, offset, seed) {
            Some(pm) => with_detail(ai, pm, bw, bh, (r * DETAIL).max(1.0)),
            None => ai,
        }),
        None if remove => synthesize(img, bx0, by0, bw, bh, &hole, fill_r, offset, seed),
        None => None,
    };
    // A fill synthesized from around the stroke already continues what is there; the others (a heal's patch, a
    // model's picture, the patch a failed synthesis falls back to) come from elsewhere and are matched to the
    // photo along the edge of the area they cover. Clone stays as copied.
    let from_elsewhere = model_fill || filled.is_none();
    if let Some(f) = filled {
        src = f;
    }
    if from_elsewhere && matches!(spot.mode, SpotMode::Remove | SpotMode::Heal) {
        // From V15 a heal's patch from the photo (not a model's picture) is pinned to the photo on the spot's edge with
        // its fine detail matched to its surroundings ([`pinned`]); a box too big for its working memory, and every
        // earlier process, keep this fork's edge match. (The pinned heal's edge is where the feather ends.)
        let log = black.map_or(pinned::LogSpace::Floor, pinned::LogSpace::signed);
        let healed = if pinned_heal && !model_fill {
            pinned::heal(&pinned::Patch { w: bw, h: bh, src: &src, tgt: &tgt, dist: &dist, r: outer, log })
        } else {
            None
        };
        match healed {
            Some(healed) => src = healed,
            None => {
                boundary_match(&mut src, &tgt, &alpha, (bw, bh), r, !model_fill);
            }
        }
    }
    for y in 0..bh {
        for x in 0..bw {
            let i = y * bw + x;
            let a = alpha[i];
            if a <= 0.0 {
                continue;
            }
            let v = src[i];
            let t = tgt[i];
            let o = [t[0] + (v[0] - t[0]) * a, t[1] + (v[1] - t[1]) * a, t[2] + (v[2] - t[2]) * a];
            img.set(bx0 + x, by0 + y, if black.is_some() { o } else { o.map(|c| c.max(0.0)) });
        }
    }
}

/// Context AI Remove gives the model on every side of a spot's box, in box long sides. Less makes
/// the hole a big part of what the model sees, and in a crowd it paints another person into it
/// (checked on CC0 beach photos: 0.25 and 0.5 did, 1.5 and 2 didn't); more costs resolution.
const CONTEXT: f64 = 1.5;
/// Below this scale (in spot radii) a baked fill keeps the model's picture; above it, the grain
/// and fine texture come from the fill synthesized from the photo, which the model (at 512 × 512
/// over an area larger than the spot) smooths away.
const DETAIL: f32 = 0.1;

/// `ai`'s broad structure with `pm`'s fine detail (both `bw × bh`): `blur(ai) + pm − blur(pm)`.
fn with_detail(ai: Vec<[f32; 3]>, pm: Vec<[f32; 3]>, bw: usize, bh: usize, sigma: f32) -> Vec<[f32; 3]> {
    let (ai, pm) = (Rgb32f { width: bw, height: bh, data: ai }, Rgb32f { width: bw, height: bh, data: pm });
    let (al, pl) = (lightcraft_raster::blur::gaussian(&ai, sigma), lightcraft_raster::blur::gaussian(&pm, sigma));
    al.data.iter().zip(&pm.data).zip(&pl.data).map(|((a, p), l)| std::array::from_fn(|c| a[c] + p[c] - l[c])).collect()
}

/// A stored AI fill over a box of pixels (`tgt`, the photo there): `tgt` where the fill doesn't reach; `None` when the
/// fill is damaged. `at(i)` gives box pixel `i`'s output pixel and its normalized place. A fill in the plain light gets
/// `light` as the photo did: the look on its pixels (the engine's source got it before the resample), then at each output
/// pixel the local tone gain and the white balance ([`crate::local::white_balance`]: the matrix, then a floor at 0).
fn sample_fill(f: &SpotFill, at: impl Fn(usize) -> ((usize, usize), Point), tgt: &[[f32; 3]], light: &FillLight<'_>) -> Option<Vec<[f32; 3]>> {
    let r = f.bounds()?;
    let mut px = f.pixels()?;
    if let Some(look) = light.look.as_ref().filter(|_| f.plain) {
        px.iter_mut().for_each(|p| *p = look.apply(*p));
    }
    let img = Rgb32f { width: f.w as usize, height: f.h as usize, data: px };
    let (fw, fh) = (img.width as f64, img.height as f64);
    let (sx, sy) = (fw / (r[2] - r[0]), fh / (r[3] - r[1]));
    let out = tgt
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let ((ox, oy), n) = at(i);
            let (x, y) = ((n.x - r[0]) * sx, (n.y - r[1]) * sy);
            if !((0.0..=fw).contains(&x) && (0.0..=fh).contains(&y)) {
                return *t;
            }
            let c = img.sample_bilinear(x as f32, y as f32);
            if !f.plain {
                return c;
            }
            let c = match light.tone.as_ref().and_then(|g| g.at(ox, oy, c)) {
                Some(g) => c.map(|v| v * g),
                None => c,
            };
            let c = match &light.wb {
                Some(m) => std::array::from_fn(|i| m[i][0] * c[0] + m[i][1] * c[1] + m[i][2] * c[2]),
                None => c,
            };
            c.map(|v| v.max(0.0))
        })
        .collect();
    Some(out)
}

/// Longest side of the area around a stroke that AI Remove renders for the model (it sees 512 ×
/// 512 pixels; a little more keeps the photo around the stroke sharp in the stored fill).
const ERASE_RENDER: f64 = 1024.0;
/// Longest side of a stored fill (the model's own resolution).
const ERASE_STORE: usize = 512;

/// What AI Remove gives the model for one spot, and what it needs to store the answer.
pub struct EraseInput {
    /// The area around the stroke, display-encoded (`(v / scale)^(1/2.2)`, 0..=1) for the model.
    pub image: Rgb32f,
    /// The pixels to fill (the stroke), one per pixel of `image`.
    pub hole: Vec<bool>,
    /// That area at the retouching stage, linear, in the plain light (no look, local tone map, white balance, Defringe
    /// or red eye), earlier spots applied.
    lin: Rgb32f,
    scale: f32,
    /// The area, normalized `[x0, y0, x1, y1]`.
    rect: [f64; 4],
    /// The spot's box in `image` (what the spot renders over): x0, y0, x1, y1.
    keep: [usize; 4],
    /// The area's longest side in pixels of the source it was rendered from.
    pub native: f64,
}

/// The input AI Remove needs for spot `index` of `s` on `src`: the stroke and the photo around
/// it (the stroke's box and [`CONTEXT`] times its long side on every side, at most 2:1), rendered to
/// the retouching stage with the spots before this one, at the source's resolution up to 1024
/// pixels. `src` is the photo's plain decode with its Denoise (the engine's caller gives it, without the Camera
/// Matching look), and the stages before the retouching run without the per-pixel edits (no camera local tone map,
/// the camera's white, no Defringe; red eye, which follows the spots, is left out too), so the same stroke gets the
/// same input whatever the profile and the sliders say, and the fill is stored in that light ([`SpotFill::plain`]).
/// The earlier spots (part of the retouch) stay. `None` for a spot without points or outside the image.
pub fn erase_input<'a>(src: impl Into<PixelView<'a>>, info: &crate::SourceInfo, s: &DevelopSettings, index: usize) -> Option<EraseInput> {
    let src: PixelView<'a> = src.into();
    let spot = s.spots.get(index)?;
    let frame = crate::frame_for(src, info, s, false);
    let (ow, oh) = (frame.ow, frame.oh);
    let r = (spot.size * ow.max(oh)).max(1.0);
    let pts: Vec<(f64, f64)> = spot.points.iter().map(|p| (p.x * ow, p.y * oh)).collect();
    if pts.is_empty() || !pts.iter().all(|p| p.0.is_finite() && p.1.is_finite()) || !r.is_finite() {
        return None;
    }
    // the spot's box as `apply` paints it (the stroke and a radius around it), in the image
    let fold = |f: fn(f64, f64) -> f64, init: f64, k: fn(&(f64, f64)) -> f64| pts.iter().map(k).fold(init, f);
    let bx = [
        fold(f64::min, f64::MAX, |p| p.0) - 2.0 * r,
        fold(f64::min, f64::MAX, |p| p.1) - 2.0 * r,
        fold(f64::max, f64::MIN, |p| p.0) + 2.0 * r,
        fold(f64::max, f64::MIN, |p| p.1) + 2.0 * r,
    ];
    let bx = [bx[0].max(0.0), bx[1].max(0.0), bx[2].min(ow), bx[3].min(oh)];
    if bx[2] - bx[0] < 1.0 || bx[3] - bx[1] < 1.0 {
        return None;
    }
    // context on every side, then no flatter than 2:1
    let m = CONTEXT * (bx[2] - bx[0]).max(bx[3] - bx[1]);
    let (mut cw, mut ch) = (bx[2] - bx[0] + 2.0 * m, bx[3] - bx[1] + 2.0 * m);
    cw = cw.max(ch / 2.0).min(ow);
    ch = ch.max(cw / 2.0).min(oh);
    let (cx, cy) = ((bx[0] + bx[2]) / 2.0, (bx[1] + bx[3]) / 2.0);
    let x0 = (cx - cw / 2.0).clamp(0.0, ow - cw);
    let y0 = (cy - ch / 2.0).clamp(0.0, oh - ch);
    let rect = [x0 / ow, y0 / oh, (x0 + cw) / ow, (y0 + ch) / oh];
    // render the area alone: a crop of exactly it, no flips, the spots before this one, none of the user's light
    let mut area = s.clone();
    area.crop.geometry = CropGeometry { rect: Rect { x0: rect[0], y0: rect[1], x1: rect[2], y1: rect[3] }, angle: 0.0 };
    (area.crop.flip_h, area.crop.flip_v) = (false, false);
    area.spots.truncate(index);
    area.wb = lightcraft_develop::WhiteBalance::default();
    (area.optics.defringe_purple_amount, area.optics.defringe_green_amount) = (0.0, 0.0);
    area.red_eye.clear();
    // (nor the lift an HDR render gives the Deblur areas of a photo without HDR data: the picture here is the plain one)
    area.hdr = lightcraft_develop::Hdr::default();
    // (nor the look a render would put on an earlier fill stored in the plain light: the picture here has none)
    area.profile.id = "lc.color".into();
    area.profile.camera_local_tone = false;
    let native = cw.max(ch);
    let side = native.min(ERASE_RENDER).round().max(1.0) as usize;
    let p = crate::plan(src, info, &area, &crate::RenderRequest::fit(side, side));
    let mut lin = p.frame.sample(src, p.w, p.h);
    // (samples that keep their sign are floored at black where they are used: the model's picture and the stored fill)
    crate::lin_cpu(&mut lin, info, &p, crate::black_noise(src, info, &p));
    let (w, h) = (lin.width, lin.height);
    let (kx, ky) = (cw / w as f64, ch / h as f64);
    // the stroke and its feather past the brush ([`edge_radii`]), half a pixel wider so its edge is filled too
    let outer = f64::from(edge_radii(spot.mode, r as f32, spot.feather).1);
    let reach = (outer + 0.5 * kx.max(ky)) as f32;
    let pts32: Vec<(f32, f32)> = pts.iter().map(|p| (p.0 as f32, p.1 as f32)).collect();
    let hole: Vec<bool> = match &spot.shape {
        // Tap to Remove: the object's shape, widened by the spot's reach
        Some(seg) => {
            let grid = crate::masks::SegGrid::new(seg)?;
            let inside: Vec<bool> = (0..w * h)
                .map(|i| {
                    let n = Point::new((x0 + ((i % w) as f64 + 0.5) * kx) / ow, (y0 + ((i / w) as f64 + 0.5) * ky) / oh);
                    grid.contains(n) && grid.logit(n) > 0.0
                })
                .collect();
            let dist = distance_to_inside(w, h, &inside);
            dist.iter().map(|d| (*d as f64) * kx.max(ky) < f64::from(reach)).collect()
        }
        None => (0..w * h)
            .map(|i| dist_to_path(&pts32, ((x0 + ((i % w) as f64 + 0.5) * kx) as f32, (y0 + ((i / w) as f64 + 0.5) * ky) as f32)) < reach)
            .collect(),
    };
    // exposure for the model: the area's bright end (99th percentile) near white
    let mut bright: Vec<f32> = lin.data.iter().map(|p| p[0].max(p[1]).max(p[2])).filter(|v| v.is_finite()).collect();
    let at = (bright.len() * 99 / 100).min(bright.len().saturating_sub(1));
    let scale = if bright.is_empty() { 1.0 } else { *bright.select_nth_unstable_by(at, f32::total_cmp).1 }.max(1e-4);
    let image = lin.map(|p| p.map(|v| (v / scale).clamp(0.0, 1.0).powf(1.0 / 2.2)));
    let px = |v: f64, k: f64, n: usize| ((v / k).max(0.0) as usize).min(n);
    let keep = [px(bx[0] - x0, kx, w), px(bx[1] - y0, ky, h), px((bx[2] - x0) / kx + 0.999, 1.0, w), px((bx[3] - y0) / ky + 0.999, 1.0, h)];
    (keep[2] > keep[0] && keep[3] > keep[1]).then_some(EraseInput { image, hole, lin, scale, rect, keep, native })
}

impl EraseInput {
    /// The spot's fill from the model's answer `filled` (the same size as [`Self::image`], display
    /// encoded): its pixels in the stroke, the photo's around it, over the spot's box at no more
    /// than 512 pixels a side. `None` when `filled` doesn't match.
    pub fn finish(&self, filled: &Rgb32f) -> Option<SpotFill> {
        let (w, h) = (self.image.width, self.image.height);
        if filled.width != w || filled.height != h || filled.data.len() != w * h {
            return None;
        }
        let [x0, y0, x1, y1] = self.keep;
        let boxed = Rgb32f::from_fn(x1 - x0, y1 - y0, |x, y| {
            let (x, y) = (x0 + x, y0 + y);
            if self.hole.get(y * w + x).copied().unwrap_or(false) {
                filled.get(x, y).map(|e| self.scale * e.clamp(0.0, 1.0).powf(2.2))
            } else {
                self.lin.get(x, y)
            }
        });
        let small = fit(&boxed, ERASE_STORE, ERASE_STORE, Filter::Mitchell);
        let [r0, r1, r2, r3] = self.rect;
        let (nx, ny) = ((r2 - r0) / w as f64, (r3 - r1) / h as f64);
        let rect = [r0 + x0 as f64 * nx, r1 + y0 as f64 * ny, r0 + x1 as f64 * nx, r1 + y1 as f64 * ny];
        let px: Vec<[f32; 3]> = small.data.iter().map(|p| p.map(|v| v.max(0.0))).collect();
        SpotFill::from_linear(small.width, small.height, rect, &px).map(|f| SpotFill { plain: true, ..f })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn hard_edge_spots_at_zero_opacity_leave_every_pixel_unchanged() {
        for mode in [SpotMode::Clone, SpotMode::Heal, SpotMode::Remove, SpotMode::Fill] {
            for (cx, cy) in [(32.5, 24.5), (0.5, 0.5)] {
                let original = Rgb32f::from_fn(64, 48, |x, y| [0.2 + x as f32 / 128.0, 0.3 + y as f32 / 128.0, 0.4]);
                let mut img = original.clone();
                let frame = Frame::new(64, 48, &DevelopSettings::default(), true);
                let spot = Spot {
                    mode,
                    points: vec![Point::new(cx / 64.0, cy / 48.0)],
                    size: 5.0 / 64.0,
                    feather: 0.0,
                    opacity: 0.0,
                    source_offset: Some(Point::new(8.0 / 64.0, 0.0)),
                    fill: None,
                    shape: None,
                };
                apply(&mut img, &[spot], &frame, frame.px_per_long(64), HealMethod::Averaged);
                for (i, (actual, expected)) in img.data.iter().zip(&original.data).enumerate() {
                    assert_eq!(actual, expected, "zero-opacity {mode:?} at ({cx}, {cy}), pixel {i}");
                }
            }
        }
    }

    #[test]
    fn hard_edge_clone_copies_inside_and_preserves_pixels_on_the_radius() {
        for (w, h, cx, cy, radius) in [(64, 48, 32.5, 24.5, 5.0), (128, 96, 64.5, 48.5, 10.0)] {
            let original = Rgb32f::from_fn(w, h, |x, y| [0.2 + x as f32 / w as f32, y as f32 / h as f32, 0.4]);
            let mut img = original.clone();
            let frame = Frame::new(w, h, &DevelopSettings::default(), true);
            let spot = Spot {
                mode: SpotMode::Clone,
                points: vec![Point::new(cx / w as f64, cy / h as f64)],
                size: radius / w as f64,
                feather: 0.0,
                opacity: 100.0,
                source_offset: Some(Point::new(0.125, 0.0)),
                fill: None,
                shape: None,
            };
            apply(&mut img, &[spot], &frame, frame.px_per_long(w), HealMethod::Averaged);
            let (x, y) = (cx as usize, cy as usize);
            assert_eq!(img.get(x, y), original.get(x + w / 8, y), "inside copies the source at {w}px");
            assert_eq!(img.get(x + radius as usize, y), original.get(x + radius as usize, y), "radius stays unchanged at {w}px");
            assert!(img.data.iter().flatten().all(|v| v.is_finite()));
        }
    }

    /// A Heal or Remove with a soft edge replaces everything under the brush: the feather blends past it. (At feather 100
    /// the photo was mixed back from a fifth of the radius out, and a ring of the removed object showed.)
    #[test]
    fn a_feathered_heal_leaves_nothing_of_what_it_covers() {
        let (w, h, r) = (160usize, 120usize, 12.0f32);
        for mode in [SpotMode::Heal, SpotMode::Remove] {
            let mut img = Rgb32f::from_fn(w, h, |_, _| [0.3; 3]);
            // a dark disc filling most of the brush
            for y in 0..h {
                for x in 0..w {
                    if ((x as f32 + 0.5 - 80.0).powi(2) + (y as f32 + 0.5 - 60.0).powi(2)).sqrt() < 0.9 * r {
                        img.set(x, y, [0.02; 3]);
                    }
                }
            }
            let frame = Frame::new(w, h, &DevelopSettings::default(), true);
            let spot = Spot {
                mode,
                points: vec![Point::new(80.0 / w as f64, 60.0 / h as f64)],
                size: f64::from(r) / w as f64,
                feather: 100.0,
                source_offset: Some(Point::new(40.0 / w as f64, 0.0)),
                ..Default::default()
            };
            apply(&mut img, &[spot], &frame, frame.px_per_long(w), HealMethod::Averaged);
            let worst = (0..w * h)
                .filter(|i| ((i % w) as f32 + 0.5 - 80.0).hypot((i / w) as f32 + 0.5 - 60.0) < r)
                .map(|i| (img.data[i][1] - 0.3).abs())
                .fold(0.0f32, f32::max);
            assert!(worst < 0.02, "{mode:?}: a pixel under the brush is {worst} off the background");
        }
    }

    /// A spot by the edge of a crop works on the photo the crop leaves out, not on a mirror of what the crop shows: its
    /// pixels in the crop are those of the same spot on the uncropped photo. (Mirrored, a Heal there was up to 0.19 off,
    /// a Remove 0.06.)
    #[test]
    fn a_spot_by_a_crops_edge_uses_the_photo_past_it() {
        let src = Rgb32f::from_fn(400, 300, |x, y| {
            let (fx, fy) = (x as f32, y as f32);
            [0.2 + 0.5 * fx / 400.0 + 0.1 * (fy * 0.7).sin(), 0.3 + 0.2 * (fx * 0.31).sin(), 0.25 + 0.15 * ((fx + fy) * 0.13).cos()]
        });
        let info = crate::SourceInfo::default();
        let lin = |s: &DevelopSettings, w: usize, h: usize, around: bool| {
            let p = crate::plan(&src, &info, s, &crate::RenderRequest::fit(w, h));
            let mut img = p.frame.sample(&src, p.w, p.h);
            crate::lin_cpu_around(&mut img, &info, &p, around.then_some(PixelView::F32(&src)), None);
            img
        };
        for mode in [SpotMode::Heal, SpotMode::Remove] {
            let mut s = DevelopSettings::default();
            let spot = Spot {
                mode,
                points: vec![Point::new(0.255, 0.5)],
                size: 0.03,
                feather: 50.0,
                source_offset: Some(Point::new(0.02, 0.15)),
                ..Default::default()
            };
            s.spots.push(spot);
            let whole = lin(&s, 400, 300, true);
            s.crop.geometry.rect = Rect::new(0.25, 0.25, 0.75, 0.75);
            let worst = |around: bool| {
                let cropped = lin(&s, 200, 150, around);
                assert_eq!((cropped.width, cropped.height), (200, 150));
                let mut worst = 0f32;
                for y in 35..115 {
                    for x in 0..40 {
                        let (a, b) = (cropped.get(x, y), whole.get(x + 100, y + 75));
                        worst = (0..3).map(|k| (a[k] - b[k]).abs()).fold(worst, f32::max);
                    }
                }
                worst
            };
            let (now, mirrored) = (worst(true), worst(false));
            assert!(now < 1e-3, "{mode:?}: {now} off the uncropped photo's spot");
            assert!(mirrored > 20.0 * now.max(1e-4), "{mode:?}: the mirror was {mirrored} off, the photo {now}");
        }
    }

    /// A spot on the picture's edge gets sources from the picture, scored on the part of it the picture holds. (It got
    /// none, and its patch came from a fixed place past the right edge.)
    #[test]
    fn a_spot_on_the_edge_finds_a_source_in_the_picture() {
        let img = Rgb32f::from_fn(160, 120, |x, y| [0.2 + x as f32 * 0.002, 0.3 + y as f32 * 0.001, 0.4]);
        for target in [(159.5, 60.0), (0.5, 60.0), (80.0, 0.5), (159.0, 119.0)] {
            let ranked = ranked_sources(&img, &[target], 8.0);
            assert!(!ranked.is_empty(), "no source for a spot at {target:?}");
            let (x, y) = (target.0 + ranked[0].0, target.1 + ranked[0].1);
            assert!((0.0..160.0).contains(&x) && (0.0..120.0).contains(&y), "a source past the picture for {target:?}: {ranked:?}");
        }
    }

    /// A long Heal stroke takes its source where the whole stroke's surroundings match, not the first point's alone: a
    /// wall of stripes with a shadow down its right side and a bright patch left of the shadow's lower half. Scored at
    /// the first point, the wall left of it matched best and the lower half was healed from the bright patch.
    #[test]
    fn a_long_stroke_heals_from_a_source_that_fits_all_along_it() {
        let (w, h) = (200usize, 200usize);
        let blob = |x: f32, y: f32| (140.0..162.0).contains(&x) && (80.0..170.0).contains(&y);
        let img = Rgb32f::from_fn(w, h, |x, y| {
            let (x, y) = (x as f32, y as f32);
            let v = if blob(x, y) {
                0.9
            } else if (172.0..188.0).contains(&x) && (22.0..158.0).contains(&y) {
                0.05
            } else {
                0.3 + 0.1 * (y * 0.7).sin()
            };
            [v, v, v]
        });
        let r = 10.0;
        let pts: Vec<(f32, f32)> = (0..=12).map(|i| (180.0, 30.0 + i as f32 * 10.0)).collect();
        // whether the patch copied to a scored point with offset `d` reads the bright patch
        let reads_blob = |d: (f32, f32)| {
            scored_along(&pts, r).iter().any(|p| {
                let (cx, cy) = (p.0 + d.0, p.1 + d.1);
                (-10..=10).any(|dy| (-10..=10).any(|dx| (dx * dx + dy * dy) as f32 <= r * r && blob(cx + dx as f32, cy + dy as f32)))
            })
        };
        let first = auto_source(&img, &pts[..1], r);
        assert!(reads_blob(first), "the first point alone picks {first:?}, which should read the patch (the test's premise)");
        let along = auto_source(&img, &pts, r);
        assert!(!reads_blob(along), "the stroke heals from {along:?}, which reads the bright patch");
        assert_eq!(scored_along(&pts, r).len(), 13);
        assert_eq!(scored_along(&pts[..1], r), vec![(180.0, 30.0)]);
    }

    /// A source is copied for what is inside it, not only for its rings (card #917: a Heal over a shadow by a portrait's
    /// edge copied the face, whose surroundings fit the wall's). Around the spot the photo is bright on the left and dark
    /// on the right; source A has the same rings but the opposite inside (an object), source B rings a little off and an
    /// inside that continues them. Against the surroundings' mean alone A scored 2.0 and B 2.6.
    #[test]
    fn a_source_whose_inside_does_not_continue_the_surroundings_is_not_copied() {
        let r = 10.0f32;
        let (t, a, b) = ((100.5f32, 100.5f32), (300.5f32, 100.5f32), (100.5f32, 300.5f32));
        let img = Rgb32f::from_fn(400, 400, |x, y| {
            let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
            let near = |c: (f32, f32), k: f32| (x - c.0).hypot(y - c.1) < k * r;
            let v = if near(a, 0.95) {
                if x < a.0 { 0.05 } else { 0.5 }
            } else if near(a, 1.8) {
                if x < a.0 { 0.5 } else { 0.05 }
            } else if near(b, 1.8) {
                if x < b.0 { 0.35 } else { 0.08 }
            } else if near(t, 1.8) {
                if x < t.0 { 0.5 } else { 0.05 }
            } else {
                0.2
            };
            [v, v, v]
        });
        let none = |_: (f32, f32)| false;
        let (sa, sb) = (score(&img, t, a, r, &none), score(&img, t, b, r, &none));
        let (Some(sa), Some(sb)) = (sa, sb) else { panic!("both are scored: {sa:?} {sb:?}") };
        assert!(sb < sa, "the source whose inside continues the surroundings scores {sb}, the object {sa}");
    }

    /// A long stroke never heals from under itself (card #917: a stroke down a shadow by the photo's edge copied the
    /// shadow's lower half over its upper half, and the tone match then lit it up). Here the wall is a column with sky
    /// either side, and the shadow runs down its middle: the only wall that fits is past the stroke's end.
    #[test]
    fn a_long_stroke_does_not_heal_from_under_itself() {
        let (w, h) = (300usize, 420usize);
        let shadow = |x: f32, y: f32| (140.0..160.0).contains(&x) && (50.0..210.0).contains(&y);
        let img = Rgb32f::from_fn(w, h, |x, y| {
            let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
            let v = if shadow(x, y) {
                0.03
            } else if (110.0..190.0).contains(&x) {
                0.3 + 0.02 * (y * 0.9).sin()
            } else {
                0.9
            };
            [v, v, v]
        });
        let r = 15.0;
        let pts: Vec<(f32, f32)> = (0..=14).map(|i| (150.0, 60.0 + i as f32 * 10.0)).collect();
        let d = auto_source(&img, &pts, r);
        let reads_shadow = scored_along(&pts, r).iter().any(|p| {
            (-15..=15).any(|dy| (-15..=15).any(|dx| (dx * dx + dy * dy) as f32 <= r * r && shadow(p.0 + d.0 + dx as f32, p.1 + d.1 + dy as f32)))
        });
        assert!(!reads_shadow, "the stroke heals from {d:?}, under itself");
        assert!(d.1 > 140.0 + 1.9 * r, "the stroke heals from {d:?}, not from the wall past its end");
    }

    /// A Heal from a source that does not fit (most of its edge a dark shadow, the rest a bright lit edge, on a plain wall)
    /// takes the wall's tones with the source's grain. The gain that matched the shadow to the wall was put on the whole
    /// patch and lit it up (card #917: a bright blob; here a mean of 1.64 and up to 4.9 on a wall of 0.3).
    #[test]
    fn a_heal_from_a_source_that_does_not_fit_takes_the_photos_tones() {
        let (w, h) = (240usize, 120usize);
        let grain = |x: usize, y: usize| {
            let k = (x as u32).wrapping_mul(73_856_093) ^ (y as u32).wrapping_mul(19_349_663);
            0.02 * ((k.wrapping_mul(2_654_435_761) >> 16) as f32 / 65_536.0 - 0.5)
        };
        // the source, around (180, 60): dark left of x 182, bright right of 190, a soft step between
        let img = Rgb32f::from_fn(w, h, |x, y| {
            let near = (x as f32 - 180.0).hypot(y as f32 - 60.0) < 40.0;
            let lit = smooth(182.0, 190.0, x as f32);
            let v = if near { 0.03 + (0.8 - 0.03) * lit } else { 0.3 };
            [v + grain(x, y); 3]
        });
        let mut s = DevelopSettings::default();
        s.spots.push(Spot {
            mode: SpotMode::Heal,
            points: vec![Point::new(60.0 / 240.0, 0.5)],
            size: 20.0 / 240.0,
            feather: 0.0,
            source_offset: Some(Point::new(0.5, 0.0)),
            ..Default::default()
        });
        let frame = Frame::new(w, h, &s, true);
        let mut out = img.clone();
        apply(&mut out, &s.spots, &frame, frame.px_per_long(w), HealMethod::Averaged);
        let inside: Vec<f32> = (40..80)
            .flat_map(|y| (40..80).map(move |x| (x, y)))
            .filter(|(x, y)| (*x as f32 + 0.5 - 60.0).hypot(*y as f32 + 0.5 - 60.0) < 19.0)
            .map(|(x, y)| out.get(x, y)[1])
            .collect();
        let mean = inside.iter().sum::<f32>() / inside.len() as f32;
        let most = inside.iter().copied().fold(0.0, f32::max);
        assert!((mean - 0.3).abs() < 0.03 && most < 0.4, "the healed patch: mean {mean}, brightest {most}, on a wall of 0.3");
    }

    /// A Heal copies whole pixels, so its patch keeps the photo's grain: read half a pixel off, it was a blend of two
    /// (0.71 of the grain).
    #[test]
    fn a_heal_keeps_the_photos_grain() {
        let (w, h) = (160usize, 120usize);
        let grain = |x: usize, y: usize| {
            let k = (x as u32).wrapping_mul(73_856_093) ^ (y as u32).wrapping_mul(19_349_663);
            (k.wrapping_mul(2_654_435_761) >> 16) as f32 / 65_536.0 - 0.5
        };
        let img = Rgb32f::from_fn(w, h, |x, y| [0.3 + 0.1 * grain(x, y); 3]);
        let mut s = DevelopSettings::default();
        // the source 40.5 pixels to the right
        let spot = Spot {
            mode: SpotMode::Heal,
            points: vec![Point::new(60.0 / 160.0, 60.0 / 120.0)],
            size: 12.0 / 160.0,
            feather: 0.0,
            source_offset: Some(Point::new(40.5 / 160.0, 0.0)),
            ..Default::default()
        };
        s.spots.push(spot);
        let frame = Frame::new(w, h, &s, true);
        let mut out = img.clone();
        apply(&mut out, &s.spots, &frame, frame.px_per_long(w), HealMethod::Averaged);
        // the grain's strength inside the spot (its middle, away from the edge match) against the photo's
        let std = |im: &Rgb32f| {
            let v: Vec<f32> = (52..68).flat_map(|y| (52..68).map(move |x| (x, y))).map(|(x, y)| im.get(x, y)[1]).collect();
            let m = v.iter().sum::<f32>() / v.len() as f32;
            (v.iter().map(|a| (a - m) * (a - m)).sum::<f32>() / v.len() as f32).sqrt()
        };
        let kept = std(&out) / std(&img);
        assert!(kept > 0.9, "the healed patch has {kept} of the photo's grain");
    }

    /// A Remove on the picture's edge or in its corner continues the photo on every side: it works on the picture
    /// mirrored past the edge, so the synthesis and the match see the photo around the whole stroke. (A corner fill had
    /// context on one side only and came out as a lighter or darker disc.)
    #[test]
    fn a_remove_on_the_edge_continues_the_photo() {
        let (w, h) = (160usize, 120usize);
        let clean = |x: usize, y: usize| {
            let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
            [0.15 + 0.5 * u * u, 0.2 + 0.4 * v, 0.3 + 0.2 * u * v]
        };
        // (the mean error was 0.023, 0.027 and 0.039 before; a fill is copied from elsewhere, so a slope costs something)
        for (cx, cy, ok) in [(0.0, 0.0, 0.01), (-4.0, 30.0, 0.01), (80.0, 120.0, 0.025)] {
            let mut img = Rgb32f::from_fn(w, h, clean);
            let r = 14.0f32;
            for y in 0..h {
                for x in 0..w {
                    if (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy) < 0.8 * r {
                        img.set(x, y, [0.9, 0.05, 0.05]);
                    }
                }
            }
            let frame = Frame::new(w, h, &DevelopSettings::default(), true);
            let spot = Spot {
                points: vec![Point::new(f64::from(cx) / w as f64, f64::from(cy) / h as f64)],
                size: f64::from(r) / w as f64,
                feather: 50.0,
                ..Default::default()
            };
            apply(&mut img, &[spot], &frame, frame.px_per_long(w), HealMethod::Averaged);
            let (mut sum, mut n) = (0.0f32, 0.0f32);
            for y in 0..h {
                for x in 0..w {
                    if (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy) < r {
                        let (a, b) = (img.get(x, y), clean(x, y));
                        sum += (0..3).map(|k| (a[k] - b[k]).abs()).sum::<f32>() / 3.0;
                        n += 1.0;
                    }
                }
            }
            let mean = sum / n.max(1.0);
            assert!(n > 0.0 && mean < ok, "the fill at ({cx}, {cy}) is {mean} off the photo");
        }
    }

    #[test]
    fn remove_erases_a_dot() {
        // flat grey with a gentle gradient and a black dot in the middle
        let mut img = Rgb32f::from_fn(120, 80, |x, _| [0.2 + x as f32 * 0.001; 3]);
        for y in 36..44 {
            for x in 56..64 {
                img.set(x, y, [0.0; 3]);
            }
        }
        let frame = Frame::new(120, 80, &DevelopSettings::default(), true);
        let spot = Spot { points: vec![Point::new(0.5, 0.5)], size: 8.0 / 120.0, feather: 30.0, ..Default::default() };
        apply(&mut img, &[spot], &frame, frame.px_per_long(120), HealMethod::Averaged);
        let c = img.get(60, 40);
        assert!((c[0] - 0.26).abs() < 0.03, "{c:?}");
    }

    /// A spot with a shape (Tap to Remove) fills the object's own outline, not a stroke: an L-shaped
    /// blot is gone, and so is nothing far from it.
    #[test]
    fn a_shape_spot_removes_the_shape_it_has() {
        use lightcraft_develop::SegMask;
        let (w, h) = (160usize, 120usize);
        let blot = |x: usize, y: usize| ((60..70).contains(&x) && (40..80).contains(&y)) || ((60..100).contains(&x) && (70..80).contains(&y));
        let mut img = Rgb32f::from_fn(w, h, |x, _| [0.3 + x as f32 * 0.001; 3]);
        for y in 0..h {
            for x in 0..w {
                if blot(x, y) {
                    img.set(x, y, [0.0; 3]);
                }
            }
        }
        let cov: Vec<u8> = (0..w * h).map(|i| if blot(i % w, i / w) { 255 } else { 0 }).collect();
        let sel = SegMask::from_coverage_cropped(128, w, h, &cov).unwrap();
        let spot = Spot {
            points: vec![Point::new(sel.center.0, sel.center.1), Point::new(sel.bbox[0], sel.bbox[1]), Point::new(sel.bbox[2], sel.bbox[3])],
            size: 0.01,
            feather: 0.0,
            shape: Some(sel.mask),
            ..Default::default()
        };
        let frame = Frame::new(w, h, &DevelopSettings::default(), true);
        apply(&mut img, &[spot], &frame, frame.px_per_long(w), HealMethod::Averaged);
        for (x, y) in [(64, 50), (64, 75), (90, 75)] {
            assert!(img.get(x, y)[0] > 0.2, "({x}, {y}) is still the blot: {:?}", img.get(x, y));
        }
        // the corner the L doesn't cover was never touched (a path through its box would have been)
        let c = img.get(90, 50);
        assert!((c[0] - (0.3 + 90.0 * 0.001)).abs() < 1e-4, "{c:?}");
    }

    #[test]
    fn a_shape_spot_with_a_damaged_shape_does_nothing() {
        use lightcraft_develop::SegMask;
        let mut img = Rgb32f::from_fn(40, 40, |_, _| [0.5; 3]);
        let before = img.clone();
        let mut shape = SegMask::from_logits(4, &[5.0; 16]);
        shape.data = "not base64 !".into();
        let spot = Spot { points: vec![Point::new(0.5, 0.5)], shape: Some(shape), ..Default::default() };
        let frame = Frame::new(40, 40, &DevelopSettings::default(), true);
        apply(&mut img, &[spot], &frame, frame.px_per_long(40), HealMethod::Averaged);
        assert_eq!(img.data, before.data);
    }

    #[test]
    fn the_distance_to_a_shape_counts_pixels() {
        // a single pixel in the middle of 7 × 7
        let mut inside = vec![false; 49];
        inside[3 * 7 + 3] = true;
        let d = distance_to_inside(7, 7, &inside);
        assert_eq!(d[3 * 7 + 3], 0.0);
        assert!((d[3 * 7 + 6] - 3.0).abs() < 1e-5);
        assert!((d[0] - 3.0 * std::f32::consts::SQRT_2).abs() < 1e-4, "{}", d[0]);
        // nothing inside: far from everything
        assert!(distance_to_inside(3, 3, &[false; 9]).iter().all(|v| *v > 1e30));
    }

    /// Four quadrants meet under the spot: healing from one offset can't continue all four edges,
    /// the synthesized fill does.
    #[test]
    fn remove_continues_the_structure_around_it() {
        let q = [[0.05; 3], [0.8, 0.1, 0.1], [0.1, 0.6, 0.1], [0.1, 0.1, 0.9]];
        let mut img = Rgb32f::from_fn(160, 160, |x, y| q[usize::from(x >= 80) + 2 * usize::from(y >= 80)]);
        let frame = Frame::new(160, 160, &DevelopSettings::default(), true);
        let spot = Spot {
            points: vec![Point::new(0.5, 0.5)],
            size: 14.0 / 160.0,
            feather: 0.0,
            source_offset: Some(Point::new(0.3, 0.3)),
            ..Default::default()
        };
        apply(&mut img, &[spot], &frame, frame.px_per_long(160), HealMethod::Averaged);
        for (x, y, want) in [(72, 72, 0), (88, 72, 1), (72, 88, 2), (88, 88, 3)] {
            let got = img.get(x, y);
            let err: f32 = (0..3).map(|c| (got[c] - q[want][c]).abs()).sum();
            assert!(err < 0.05, "({x}, {y}): {got:?} vs {:?}", q[want]);
        }
    }

    /// A stroke painted fast has its samples far apart (a finger on a phone): it covers the line
    /// between them, not just a dab at each end.
    #[test]
    fn a_stroke_covers_the_gaps_between_its_samples() {
        let mut img = Rgb32f::from_fn(100, 100, |x, _| if x < 50 { [0.1; 3] } else { [0.9; 3] });
        let frame = Frame::new(100, 100, &DevelopSettings::default(), true);
        let spot = Spot {
            mode: SpotMode::Clone,
            points: vec![Point::new(0.1, 0.5), Point::new(0.4, 0.5)],
            size: 0.03,
            feather: 0.0,
            source_offset: Some(Point::new(0.5, 0.0)),
            ..Default::default()
        };
        apply(&mut img, &[spot], &frame, frame.px_per_long(100), HealMethod::Averaged);
        assert!(img.get(25, 50)[0] > 0.8, "half way between the samples: {:?}", img.get(25, 50));
    }

    /// Vertical stripes (period `period` px) with a black blot over the middle.
    fn striped_with_blot(w: usize, h: usize, period: usize) -> Rgb32f {
        let mut img = Rgb32f::from_fn(w, h, |x, _| if (x / period).is_multiple_of(2) { [0.2; 3] } else { [0.7; 3] });
        let (cx, cy, r) = (w as f32 / 2.0, h as f32 / 2.0, w as f32 * 0.04);
        for y in 0..h {
            for x in 0..w {
                if (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy) < r {
                    img.set(x, y, [0.0; 3]);
                }
            }
        }
        img
    }

    fn fill_spot() -> Spot {
        // a source offset is ignored by Fill
        Spot {
            mode: SpotMode::Fill,
            points: vec![Point::new(0.5, 0.5)],
            size: 0.06,
            feather: 0.0,
            source_offset: Some(Point::new(0.3, 0.0)),
            ..Default::default()
        }
    }

    #[test]
    fn fill_rebuilds_structure_deterministically() {
        let (w, h) = (200, 160);
        let mut img = striped_with_blot(w, h, 8);
        let frame = Frame::new(w, h, &DevelopSettings::default(), true);
        apply(&mut img, &[fill_spot()], &frame, frame.px_per_long(w), HealMethod::Averaged);
        // the blot is gone and the stripes continue through it
        let mut err = 0.0f32;
        for x in 90..110 {
            let want = if (x / 8) % 2 == 0 { 0.2 } else { 0.7 };
            err += (img.get(x, 80)[0] - want).abs();
        }
        assert!(err / 20.0 < 0.12, "mean error {}", err / 20.0);
        let mut again = striped_with_blot(w, h, 8);
        apply(&mut again, &[fill_spot()], &frame, frame.px_per_long(w), HealMethod::Averaged);
        assert_eq!(img.data, again.data);
    }

    #[test]
    fn fill_matches_between_preview_and_export_size() {
        // the same photo at two sizes: the half-size fill matches the full-size one, downsampled
        let (mut big, mut small) = (striped_with_blot(320, 240, 16), striped_with_blot(160, 120, 8));
        let (fb, fs) = (Frame::new(320, 240, &DevelopSettings::default(), true), Frame::new(160, 120, &DevelopSettings::default(), true));
        apply(&mut big, &[fill_spot()], &fb, fb.px_per_long(320), HealMethod::Averaged);
        apply(&mut small, &[fill_spot()], &fs, fs.px_per_long(160), HealMethod::Averaged);
        let (mut err, mut n) = (0.0f32, 0);
        for y in 50..70 {
            for x in 70..90 {
                let b: f32 = [(0, 0), (1, 0), (0, 1), (1, 1)].iter().map(|(dx, dy)| big.get(2 * x + dx, 2 * y + dy)[0]).sum::<f32>() / 4.0;
                err += (b - small.get(x, y)[0]).abs();
                n += 1;
            }
        }
        assert!(err / n as f32 <= 0.08, "mean difference {}", err / n as f32);
    }

    #[test]
    fn fill_survives_hostile_spots() {
        let frame = Frame::new(40, 30, &DevelopSettings::default(), true);
        for (p, size) in [((0.0, 0.0), 2.0), ((-5.0, 9.0), 0.1), ((0.5, 0.5), 0.0), ((f64::NAN, 0.5), 0.1), ((0.5, 0.5), f64::INFINITY)] {
            let mut img = Rgb32f::from_fn(40, 30, |x, _| [x as f32 / 40.0; 3]);
            let spot = Spot { mode: SpotMode::Fill, points: vec![Point::new(p.0, p.1)], size, ..Default::default() };
            apply(&mut img, &[spot], &frame, frame.px_per_long(40), HealMethod::Averaged);
            assert!(img.data.iter().flatten().all(|v| v.is_finite()));
        }
    }

    /// A stand-in for the model: the hole gets the mean of the display values around it.
    fn flat_fill(input: &EraseInput) -> Rgb32f {
        let (mut sum, mut n) = ([0.0f32; 3], 0.0f32);
        for (p, h) in input.image.data.iter().zip(&input.hole) {
            if !h {
                (0..3).for_each(|c| sum[c] += p[c]);
                n += 1.0;
            }
        }
        let mean = sum.map(|v| v / n.max(1.0));
        let mut out = input.image.clone();
        out.data.iter_mut().zip(&input.hole).filter(|(_, h)| **h).for_each(|(p, _)| *p = mean);
        out
    }

    /// Grey with a black square in the middle, and a Remove spot over it baked with `flat_fill`.
    fn baked(n: usize) -> (Rgb32f, DevelopSettings) {
        let img = Rgb32f::from_fn(
            n,
            n,
            |x, y| if (n * 2 / 5..n * 3 / 5).contains(&x) && (n * 2 / 5..n * 3 / 5).contains(&y) { [0.0; 3] } else { [0.3; 3] },
        );
        let mut s = DevelopSettings::default();
        s.spots.push(Spot { points: vec![Point::new(0.5, 0.5)], size: 0.16, feather: 0.0, ..Default::default() });
        let input = erase_input(&img, &crate::SourceInfo::default(), &s, 0).unwrap();
        assert!(input.hole.iter().any(|h| *h) && input.hole.iter().any(|h| !*h));
        assert_eq!(input.hole.len(), input.image.width * input.image.height);
        s.spots[0].fill = input.finish(&flat_fill(&input));
        assert!(s.spots[0].fill.is_some());
        (img, s)
    }

    #[test]
    fn an_ai_fill_is_painted_and_follows_the_photos_tones() {
        let (img, s) = baked(200);
        let frame = Frame::new(200, 200, &s, true);
        // the white balance of the stage doesn't touch a neutral grey; compare with the grey around
        let around = {
            let mut probe = img.clone();
            crate::local::white_balance(&mut probe, &crate::SourceInfo::default(), &s);
            probe.get(10, 10)[1]
        };
        let mut out = img.clone();
        crate::local::white_balance(&mut out, &crate::SourceInfo::default(), &s);
        apply(&mut out, &s.spots, &frame, frame.px_per_long(200), HealMethod::Averaged);
        let c = out.get(100, 100);
        assert!((c[1] - around).abs() < 0.03 * around.max(0.01), "the square is filled: {c:?} vs {around}");
        // a brighter photo (exposure or white balance before the retouching stage): the fill follows
        let mut bright = img.map(|p| p.map(|v| v * 2.0));
        crate::local::white_balance(&mut bright, &crate::SourceInfo::default(), &s);
        apply(&mut bright, &s.spots, &frame, frame.px_per_long(200), HealMethod::Averaged);
        let c = bright.get(100, 100);
        assert!((c[1] - 2.0 * around).abs() < 0.06 * around.max(0.01), "tones follow: {c:?} vs {}", 2.0 * around);
        // at another output size the same fill lands in the same place
        let mut small = lightcraft_raster::resample::resize(&img, 100, 100, Filter::Box);
        crate::local::white_balance(&mut small, &crate::SourceInfo::default(), &s);
        apply(&mut small, &s.spots, &frame, frame.px_per_long(100), HealMethod::Averaged);
        assert!((small.get(50, 50)[1] - around).abs() < 0.03 * around.max(0.01), "{:?}", small.get(50, 50));
    }

    /// The user's edits before the retouching stage (white balance, Defringe, red eye): AI Remove's model sees none of them.
    pub(crate) fn with_light_edits(mut s: DevelopSettings) -> DevelopSettings {
        s.wb = lightcraft_develop::WhiteBalance { mode: lightcraft_develop::WbMode::Custom, temp: 3400.0, tint: 25.0, ..Default::default() };
        (s.optics.defringe_purple_amount, s.optics.defringe_green_amount) = (12.0, 8.0);
        s.red_eye.push(lightcraft_develop::RedEye {
            center: Point::new(0.45, 0.5),
            rx: 0.05,
            ry: 0.04,
            pupil_size: 50.0,
            darken: 80.0,
            pet: false,
            catchlight: None,
        });
        s
    }

    /// `s` with the Camera Matching profile or not, and the camera's local tone map on or off.
    pub(crate) fn with_profile(mut s: DevelopSettings, camera: bool, tone: bool) -> DevelopSettings {
        s.profile.id = if camera { crate::profiles::CAMERA } else { "lc.color" }.into();
        s.profile.camera_local_tone = tone;
        s
    }

    /// A raw's facts with a Camera Matching look (a matrix that mixes the channels and a camera table) and a local tone
    /// map whose gain depends on the colour, so neither is a gain per channel the match along a stroke's edge could undo.
    pub(crate) fn camera_info() -> crate::SourceInfo {
        use lightcraft_raw::gaintable::{GainTableMap, SourcePlacement};
        let map = GainTableMap {
            points_v: 1,
            points_h: 1,
            points_n: 2,
            spacing_v: 0.0,
            spacing_h: 0.0,
            origin_v: 0.0,
            origin_h: 0.0,
            weights: [0.3, 0.6, 0.1, 0.0, 0.0],
            gamma: 1.0,
            gains: vec![1.0, 6.0],
        };
        let placement = SourcePlacement { rect: [0.0, 0.0, 1.0, 1.0], orientation: lightcraft_geom::Orientation::Normal };
        let table = lightcraft_raw::profile::HsvTable {
            hue_divisions: 6,
            sat_divisions: 2,
            val_divisions: 1,
            data: (0..12).map(|i| [6.0 * (i % 3) as f32, 1.1, 1.0]).collect(),
            srgb_value: false,
        };
        let look = crate::CameraMatch {
            start_hue_sat: None,
            matrix: lightcraft_color::Mat3([[1.2, -0.15, -0.05], [-0.1, 1.15, -0.05], [0.05, -0.25, 1.2]]),
            hue_sat: Some(table),
            tone: None,
        };
        crate::SourceInfo {
            raw: true,
            camera_match: Some(std::sync::Arc::new(look)),
            local_tone: Some(std::sync::Arc::new(crate::local_tone::LocalTone { map, placement })),
            ..Default::default()
        }
    }

    /// What a render of `s` makes of the plain decode `img` up to the retouching stage: the engine puts the Camera
    /// Matching look on the source when the profile asks for it, the pipeline resamples and runs `lin_cpu`.
    fn retouched(img: &Rgb32f, info: &crate::SourceInfo, s: &DevelopSettings) -> (Rgb32f, Rgb32f) {
        let mut src = img.clone();
        if let Some(m) = crate::camera_look_of(info, s) {
            m.look().apply_image(&mut src);
        }
        let p = crate::plan(&src, info, s, &crate::RenderRequest::fit(img.width, img.height));
        let mut out = p.frame.sample(&src, p.w, p.h);
        crate::lin_cpu(&mut out, info, &p, None);
        (src, out)
    }

    #[test]
    fn ai_remove_gives_the_model_the_photo_without_the_users_edits() {
        // a colourful photo with a red dot (a red eye) and a hard edge (a fringe) inside the area the model sees
        let img = Rgb32f::from_fn(160, 120, |x, y| {
            if (x as f32 - 72.0).hypot(y as f32 - 60.0) < 4.0 {
                [0.8, 0.05, 0.05]
            } else if x > 100 {
                [0.9, 0.85, 0.8]
            } else {
                [0.1 + x as f32 / 400.0, 0.2, 0.15 + y as f32 / 300.0]
            }
        });
        let info = camera_info();
        let mut s = DevelopSettings::default();
        s.spots.push(Spot { points: vec![Point::new(0.5, 0.5)], size: 0.05, ..Default::default() });
        let plain = erase_input(&img, &info, &with_profile(s.clone(), false, false), 0).unwrap();
        for (camera, tone, edits) in [(false, true, false), (true, true, false), (true, false, true), (false, false, true), (true, true, true)] {
            let edited = with_profile(if edits { with_light_edits(s.clone()) } else { s.clone() }, camera, tone);
            let input = erase_input(&img, &info, &edited, 0).unwrap();
            assert_eq!(plain.image.data, input.image.data, "the model's picture (Camera Matching {camera}, local tone {tone}, edits {edits})");
            assert_eq!(plain.lin.data, input.lin.data, "the light the fill is stored in");
        }
        assert!(plain.finish(&flat_fill(&plain)).is_some_and(|f| f.plain));
    }

    /// A Remove spot over the middle of a flat `n × n` photo, and a fill for it as `s` makes it: a stand-in for the model
    /// that paints a blue the photo doesn't have in the middle of the stroke (its edge continues the photo, which the
    /// match along the edge keeps as it is). The fill and the painted blue in linear light.
    fn painted(img: &Rgb32f, info: &crate::SourceInfo, s: &DevelopSettings) -> (DevelopSettings, [f32; 3]) {
        let paint = [0.25f32, 0.45, 0.85];
        let mut made = s.clone();
        let input = erase_input(img, info, &made, 0).unwrap();
        let w = input.image.width;
        let holes: Vec<usize> = (0..input.hole.len()).filter(|i| input.hole[*i]).collect();
        let centre = holes.iter().fold((0.0, 0.0), |(x, y), i| (x + (i % w) as f32, y + (i / w) as f32));
        let centre = (centre.0 / holes.len() as f32, centre.1 / holes.len() as f32);
        let reach = 0.4 * (holes.len() as f32 / std::f32::consts::PI).sqrt();
        let mut answer = input.image.clone();
        for (i, p) in answer.data.iter_mut().enumerate() {
            if ((i % w) as f32 - centre.0).hypot((i / w) as f32 - centre.1) < reach {
                *p = paint;
            }
        }
        made.spots[0].fill = input.finish(&answer);
        // (the blue as the stored fill holds it, 8-bit encoded, at the middle of the photo)
        let fill = made.spots[0].fill.as_ref().unwrap();
        let r = fill.bounds().unwrap();
        let px = Rgb32f { width: fill.w as usize, height: fill.h as usize, data: fill.pixels().unwrap() };
        let at = |v: f64, lo: f64, hi: f64, n: u32| ((v - lo) / (hi - lo) * f64::from(n)) as f32;
        let stored = px.sample_bilinear(at(0.5, r[0], r[2], fill.w), at(0.5, r[1], r[3], fill.h));
        assert!((0..3).all(|c| (stored[c] - input.scale * paint[c].powf(2.2)).abs() < 0.02 * stored[c].max(0.01)), "{stored:?}");
        (made, stored)
    }

    /// Each per-pixel step a picture gets before the retouching stage (the Camera Matching look, the camera's local tone
    /// map, the white balance), set or taken away after the fill was made, or before it, applies to the fill exactly as
    /// to the photo: the steps on the painted colour, not a gain per channel matched along the edge.
    #[test]
    fn an_ai_fill_takes_the_photos_per_pixel_steps_like_the_photo() {
        let n = 160;
        let img = Rgb32f::filled(n, n, [0.30f32, 0.24, 0.18]);
        let info = camera_info();
        let mut s = DevelopSettings::default();
        s.spots.push(Spot { points: vec![Point::new(0.5, 0.5)], size: 0.12, feather: 0.0, ..Default::default() });
        let renders =
            [(false, false, false), (true, false, false), (false, true, false), (true, true, false), (true, true, true), (false, false, true)];
        for (camera_made, tone_made, edits_made) in [(false, false, false), (true, true, true)] {
            let made_with = with_profile(if edits_made { with_light_edits(s.clone()) } else { s.clone() }, camera_made, tone_made);
            let (made, linear) = painted(&img, &info, &made_with);
            for (camera, tone, edits) in renders {
                let shown = with_profile(if edits { with_light_edits(made.clone()) } else { made.clone() }, camera, tone);
                let (src, out) = retouched(&img, &info, &shown);
                let p = crate::plan(&src, &info, &shown, &crate::RenderRequest::fit(n, n));
                let (cx, cy) = (p.w / 2, p.h / 2);
                // the painted blue through the photo's steps: the look, the gain at its place for its colour, the white balance
                let looked = crate::camera_look_of(&info, &shown).map_or(linear, |m| m.look().apply(linear));
                let g = crate::local_tone::Gains::new(&info, &p, p.w, p.h).and_then(|g| g.at(cx, cy, looked)).unwrap_or(1.0);
                let toned = looked.map(|v| v * g);
                let expected: [f32; 3] = match crate::local::wb_matrix_for(&info, &shown) {
                    Some(m) => std::array::from_fn(|i| (0..3).map(|j| m[i][j] * toned[j]).sum::<f32>().max(0.0)),
                    // (the look can put a colour outside Rec. 2020, which a fill floors as the white balance does)
                    None => toned.map(|v| v.max(0.0)),
                };
                let c = out.get(cx, cy);
                for k in 0..3 {
                    assert!(
                        (c[k] - expected[k]).abs() < 0.015 * expected[k].max(0.05),
                        "made with Camera Matching {camera_made}, local tone {tone_made}, edits {edits_made}; shown with {camera}, {tone}, {edits}; channel {k}: {c:?} vs {expected:?}"
                    );
                }
            }
        }
    }

    /// A fill from before 2026-11-07 is in the light of the stage it was painted at: none of the steps is put on it, and
    /// it renders to the same bits as before.
    #[test]
    fn a_fill_made_before_the_plain_light_keeps_its_light() {
        let (img, mut s) = baked(120);
        if let Some(f) = s.spots[0].fill.as_mut() {
            f.plain = false;
        }
        let info = camera_info();
        let shown = with_profile(with_light_edits(s.clone()), true, true);
        let p = crate::plan(&img, &info, &shown, &crate::RenderRequest::fit(120, 120));
        let light = FillLight {
            look: crate::camera_look_of(&info, &shown).map(|m| m.look()),
            tone: crate::local_tone::Gains::new(&info, &p, p.w, p.h),
            wb: crate::local::wb_matrix_for(&info, &shown),
        };
        assert!(light.look.is_some() && light.tone.is_some() && light.wb.is_some());
        let frame = Frame::new(120, 120, &s, true);
        let (mut a, mut b) = (img.clone(), img.clone());
        apply(&mut a, &s.spots, &frame, frame.px_per_long(120), HealMethod::Averaged);
        apply_lit(&mut b, &s.spots, &frame, frame.px_per_long(120), HealMethod::Averaged, &light);
        assert_eq!(a.data, b.data);
        // (and the same fill stored plain does take them)
        if let Some(f) = s.spots[0].fill.as_mut() {
            f.plain = true;
        }
        let mut c = img.clone();
        apply_lit(&mut c, &s.spots, &frame, frame.px_per_long(120), HealMethod::Averaged, &light);
        assert_ne!(a.data, c.data);
    }

    #[test]
    fn a_damaged_ai_fill_falls_back_to_the_usual_remove() {
        let (img, mut s) = baked(120);
        if let Some(f) = s.spots[0].fill.as_mut() {
            f.data = "damaged!".into();
        }
        let frame = Frame::new(120, 120, &s, true);
        let mut out = img.clone();
        apply(&mut out, &s.spots, &frame, frame.px_per_long(120), HealMethod::Averaged);
        assert!(out.get(60, 60)[1] > 0.2, "filled from around it: {:?}", out.get(60, 60));
    }

    /// A photo that brightens left to right, a disc of it to fill, and a fill of the wrong tone.
    fn gradient_and_disc(n: usize, r: f32) -> (Vec<[f32; 3]>, Vec<f32>) {
        let tgt: Vec<[f32; 3]> = (0..n * n).map(|i| [0.2 + 0.4 * (i % n) as f32 / n as f32; 3]).collect();
        let alpha: Vec<f32> = (0..n * n)
            .map(|i| if ((i % n) as f32 + 0.5 - n as f32 / 2.0).hypot((i / n) as f32 + 0.5 - n as f32 / 2.0) < r { 1.0 } else { 0.0 })
            .collect();
        (tgt, alpha)
    }

    #[test]
    fn a_fill_is_matched_to_the_photo_along_its_whole_edge() {
        let (n, r) = (120, 30.0);
        let (tgt, alpha) = gradient_and_disc(n, r);
        let mut src = vec![[0.35f32; 3]; n * n];
        assert!(boundary_match(&mut src, &tgt, &alpha, (n, n), r, false));
        // just inside the edge, all the way round, the fill is what the photo is just outside it
        for k in 0..16 {
            let a = k as f32 / 16.0 * std::f32::consts::TAU;
            let at = |rad: f32| ((n as f32 / 2.0 + a.cos() * rad) as usize, (n as f32 / 2.0 + a.sin() * rad) as usize);
            let ((ix, iy), (ox, oy)) = (at(r - 1.5), at(r + 1.5));
            let (inside, outside) = (src[iy * n + ix][1], tgt[oy * n + ox][1]);
            assert!((inside - outside).abs() < 0.02, "edge at {k}: {inside} vs {outside}");
        }
        // nothing outside the area changes, and the middle is the photo's tone there, not the fill's
        assert_eq!(src[0], [0.35; 3]);
        let mid = src[(n / 2) * n + n / 2][1];
        assert!((mid - 0.4).abs() < 0.03, "{mid}");
    }

    #[test]
    fn a_fill_in_other_light_gets_the_photos_tones_by_a_gain_and_keeps_its_grain() {
        let (n, r) = (120, 30.0);
        let (tgt, alpha) = gradient_and_disc(n, r);
        // the same tones, darker by half, with a grain of its own
        let grain = |i: usize| if (i * 7919) % 5 < 2 { 0.01f32 } else { -0.01 };
        let mut src: Vec<[f32; 3]> = tgt.iter().enumerate().map(|(i, p)| p.map(|v| v * 0.5 + grain(i))).collect();
        let before = src.clone();
        assert!(boundary_match(&mut src, &tgt, &alpha, (n, n), r, false));
        let c = (n / 2) * n + n / 2;
        assert!((src[c][1] - tgt[c][1]).abs() < 0.03, "{} vs {}", src[c][1], tgt[c][1]);
        // the grain keeps its strength (a gain on the whole fill would double it)
        let hp = |v: &[[f32; 3]]| {
            (0..n).map(|x| (v[(n / 2) * n + x][1] - v[(n / 2) * n + x.saturating_sub(1)][1]).abs()).take(n / 2 + 8).skip(n / 2 - 8).sum::<f32>()
        };
        assert!(hp(&src) < 1.3 * hp(&before), "{} vs {}", hp(&src), hp(&before));
    }

    #[test]
    fn an_edge_that_meets_something_else_does_not_colour_the_whole_fill() {
        let (n, r) = (120, 30.0);
        let (_, alpha) = gradient_and_disc(n, r);
        // grey all round, but a red coat hugs the disc on its right
        let tgt: Vec<[f32; 3]> = (0..n * n).map(|i| if i % n >= 80 && alpha[i] == 0.0 { [0.9, 0.1, 0.1] } else { [0.5; 3] }).collect();
        let mut src = vec![[0.5f32; 3]; n * n];
        assert!(boundary_match(&mut src, &tgt, &alpha, (n, n), r, false));
        // the edge by the coat meets it as far as the spread allows ...
        let by_coat = src[(n / 2) * n + 89];
        assert!(by_coat[1] < 0.4, "{by_coat:?}");
        // ... and the middle keeps most of its own tones (all the way to the coat's, it would be 0.33)
        let mid = src[(n / 2) * n + n / 2];
        assert!(mid[1] > 0.4, "the middle took the coat's colour: {mid:?}");
    }

    #[test]
    fn there_is_no_edge_to_match_on_nothing_or_everything() {
        let (n, r) = (40, 10.0);
        let (tgt, _) = gradient_and_disc(n, r);
        let mut src = vec![[0.3f32; 3]; n * n];
        assert!(!boundary_match(&mut src, &tgt, &vec![0.0; n * n], (n, n), r, false));
        assert!(!boundary_match(&mut src, &tgt, &vec![1.0; n * n], (n, n), r, false));
        assert!(!boundary_match(&mut src, &tgt, &[1.0], (n, n), r, false), "sizes that don't match");
        assert!(src.iter().all(|p| *p == [0.3; 3]));
    }

    #[test]
    fn erase_input_refuses_what_it_cannot_fill() {
        let img = Rgb32f::filled(50, 40, [0.2; 3]);
        let info = crate::SourceInfo::default();
        let mut s = DevelopSettings::default();
        assert!(erase_input(&img, &info, &s, 0).is_none(), "no spot");
        s.spots.push(Spot { points: vec![], ..Default::default() });
        assert!(erase_input(&img, &info, &s, 0).is_none(), "no points");
        s.spots[0].points = vec![Point::new(f64::NAN, 0.5)];
        assert!(erase_input(&img, &info, &s, 0).is_none(), "not a number");
        s.spots[0].points = vec![Point::new(9.0, 9.0)];
        assert!(erase_input(&img, &info, &s, 0).is_none(), "outside the image");
        s.spots[0].points = vec![Point::new(0.5, 0.5)];
        let input = erase_input(&img, &info, &s, 0).unwrap();
        assert!(input.finish(&Rgb32f::new(3, 3)).is_none(), "an answer of the wrong size");
    }

    #[test]
    fn clone_copies_source() {
        let mut img = Rgb32f::from_fn(100, 100, |x, _| if x < 50 { [0.1; 3] } else { [0.9; 3] });
        let frame = Frame::new(100, 100, &DevelopSettings::default(), true);
        let spot = Spot {
            mode: SpotMode::Clone,
            points: vec![Point::new(0.25, 0.5)],
            size: 0.05,
            feather: 0.0,
            source_offset: Some(Point::new(0.5, 0.0)),
            ..Default::default()
        };
        apply(&mut img, &[spot], &frame, frame.px_per_long(100), HealMethod::Averaged);
        assert!(img.get(25, 50)[0] > 0.8);
        assert!(img.get(5, 50)[0] < 0.2);
    }

    fn with_spots(spots: Vec<Spot>) -> DevelopSettings {
        DevelopSettings { spots, ..Default::default() }
    }

    fn spot_at(x: f64, y: f64, size: f64, offset: Option<Point>) -> Spot {
        Spot { points: vec![Point::new(x, y)], size, source_offset: offset, ..Default::default() }
    }

    #[test]
    fn a_negatives_source_is_chosen_on_the_positive() {
        use crate::negative::{positive, scan_of};
        // grey around the spot; further out the left side differs in red and the right in blue: the
        // right is nearer on the scan, the left once converted
        let (around, left, right) = (scan_of([0.5; 3]), scan_of([0.7, 0.5, 0.5]), scan_of([0.5, 0.5, 0.78]));
        let scan = Rgb32f::from_fn(512, 384, |x, y| {
            if (x as f32 + 0.5 - 256.0).hypot(y as f32 + 0.5 - 192.0) < 41.0 {
                around
            } else if x < 256 {
                left
            } else {
                right
            }
        });
        let spot = Spot { points: vec![Point::new(0.5, 0.5)], size: 24.0 / 512.0, ..Default::default() };
        let off = DevelopSettings::default();
        let mut on = off.clone();
        on.film_negative.enabled = true;
        let pick = |img: &Rgb32f, s: &DevelopSettings| pick_source(img, &crate::SourceInfo::default(), s, &spot, None).unwrap();
        let (of_scan, of_positive) = (pick(&scan, &off), pick(&positive(&scan, &on), &off));
        assert!(of_scan.x > 0.0 && of_positive.x < 0.0, "the fixture tells the scan from the positive: {of_scan:?} {of_positive:?}");
        let got = pick(&scan, &on);
        assert!(got.x < 0.0, "{got:?}, on the positive {of_positive:?}");
    }

    /// Horizontal stripes: a source level with the target matches it exactly, however far along x.
    fn striped_rows() -> Rgb32f {
        Rgb32f::from_fn(480, 320, |_, y| {
            let v = 0.3 + 0.25 * (y as f32 * 0.35).sin() + 0.15 * (y as f32 * 0.11).sin();
            [v, v * 0.8, v * 0.6]
        })
    }

    /// The source `pick_source` gives `spot` takes the box the stroke writes (clipped to the photo) inside the
    /// photo, give or take a proxy pixel.
    fn assert_source_stays_inside(img: &Rgb32f, spot: &Spot) {
        let off = pick_source(img, &crate::SourceInfo::default(), &DevelopSettings::default(), spot, None)
            .unwrap_or_else(|| panic!("no source for {spot:?}"));
        let (rx, ry) = (spot.size, spot.size * img.width as f64 / img.height as f64);
        let span = |f: fn(&Point) -> f64, r: f64| {
            let lo = spot.points.iter().map(f).fold(f64::INFINITY, f64::min) - r;
            let hi = spot.points.iter().map(f).fold(f64::NEG_INFINITY, f64::max) + r;
            (lo.max(0.0), hi.min(1.0))
        };
        let ((x0, x1), (y0, y1)) = (span(|p| p.x, rx), span(|p| p.y, ry));
        let tol = 0.004;
        assert!(
            x0 + off.x >= -tol && x1 + off.x <= 1.0 + tol && y0 + off.y >= -tol && y1 + off.y <= 1.0 + tol,
            "the source {off:?} of {:?} leaves the photo (box {x0:.3}..{x1:.3} x {y0:.3}..{y1:.3})",
            spot.points
        );
    }

    #[test]
    fn a_source_picked_near_an_edge_stays_inside_the_photo() {
        let img = striped_rows();
        for at in [(0.01, 0.5), (0.99, 0.5), (0.5, 0.01), (0.5, 0.99), (0.01, 0.01), (0.99, 0.99)] {
            assert_source_stays_inside(&img, &spot_at(at.0, at.1, 0.03, None));
        }
    }

    #[test]
    fn a_source_picked_for_a_stroke_running_into_an_edge_stays_inside_the_photo() {
        let img = striped_rows();
        // into each edge, and out from one
        for (from, to) in
            [((0.3, 0.5), (0.01, 0.5)), ((0.7, 0.5), (0.99, 0.5)), ((0.5, 0.3), (0.5, 0.01)), ((0.5, 0.7), (0.5, 0.99)), ((0.99, 0.5), (0.7, 0.5))]
        {
            let spot = Spot { points: vec![Point::new(from.0, from.1), Point::new(to.0, to.1)], size: 0.03, ..Default::default() };
            assert_source_stays_inside(&img, &spot);
        }
    }

    #[test]
    fn a_source_picked_for_a_long_stroke_stays_off_the_stroke() {
        // a dark thin diagonal line on plain grey, brushed over end to end
        let (w, h) = (512usize, 384usize);
        let (a, b) = ((60.0f32, 50.0f32), (450.0f32, 330.0f32));
        let img = Rgb32f::from_fn(w, h, |x, y| {
            let (px, py) = (x as f32 - a.0, y as f32 - a.1);
            let (vx, vy) = (b.0 - a.0, b.1 - a.1);
            let t = ((px * vx + py * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
            let d = ((px - vx * t).powi(2) + (py - vy * t).powi(2)).sqrt();
            let v = if d < 1.5 { 0.1 } else { 0.5 + 0.01 * (x as f32 * 0.3).sin() * (y as f32 * 0.2).cos() };
            [v; 3]
        });
        let points: Vec<Point> = (0..48)
            .map(|i| {
                let t = 0.05 + 0.9 * i as f64 / 47.0;
                Point::new((a.0 as f64 + (b.0 - a.0) as f64 * t) / w as f64, (a.1 as f64 + (b.1 - a.1) as f64 * t) / h as f64)
            })
            .collect();
        let spot = Spot { points, size: 0.012, ..Default::default() };
        assert_source_stays_inside(&img, &spot);
        let off = pick_source(&img, &crate::SourceInfo::default(), &DevelopSettings::default(), &spot, None).unwrap();
        let (rx, ry) = (spot.size, spot.size * w as f64 / h as f64);
        for p in &spot.points {
            for q in &spot.points {
                let (dx, dy) = ((p.x + off.x - q.x) / rx, (p.y + off.y - q.y) / ry);
                assert!(dx.hypot(dy) >= 1.8, "the shifted stroke comes within {:.2} radii of the stroke itself", dx.hypot(dy));
            }
        }
    }

    #[test]
    fn an_automatic_stroke_source_cannot_grow_a_native_window_past_its_limit() {
        // The closed loop collides with every nearby offset. The far rings clear it, but only
        // fit the read window when the thumbnail is treated as the original.
        let img = Rgb32f::from_fn(512, 512, |_, _| [0.0; 3]);
        let points = [(206.0, 206.0), (306.0, 206.0), (306.0, 306.0), (206.0, 306.0), (206.0, 206.0)].map(|(x, y)| Point::new(x / 512.0, y / 512.0));
        let spot = Spot { points: points.to_vec(), size: 2.0 / 512.0, ..Default::default() };
        let d = DevelopSettings::default();
        let n = 3 * MAX_SPOT_SPAN;
        let frame = Frame::new(n, n, &d, true);
        let ppl = frame.px_per_long(n);
        let l = layout(&spot, &frame, n, n, ppl).expect("the stroke is in frame");
        let win = crate::PixelWindow { x: l.bx, y: l.by, w: l.bw, h: l.bh };
        let reads = |offset| {
            let d = with_spots(vec![Spot { source_offset: Some(offset), ..spot.clone() }]);
            window_for_reads_checked(&d, &frame, n, n, ppl, win)
        };
        let thumbnail_pick = pick_source(&img, &crate::SourceInfo::default(), &d, &spot, None).expect("a far source fits the thumbnail");
        assert!(reads(thumbnail_pick).is_none());
        let info = crate::SourceInfo { native_size: Some((n, n)), ..Default::default() };
        let native_pick = pick_source(&img, &info, &d, &spot, None).expect("a nearby fallback fits at native size");
        assert!(reads(native_pick).is_some());
    }

    #[test]
    fn far_stroke_sources_can_fit_a_read_window_in_a_larger_frame() {
        let span = MAX_SPOT_SPAN;
        let d = DevelopSettings::default();
        let spot = Spot {
            points: [(0.4, 0.4), (0.6, 0.4), (0.6, 0.6), (0.4, 0.6), (0.4, 0.4)].map(|(x, y)| Point::new(x, y)).to_vec(),
            size: 2.0 / 512.0,
            ..Default::default()
        };
        for ((w, h), (fw, fh)) in [((512, 256), (2 * span, span)), ((256, 512), (span, 2 * span))] {
            let img = Rgb32f::from_fn(w, h, |_, _| [0.0; 3]);
            let info = crate::SourceInfo { native_size: Some((fw, fh)), ..Default::default() };
            let off = pick_source(&img, &info, &d, &spot, None).expect("a far source fits at native size");
            assert!((off.x * w as f64).hypot(off.y * h as f64) > 4.21 * 512.0 * spot.size, "a far source fits for {fw} × {fh}: {off:?}");
            let frame = Frame::new(fw, fh, &d, true);
            let ppl = frame.px_per_long(fw);
            let with_source = with_spots(vec![Spot { source_offset: Some(off), ..spot.clone() }]);
            let l = layout(&with_source.spots[0], &frame, fw, fh, ppl).expect("the stroke is in frame");
            let (dx, dy) = l.offset.expect("the chosen offset");
            let (dx, dy) = (dx.round(), dy.round());
            let (x0, y0) = l.pts[0];
            let (x1, y1) = l.pts[2];
            let clearance = (dx.abs() - (x1 - x0)).max(0.0).hypot((dy.abs() - (y1 - y0)).max(0.0));
            assert!(clearance >= 2.0 * l.r, "the far source clears the loop for {fw} × {fh}: {off:?}");
            let win = crate::PixelWindow { x: l.bx, y: l.by, w: l.bw, h: l.bh };
            assert!(window_for_reads_checked(&with_source, &frame, fw, fh, ppl, win).is_some(), "the far source fits the native read window");
        }
    }

    #[test]
    fn an_oversized_remove_stroke_keeps_a_nearby_source_handle() {
        let img = Rgb32f::from_fn(512, 512, |_, _| [0.0; 3]);
        let n = 3 * MAX_SPOT_SPAN;
        let info = crate::SourceInfo { native_size: Some((n, n)), ..Default::default() };
        // The loop is wider than the native window and a clear source would need a far ring.
        let points = [(128.0, 206.0), (312.0, 206.0), (312.0, 306.0), (128.0, 306.0), (128.0, 206.0)].map(|(x, y)| Point::new(x / 512.0, y / 512.0));
        let mut spot = Spot { points: points.to_vec(), size: 2.0 / 512.0, mode: SpotMode::Remove, ..Default::default() };
        let mut d = DevelopSettings::default();
        let frame = Frame::new(n, n, &d, true);
        let off = pick_source(&img, &info, &d, &spot, None).expect("the oversized stroke keeps its source handle");
        assert!(off.x.hypot(off.y) <= 4.21 * spot.size, "the source stays on a nearby ring: {off:?}");
        spot.source_offset = Some(off);
        d.spots = vec![spot];
        let win = crate::PixelWindow { x: n / 4, y: n * 206 / 512, w: 1, h: 1 };
        assert!(window_for_reads_checked(&d, &frame, n, n, frame.px_per_long(n), win).is_none());
    }

    #[test]
    fn a_stroke_that_uses_the_entire_span_keeps_a_nearby_source_handle() {
        let img = Rgb32f::from_fn(512, 512, |_, _| [0.0; 3]);
        let n = 2 * MAX_SPOT_SPAN;
        let info = crate::SourceInfo { native_size: Some((n, n)), ..Default::default() };
        let size = 2.0 / 512.0;
        let (a, b) = (0.25 + 2.0 * size, 0.75 - 2.0 * size);
        let spot = Spot { points: vec![Point::new(a, a), Point::new(b, b)], size, ..Default::default() };
        let d = DevelopSettings::default();
        let frame = Frame::new(n, n, &d, true);
        let ppl = frame.px_per_long(n);
        let l = layout(&spot, &frame, n, n, ppl).expect("the stroke is in frame");
        assert_eq!((l.bw, l.bh), (MAX_SPOT_SPAN, MAX_SPOT_SPAN));
        let off = pick_source(&img, &info, &d, &spot, None).expect("the stroke keeps its source handle");
        assert!((2.39 * size..=4.21 * size).contains(&off.x.hypot(off.y)), "the source stays on a nearby ring: {off:?}");
        assert!((off.x - off.y).abs() / std::f64::consts::SQRT_2 >= 2.0 * size, "the pin clears the diagonal");
        let d = with_spots(vec![Spot { source_offset: Some(off), ..spot }]);
        let win = crate::PixelWindow { x: l.bx, y: l.by, w: l.bw, h: l.bh };
        assert!(window_for_reads_checked(&d, &frame, n, n, ppl, win).is_none(), "the source needs more room than the target");
    }

    #[test]
    fn a_stroke_source_at_the_native_span_limit_fits_the_window() {
        let img = Rgb32f::from_fn(512, 512, |_, _| [0.0; 3]);
        let n = 3 * MAX_SPOT_SPAN;
        let info = crate::SourceInfo { native_size: Some((n, n)), ..Default::default() };
        let span = MAX_SPOT_SPAN as f64;
        let r = span * (1250.1 / 8192.0);
        // The first ring's horizontal offset fits rounded to the nearest pixel, as every process here reads it.
        let width = span - (2.4 * r).round();
        let mid = n as f64 / 2.0;
        let points = [Point::new(mid + 2.0 * r + 0.25, mid), Point::new(mid + width - 2.0 * r - 0.25, mid + span / 6.0)]
            .map(|p| Point::new(p.x / n as f64, p.y / n as f64));
        // (a Heal: a Remove's synthesis reads around the stroke too)
        let mut spot = Spot { points: points.to_vec(), size: r / n as f64, mode: SpotMode::Heal, ..Default::default() };
        let mut d = DevelopSettings { process: Process::V15.version(), ..Default::default() };
        let frame = Frame::new(n, n, &d, true);
        let ppl = frame.px_per_long(n);
        let l = layout(&spot, &frame, n, n, ppl).expect("the stroke is in frame");
        let win = crate::PixelWindow { x: l.bx, y: l.by, w: l.bw, h: l.bh };
        spot.source_offset = pick_source(&img, &info, &d, &spot, None);
        assert!(spot.source_offset.is_some());
        d.spots = vec![spot.clone()];
        assert_eq!(window_for_reads_checked(&d, &frame, n, n, ppl, win).expect("rounded offset fits").w, MAX_SPOT_SPAN);
        d.process = Process::V14.version();
        assert_eq!(window_for_reads_checked(&d, &frame, n, n, ppl, win).expect("on an earlier process too").w, MAX_SPOT_SPAN);
    }

    #[test]
    fn a_pinned_stroke_source_stays_clear_after_rounding() {
        let img = Rgb32f::from_fn(512, 512, |_, _| [0.0; 3]);
        let slope = 3.0_f64.sqrt();
        let points = (0..=200)
            .map(|i| {
                let x = 0.2 * f64::from(i);
                Point::new((100.0 + x) / 512.0, (100.0 + slope * x) / 512.0)
            })
            .collect();
        let spot = Spot { points, size: 1.0 / 512.0, ..Default::default() };
        let d = DevelopSettings { process: Process::V15.version(), ..Default::default() };
        for native_size in [None, Some((1024, 1024))] {
            let info = crate::SourceInfo { native_size, ..Default::default() };
            let off = pick_source(&img, &info, &d, &spot, None).expect("a clear source fits");
            for size in 512..=native_size.map_or(512, |(w, _)| w) {
                let size = size as f64;
                let radius = size * spot.size;
                let (dx, dy) = ((off.x * size).round(), (off.y * size).round());
                let clearance = (slope * dx - dy).abs() / slope.hypot(1.0);
                assert!(clearance >= 2.0 * radius, "at {size} px, the rounded source shift ({dx}, {dy}) clears the stroke by {clearance} px");
            }
        }
    }

    #[test]
    fn a_pinned_stroke_source_stays_clear_at_half_the_proxy_size() {
        let img = Rgb32f::from_fn(512, 512, |_, _| [0.0; 3]);
        let mut spot = Spot {
            points: vec![Point::new(200.0 / 512.0, 100.0 / 512.0), Point::new(200.0 / 512.0, 450.0 / 512.0)],
            size: 1.0 / 512.0,
            ..Default::default()
        };
        let d = DevelopSettings { process: Process::V15.version(), ..Default::default() };
        spot.source_offset = pick_source(&img, &crate::SourceInfo::default(), &d, &spot, None);
        let frame = Frame::new(512, 512, &d, true);
        let l = layout(&spot, &frame, 256, 256, frame.px_per_long(256)).expect("the stroke is in frame");
        let dx = l.offset.expect("a clear source fits").0.round();
        assert!(dx.abs() >= 2.0 * l.r, "the rounded source shift {dx} px must clear the stroke at half size");
    }

    #[test]
    fn a_source_picked_for_a_grouped_diagonal_stays_off_the_stroke() {
        let img = Rgb32f::from_fn(512, 512, |_, _| [0.0; 3]);
        let d = DevelopSettings { process: Process::V14.version(), ..Default::default() };
        for (count, size, jitter) in [(258, 1.0 / 512.0, 0.0), (5001, 0.001, 0.0), (5001, 0.001, 0.05)] {
            let points = (0..count)
                .map(|i| {
                    let p = 20.0 + 470.0 * f64::from(i) / f64::from(count - 1);
                    let dy = if i % 2 == 0 { jitter } else { -jitter };
                    Point::new(p / 512.0, (p + dy) / 512.0)
                })
                .collect();
            let spot = Spot { points, size, ..Default::default() };
            let off = pick_source(&img, &crate::SourceInfo::default(), &d, &spot, None).expect("a clear source fits");
            // The far rings cannot fit. The collision budget must leave room to check nearby
            // sources even when the input has thousands of bends along the line.
            let clearance = ((off.x - off.y).abs() * 512.0 - 2.0 * jitter) / std::f64::consts::SQRT_2;
            assert!(clearance >= 2.0, "source {off:?} for {count} points clears the stroke by {clearance} px");
        }
    }

    #[test]
    fn a_source_picked_for_a_stroke_keeps_clear_of_short_bends() {
        let img = Rgb32f::from_fn(512, 512, |_, _| [0.0; 3]);
        let pts = [(200.0, 100.0), (200.0, 450.0), (200.0, 100.0), (200.0, 450.0), (200.0, 100.0), (202.4, 100.0), (200.0, 100.0)]
            .map(|(x, y)| Point::new(x, y));
        let points = pts.map(|p| Point::new(p.x / 512.0, p.y / 512.0)).to_vec();
        let spot = Spot { points, size: 1.0 / 512.0, ..Default::default() };
        for process in [Process::V14, Process::V15] {
            let d = DevelopSettings { process: process.version(), ..Default::default() };
            let off = pick_source(&img, &crate::SourceInfo::default(), &d, &spot, None).expect("a clear source fits");
            assert!(off.x.hypot(off.y) * 512.0 < 4.21, "a nearby source fits: {off:?}");
            let (dx, dy) = (off.x * 512.0, off.y * 512.0);
            let (dx, dy) = (dx.round(), dy.round());
            // The shift must separate the vertical legs and clear the horizontal tip. When
            // both components have the same sign, the tip also has a vertical gap to the leg.
            let tip_gap = (dx.abs() - 2.4).max(0.0);
            let vertical_gap = if dx * dy > 0.0 { dy.abs() } else { 0.0 };
            assert!(dx.abs() >= 2.0 && tip_gap.hypot(vertical_gap) >= 2.0, "source intersects the stroke: {off:?}");
        }
    }

    #[test]
    fn stroke_collision_checks_segment_crossings_and_grouped_bends() {
        let pts = [Point::ZERO, Point::new(10.0, 0.0), Point::new(10.0, 10.0)];
        let path = collision_groups(&pts);
        assert!(overlaps_itself(&path, (-5.0, -5.0), 2.0), "the shifted upright crosses the horizontal segment");
        assert!(!overlaps_itself(&path, (5.0, -5.0), 2.0));

        let mut pts = vec![Point::ZERO; MAX_PATH_GROUPS + 3];
        pts[1] = Point::new(0.0, 10.0);
        let path = collision_groups(&pts);
        assert!(overlaps_itself(&path, (0.0, 9.0), 2.0), "the bend inside a group reaches the shifted path");
        assert!(!overlaps_itself(&path, (3.0, 0.0), 2.0));
    }

    #[test]
    fn a_spot_without_a_source_renders_the_same_source_as_before() {
        // the first point's best source, near the edge or not (saved spots keep their look)
        let img = striped_rows();
        let (info, d) = (crate::SourceInfo::default(), DevelopSettings::default());
        let proxy = SourceProxy::new(&img, &info, &d).unwrap();
        let spot = spot_at(0.5, 0.5, 0.03, None);
        assert_eq!(proxy.pick(&spot, None), proxy.pick_for_stroke(&spot, None, &d, &info), "away from the edges both agree");
        // (at the edge the render keeps the best match of all, whether its box is inside the photo or not)
        let spot = spot_at(0.99, 0.5, 0.03, None);
        let at = proxy.setup(&spot, None);
        let first = at.pts[0];
        let best = ranked_sources(&proxy.img, &[(first.x as f32, first.y as f32)], at.r)[0];
        assert_eq!(proxy.pick(&spot, None), Some(at.offset(first, best)));
    }

    /// A long stroke weighs the place past its end against the rings beside it: down a shadow in the middle of a wall
    /// with sky either side, the wall past the stroke's end is what fits.
    #[test]
    fn a_new_source_for_a_long_stroke_may_lie_past_its_end() {
        let (w, h) = (300usize, 420usize);
        let img = Rgb32f::from_fn(w, h, |x, y| {
            let (x, y) = (x as f32 + 0.5, y as f32 + 0.5);
            let v = if (140.0..160.0).contains(&x) && (50.0..210.0).contains(&y) {
                0.03
            } else if (110.0..190.0).contains(&x) {
                0.3 + 0.02 * (y * 0.9).sin()
            } else {
                0.9
            };
            [v; 3]
        });
        let points = (0..=14).map(|i| Point::new(0.5, (60.0 + f64::from(i) * 10.0) / h as f64)).collect();
        let spot = Spot { points, size: 15.0 / h as f64, mode: SpotMode::Heal, ..Default::default() };
        let off = pick_source(&img, &crate::SourceInfo::default(), &DevelopSettings::default(), &spot, None).expect("a source");
        assert!((off.x * w as f64).abs() < 1.0 && off.y * h as f64 > 140.0 + 2.0 * 15.0, "{off:?}");
    }

    #[test]
    fn a_window_grows_to_hold_the_spots_that_touch_it_and_their_sources() {
        use crate::PixelWindow;
        let frame = Frame::new(4000, 3000, &DevelopSettings::default(), true);
        let ppl = frame.px_per_long(4000);
        let win = PixelWindow { x: 1000, y: 1000, w: 400, h: 300 };
        // none: the window is left alone
        assert_eq!(window_for_reads(&with_spots(vec![]), &frame, 4000, 3000, ppl, win), win);
        // a spot far away is no business of this window
        let far = spot_at(0.9, 0.9, 0.01, Some(Point::new(0.02, 0.0)));
        assert_eq!(window_for_reads(&with_spots(vec![far]), &frame, 4000, 3000, ppl, win), win);
        // a spot inside it, reading from 300 px to the right, widens it to the source
        let near = spot_at(0.30, 0.38, 0.01, Some(Point::new(0.075, 0.0)));
        let g = window_for_reads(&with_spots(vec![near]), &frame, 4000, 3000, ppl, win);
        assert!(g.x <= win.x && g.x + g.w >= 1200 + 300 + 80 && g.y <= win.y && g.y + g.h >= win.y + win.h, "{g:?}");
        // a spot that only reaches in with its edge counts too
        let edge = spot_at(0.24, 0.38, 0.01, Some(Point::new(-0.05, 0.0)));
        assert!(window_for_reads(&with_spots(vec![edge]), &frame, 4000, 3000, ppl, win).x < win.x);
    }

    #[test]
    fn spot_windows_are_bounded_and_survive_hostile_spots() {
        use crate::PixelWindow;
        let frame = Frame::new(40_000, 30_000, &DevelopSettings::default(), true);
        let ppl = frame.px_per_long(40_000);
        let win = PixelWindow { x: 1000, y: 1000, w: 400, h: 300 };
        // a spot whose source is a long way off would need an enormous window: not granted
        let wide = spot_at(0.03, 0.04, 0.01, Some(Point::new(0.6, 0.0)));
        let g = window_for_reads(&with_spots(vec![wide]), &frame, 40_000, 30_000, ppl, win);
        assert!(g.w <= MAX_SPOT_SPAN && g.h <= MAX_SPOT_SPAN, "{g:?}");
        for bad in [f64::NAN, f64::INFINITY, 1e300, -1e300] {
            let s = spot_at(bad, bad, bad, Some(Point::new(bad, bad)));
            let g = window_for_reads(&with_spots(vec![s]), &frame, 40_000, 30_000, ppl, win);
            assert_eq!(g, win);
        }
        let empty = Spot { points: vec![], ..Default::default() };
        assert_eq!(window_for_reads(&with_spots(vec![empty]), &frame, 40_000, 30_000, ppl, win), win);
    }

    // Given an Auto Mask stroke reaching into the window, the window grows to hold all of it
    #[test]
    fn a_window_grows_to_hold_an_auto_mask_stroke() {
        use crate::PixelWindow;
        use lightcraft_develop::{BrushStroke, Mask, MaskComponent, MaskOp, MaskShape};
        let frame = Frame::new(4000, 3000, &DevelopSettings::default(), true);
        let ppl = frame.px_per_long(4000);
        let win = PixelWindow { x: 1000, y: 1000, w: 400, h: 300 };
        let stroke =
            |auto| BrushStroke { points: vec![Point::new(0.30, 0.38), Point::new(0.5, 0.38)], size: 0.01, auto_mask: auto, ..Default::default() };
        let mask = |auto| Mask {
            components: vec![MaskComponent {
                name: None,
                op: MaskOp::Add,
                invert: false,
                shape: MaskShape::Brush { strokes: vec![stroke(auto)] },
                depth: None,
            }],
            ..Default::default()
        };
        let plain = DevelopSettings { masks: vec![mask(false)], ..Default::default() };
        assert_eq!(window_for_reads(&plain, &frame, 4000, 3000, ppl, win), win, "a plain stroke reads nothing around it");
        let auto = DevelopSettings { masks: vec![mask(true)], ..Default::default() };
        let g = window_for_reads(&auto, &frame, 4000, 3000, ppl, win);
        // the dabs near the window, not the whole stroke (it runs on to x = 2000)
        assert!(g.x <= 1000 && g.x + g.w > 1400 && g.x + g.w < 1700, "{g:?}");
        // a window at the far end of a long stroke does not grow back along all of it
        let far = window_for_reads(&auto, &frame, 4000, 3000, ppl, PixelWindow { x: 1900, ..win });
        assert!(far.x > 1500, "{far:?}");
        // a hidden mask reads nothing
        let hidden = DevelopSettings { masks: vec![Mask { visible: false, ..auto.masks[0].clone() }], ..Default::default() };
        assert_eq!(window_for_reads(&hidden, &frame, 4000, 3000, ppl, win), win);
    }

    // Given a Heal box too big for the pinned heal's working memory, `apply` builds no distance plane
    // for it (this fork's edge match, which it falls back to, doesn't read one): `pinned::fits` is the guard
    #[test]
    fn an_oversized_heal_box_builds_no_distance_plane() {
        for (bw, bh) in [(MAX_SPOT_SPAN, MAX_SPOT_SPAN), (usize::MAX, 2)] {
            assert!(!pinned::fits(bw, bh), "{bw} × {bh}");
        }
        // a box that fits gets one
        assert!(pinned::fits(16, 8));
    }

    // Given a window that would have to grow past the cap, there is no answer (never a wrong one)
    #[test]
    fn a_window_that_cannot_hold_what_it_reads_is_refused() {
        use crate::PixelWindow;
        let frame = Frame::new(40_000, 30_000, &DevelopSettings::default(), true);
        let ppl = frame.px_per_long(40_000);
        let win = PixelWindow { x: 1000, y: 1000, w: 400, h: 300 };
        let far = with_spots(vec![spot_at(0.03, 0.04, 0.01, Some(Point::new(0.6, 0.0)))]);
        assert_eq!(window_for_reads_checked(&far, &frame, 40_000, 30_000, ppl, win), None);
        let near = with_spots(vec![spot_at(0.03, 0.04, 0.01, Some(Point::new(0.02, 0.0)))]);
        assert!(window_for_reads_checked(&near, &frame, 40_000, 30_000, ppl, win).is_some());
        // a spot that doesn't touch the window is no business of it, however far it reads
        let elsewhere = with_spots(vec![spot_at(0.9, 0.9, 0.01, Some(Point::new(-0.8, 0.0)))]);
        assert_eq!(window_for_reads_checked(&elsewhere, &frame, 40_000, 30_000, ppl, win), Some(win));
    }
}
