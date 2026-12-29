//! Output framing: user orientation, lens corrections and perspective ([`Warp`]), crop + straighten,
//! flips — and the mapping between output pixels and normalized coordinates (used by masks, spots and
//! on-canvas tools).
//!
//! Normalized coordinates (masks, spots, crop) refer to the *transformed* image: the oriented source after
//! lens correction and perspective, at the source's size. Everything is sampled in one resample.

use lightcraft_develop::{DevelopSettings, EmbeddedLens};
use lightcraft_geom::{Affine, CropGeometry, Homography, Orientation, Point, Rect};
use lightcraft_raster::resample::{Filter, resize, resize_view, resize_view_with, resize_with, weights};
use lightcraft_raster::{PixelView, Rgb32f, orient_map, par_rows};

use crate::optics::{Warp, reorient_lens};

/// Linear value of areas outside the source after a warp (a light neutral, like an empty canvas).
pub const BLANK: [f32; 3] = [0.55, 0.55, 0.55];

/// The geometric frame of a render.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    /// Source (EXIF-oriented) dimensions in pixels.
    pub src_w: usize,
    pub src_h: usize,
    /// Dimensions `(w, h)` (px) of the original uncropped photo when the source buffer is a
    /// smaller preview copy ([`crate::SourceInfo::native_size`]); `None` when the source buffer is the original.
    pub native_size: Option<(usize, usize)>,
    /// User orientation (Rotate Left/Right, Flip) on top of the source.
    pub orient: Orientation,
    /// Oriented dimensions.
    pub ow: f64,
    pub oh: f64,
    pub crop: CropGeometry,
    pub flip_h: bool,
    pub flip_v: bool,
    /// Lens corrections / perspective (None = identity).
    pub warp: Option<Warp>,
    /// Set when this frame draws only a window of a larger output (see [`Frame::window`]).
    pub view: Option<ViewWindow>,
    /// Generative Expand: the frame may show area past the photo, filled from the stored fill
    /// (see [`crate::expand`]). `None` with Expand off.
    pub expand: Option<crate::expand::Expansion>,
    /// Mask coordinates are on the photo before the warp ([`Frame::for_mask`],
    /// `lightcraft_develop::Mask::on_photo`); otherwise they are normalized coordinates of this
    /// frame's transformed image, like spots and the crop.
    pub masks_on_photo: bool,
    /// Brush Flow is coverage per brush radius travelled (process V16, [`crate::masks::flow_per_radius`]),
    /// not per dab.
    pub brush_flow_per_radius: bool,
    /// Filter of the area downscale ahead of the bilinear resample ([`Frame::sample`]); see
    /// [`crate::Downscale`].
    pub downscale: Filter,
    /// A brush stroke's edge is feathered as one dab's is (process V17, [`crate::masks::stroke_feather`]).
    pub brush_stroke_feather: bool,
}

/// Where a windowed [`Frame`]'s pixels sit in the full output: its offset and the full output's
/// size, for effects defined by the whole frame (post-crop vignette).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewWindow {
    pub x: f64,
    pub y: f64,
    pub full_w: f64,
    pub full_h: f64,
}

impl Frame {
    pub fn new(src_w: usize, src_h: usize, s: &DevelopSettings, apply_crop: bool) -> Frame {
        Frame::with_lens(src_w, src_h, s, apply_crop, None)
    }

    /// Like [`Frame::new`], with the source's embedded lens corrections (relative to the EXIF-oriented source).
    pub fn with_lens(src_w: usize, src_h: usize, s: &DevelopSettings, apply_crop: bool, lens: Option<&EmbeddedLens>) -> Frame {
        let orient = s.orientation;
        let (ow, oh) = if orient.swaps_axes() { (src_h as f64, src_w as f64) } else { (src_w as f64, src_h as f64) };
        let expand = s.crop.expand.then(|| crate::expand::Expansion::new(s.expand_fill.as_ref()));
        // bounded: a crop from a sidecar or an agent can reach far past the photo (issue #2555); with Expand, past the
        // photo grown by `EXPAND_MAX`
        let crop = if apply_crop && expand.is_some() {
            let e = lightcraft_geom::EXPAND_MAX;
            let k = 1.0 + 2.0 * e;
            let grown = s.crop.geometry.grown(e);
            let bounded = grown.bounded(ow * k, oh * k);
            // (a crop inside is left exactly as stored: the round trip through the grown frame would change its last bits)
            if bounded == grown { s.crop.geometry } else { bounded.shrunk(e) }
        } else if apply_crop {
            s.crop.geometry.bounded(ow, oh)
        } else if expand.is_some() {
            // the crop tool with Expand on shows room around the photo, and the crop and fill
            CropGeometry { rect: crate::expand::view_rect(s, ow, oh), angle: 0.0 }
        } else {
            CropGeometry::default()
        };
        let lens = lens.map(|l| reorient_lens(l, orient, src_w as f64, src_h as f64));
        let mut warp = Warp::from_settings(ow, oh, s, lens.as_ref());
        let persp = perspective(s, ow, oh);
        if persp != Homography::IDENTITY
            && let Some(inv) = persp.inverse()
        {
            warp.persp = persp;
            warp.persp_inv = inv;
        }
        let mut f = Frame {
            src_w,
            src_h,
            native_size: None,
            orient,
            ow,
            oh,
            crop,
            // a flip is not part of the crop: the crop tool's uncropped view shows it too
            flip_h: s.crop.flip_h,
            flip_v: s.crop.flip_v,
            warp: (!warp.is_identity()).then_some(warp),
            view: None,
            expand,
            masks_on_photo: false,
            brush_flow_per_radius: crate::masks::flow_per_radius(s),
            downscale: Filter::Mitchell,
            brush_stroke_feather: crate::masks::stroke_feather(s),
        };
        // (with Expand, area past the warped photo is what the fill is for; perspective is kept inside the photo with
        // Constrain Crop, and with the lens profile on too, as before)
        if apply_crop && !s.crop.expand {
            f.constrain_to_image(s.constrains_crop());
        }
        f
    }

    /// Shrink the crop about its centre until it contains no area outside the warped source. Lens
    /// corrections (profile, embedded camera warp, manual distortion, lateral CA) always do this, as
    /// a corrected lens never shows the blank past the photo's edge (issue #2361); perspective only
    /// with "Constrain Crop" (`with_persp`), so a keystone fix can keep its corners.
    pub(crate) fn constrain_to_image(&mut self, with_persp: bool) {
        let Some(full) = self.warp.as_ref().filter(|w| w.moves_pixels()) else { return };
        let optics;
        let wp = if with_persp || full.persp == Homography::IDENTITY {
            full
        } else {
            let mut o = full.clone();
            o.persp = Homography::IDENTITY;
            o.persp_inv = Homography::IDENTITY;
            optics = o;
            &optics
        };
        if !wp.moves_pixels() {
            return;
        }
        let planes: &[usize] = if wp.per_channel() { &[0, 1, 2] } else { &[1] };
        let a = self.crop.output_to_source(self.ow, self.oh, 1.0, 1.0);
        let (w, h) = (self.ow, self.oh);
        let fits = |t: f64| {
            (0..=48).all(|i| {
                let u = i as f64 / 48.0;
                [(u, 0.0), (u, 1.0), (0.0, u), (1.0, u)].iter().all(|&(x, y)| {
                    let p = Point::new(0.5 + t * (x - 0.5), 0.5 + t * (y - 0.5));
                    planes.iter().all(|&ch| {
                        let s = wp.to_source(a.apply(p), ch);
                        s.x >= -1e-6 * w && s.y >= -1e-6 * h && s.x <= w * (1.0 + 1e-6) && s.y <= h * (1.0 + 1e-6)
                    })
                })
            })
        };
        if fits(1.0) {
            return;
        }
        let (mut lo, mut hi) = (0.0, 1.0);
        for _ in 0..30 {
            let m = (lo + hi) / 2.0;
            if fits(m) { lo = m } else { hi = m }
        }
        let t = lo.max(0.02);
        let r = self.crop.rect;
        self.crop.rect = Rect::from_center(r.center(), r.width() * t, r.height() * t);
    }

    /// Long edge, in pixels, of the whole output this frame draws (its own size unless it is a
    /// window of a larger one): what size-relative effects (noise reduction, edge refinement)
    /// must scale with, so a window matches the same pixels of the whole render.
    pub fn output_long(&self, w: usize, h: usize) -> usize {
        self.view.map_or(w.max(h), |v| v.full_w.max(v.full_h) as usize)
    }

    /// This frame narrowed to `win` of its `full_w × full_h` output: the same mapping, but the
    /// output is only that window (the crop rectangle shrinks to it; flips are as drawn).
    pub fn window(&self, full_w: usize, full_h: usize, win: crate::PixelWindow) -> Frame {
        self.window_at(full_w, full_h, [win.x, win.y, win.x + win.w, win.y + win.h].map(|v| v as f64))
    }

    /// [`Frame::window`] for the window `x0, y0, x1, y1` of the output, which may reach past it (the photo around a crop).
    pub fn window_at(&self, full_w: usize, full_h: usize, win: [f64; 4]) -> Frame {
        let (fw, fh) = (full_w.max(1) as f64, full_h.max(1) as f64);
        let (x0, x1) = (win[0] / fw, win[2] / fw);
        let (y0, y1) = (win[1] / fh, win[3] / fh);
        // flips happen on the output before it maps onto the crop: undo them for the range
        let (x0, x1) = if self.flip_h { (1.0 - x1, 1.0 - x0) } else { (x0, x1) };
        let (y0, y1) = if self.flip_v { (1.0 - y1, 1.0 - y0) } else { (y0, y1) };
        let r = self.crop.rect;
        let (rw, rh) = (r.width(), r.height());
        let mut f = self.clone();
        f.crop.rect = Rect { x0: r.x0 + x0 * rw, y0: r.y0 + y0 * rh, x1: r.x0 + x1 * rw, y1: r.y0 + y1 * rh };
        f.view = Some(ViewWindow { x: win[0], y: win[1], full_w: fw, full_h: fh });
        f
    }

    /// Whether each pixel of a `w × h` output of this frame shows the photo, not the blank canvas past it (as a warp
    /// decides it, [`crate::optics::Warp::covers`]; without one, when all of the pixel lies on the photo). A pixel
    /// whose centre was at most half a pixel past the photo used to count: the first one past an uncropped photo's
    /// edge at its own size, sampled half from the blank, which a Remove by the edge copied in as a dark line.
    pub fn shows_photo(&self, w: usize, h: usize) -> Vec<bool> {
        let o2t = self.out_to_oriented(w, h);
        let (ow, oh) = (self.ow, self.oh);
        const EPS: f64 = 1e-3;
        (0..w.saturating_mul(h))
            .map(|i| match &self.warp {
                Some(wp) => wp.covers(&o2t, i % w, i / w),
                None => [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)].iter().all(|(dx, dy)| {
                    let p = o2t.apply(Point::new((i % w) as f64 + dx, (i / w) as f64 + dy));
                    p.x >= -EPS && p.y >= -EPS && p.x <= ow + EPS && p.y <= oh + EPS
                }),
            })
            .collect()
    }

    /// Add automatically estimated lateral CA (`[α_R, α_B]`, see [`crate::optics::estimate_lateral_ca`]).
    pub fn add_lateral_ca(&mut self, ca: [f64; 2]) {
        if ca == [0.0; 2] {
            return;
        }
        let w = self.warp.get_or_insert_with(|| Warp::identity(self.ow, self.oh));
        w.ca[0] += ca[0];
        w.ca[2] += ca[1];
    }

    /// Constrain a trial crop when the final pixels are not available to
    /// measure lateral CA. The outermost possible red and blue samples
    /// protect both edges, since the scale is applied about the image centre.
    /// `smallest_edge` is the long edge of the smallest source level that
    /// can supply the estimate. The crop stays in native coordinates.
    pub fn constrain_for_unmeasured_ca(&mut self, with_persp: bool, smallest_edge: usize) {
        self.add_lateral_ca([crate::optics::lateral_ca_bound(self.src_w, self.src_h, smallest_edge); 2]);
        self.constrain_to_image(with_persp);
    }

    /// Map a point of the transformed image (normalized) to the lens-corrected, pre-perspective image (normalized).
    pub fn transformed_to_corrected(&self, p: Point) -> Point {
        match &self.warp {
            Some(w) => {
                let q = w.to_corrected(Point::new(p.x * self.ow, p.y * self.oh));
                Point::new(q.x / self.ow, q.y / self.oh)
            }
            None => p,
        }
    }

    /// Inverse of [`Frame::transformed_to_corrected`].
    pub fn corrected_to_transformed(&self, p: Point) -> Point {
        match &self.warp {
            Some(w) => {
                let q = w.from_corrected(Point::new(p.x * self.ow, p.y * self.oh));
                Point::new(q.x / self.ow, q.y / self.oh)
            }
            None => p,
        }
    }

    /// Aspect ratio (w/h) of the output. A crop narrower than a source pixel (or of no size, from
    /// an agent or a sidecar) counts each side as one pixel, so the aspect stays finite: 0/0 made
    /// it NaN, and the loupe laid the photo out at a NaN size.
    pub fn aspect(&self) -> f64 {
        let r = self.crop.rect_px(self.ow, self.oh);
        r.width().max(1.0) / r.height().max(1.0)
    }

    /// Size of the (cropped) output at the source's own resolution, in pixels.
    pub fn native_size(&self) -> (f64, f64) {
        let r = self.crop.rect_px(self.ow, self.oh);
        (r.width(), r.height())
    }

    pub fn fit(&self, max_w: usize, max_h: usize) -> (usize, usize) {
        let a = self.aspect();
        let (mw, mh) = (max_w.max(1) as f64, max_h.max(1) as f64);
        // a box that is already this aspect up to rounding (an export size) is the size: fitting
        // into it again rounds twice and can lose a pixel of the edge that was asked for.
        if (mw - 0.5) / a <= mh + 0.5 && (mw + 0.5) / a >= mh - 0.5 {
            return (max_w.max(1), max_h.max(1));
        }
        let (w, h) = if mw / mh > a { (mh * a, mh) } else { (mw, mw / a) };
        ((w.round() as usize).max(1), (h.round() as usize).max(1))
    }

    /// Output pixels per unit of the oriented image's long edge.
    pub fn px_per_long(&self, out_w: usize) -> f64 {
        let r = self.crop.rect_px(self.ow, self.oh);
        out_w as f64 / r.width() * self.ow.max(self.oh)
    }

    /// Affine from output pixel coordinates to oriented-image pixel coordinates.
    pub fn out_to_oriented(&self, out_w: usize, out_h: usize) -> Affine {
        let (w, h) = (out_w as f64, out_h as f64);
        let mut flip = Affine::IDENTITY;
        if self.flip_h {
            flip = Affine([-1.0, 0.0, 0.0, 1.0, w, 0.0]) * flip;
        }
        if self.flip_v {
            flip = Affine([1.0, 0.0, 0.0, -1.0, 0.0, h]) * flip;
        }
        self.crop.output_to_source(self.ow, self.oh, w, h) * flip
    }

    /// Map an output pixel to normalized oriented-image coordinates (0..1).
    pub fn out_to_norm(&self, out_w: usize, out_h: usize) -> Affine {
        Affine::scale(1.0 / self.ow, 1.0 / self.oh) * self.out_to_oriented(out_w, out_h)
    }

    /// Normalized oriented coords → output pixel (inverse of `out_to_norm`).
    pub fn norm_to_out(&self, out_w: usize, out_h: usize) -> Affine {
        self.out_to_norm(out_w, out_h).inverse().unwrap_or(Affine::IDENTITY)
    }

    /// This frame for evaluating mask `m`: whether its coordinates are on the photo before the
    /// warp ([`lightcraft_develop::Mask::on_photo`]).
    pub fn for_mask(&self, on_photo: bool) -> std::borrow::Cow<'_, Frame> {
        if self.masks_on_photo == on_photo {
            std::borrow::Cow::Borrowed(self)
        } else {
            std::borrow::Cow::Owned(Frame { masks_on_photo: on_photo, ..self.clone() })
        }
    }

    /// The warp mask coordinates go through: the lens / perspective warp when masks are on the
    /// photo and the warp moves pixels, else none (mask coordinates are then this frame's
    /// normalized coordinates).
    pub fn mask_warp(&self) -> Option<&Warp> {
        self.warp.as_ref().filter(|w| self.masks_on_photo && w.moves_pixels())
    }

    /// Output pixel → mask coordinates (see [`Frame::masks_on_photo`]).
    pub fn out_to_mask(&self, out_w: usize, out_h: usize) -> MaskMap {
        MaskMap {
            o2t: self.out_to_oriented(out_w, out_h),
            to_norm: self.out_to_norm(out_w, out_h),
            ow: self.ow,
            oh: self.oh,
            warp: self.mask_warp().cloned(),
        }
    }

    /// Mask coordinates → output pixel (the inverse of [`Frame::out_to_mask`]); `None` for a
    /// point the warp can't invert (far outside a strong one), which has no place in the output.
    pub fn mask_to_out(&self, out_w: usize, out_h: usize) -> impl Fn(Point) -> Option<Point> + use<> {
        let to_out = self.norm_to_out(out_w, out_h);
        let (warp, ow, oh) = (self.mask_warp().cloned(), self.ow, self.oh);
        move |n: Point| match &warp {
            Some(w) => w.from_source(Point::new(n.x * ow, n.y * oh)).map(|t| to_out.apply(Point::new(t.x / ow, t.y / oh))),
            None => Some(to_out.apply(n)),
        }
    }

    /// Normalized coordinates of this frame's transformed image → mask coordinates.
    pub fn norm_to_mask(&self, n: Point) -> Point {
        match self.mask_warp() {
            Some(w) => {
                let s = w.to_source(Point::new(n.x * self.ow, n.y * self.oh), 1);
                Point::new(s.x / self.ow, s.y / self.oh)
            }
            None => n,
        }
    }

    /// Mask coordinates → normalized coordinates of this frame's transformed image.
    pub fn mask_to_norm(&self, n: Point) -> Point {
        mask_to_norm(self.mask_warp(), self.ow, self.oh, n)
    }

    /// Convert normalized oriented coordinates to "long-edge units" (isotropic), used by mask shapes.
    pub fn norm_to_long(&self, p: Point) -> Point {
        let l = self.ow.max(self.oh);
        Point::new(p.x * self.ow / l, p.y * self.oh / l)
    }

    /// How [`Frame::sample`] resamples a (EXIF-oriented) source of `src_w × src_h` into `w × h`.
    pub fn sample_plan(&self, src_w: usize, src_h: usize, w: usize, h: usize) -> SamplePlan {
        let (ow, oh) = if self.orient.swaps_axes() { (src_h, src_w) } else { (src_w, src_h) };
        let crop_px = self.crop.rect_px(self.ow, self.oh);
        // the larger of the two axes' reductions: the prefilter then takes every axis at least as small
        // as its output needs, so the bilinear pass after it never minifies (and aliases) either one
        let k = (crop_px.width() / w as f64).max(crop_px.height() / h as f64);
        // Sharp exports use their selected filter for every downscale; keep smooth previews' threshold.
        let threshold = if self.downscale == Filter::Lanczos3 { 1.0 } else { 1.25 };
        let prefilter = (k > threshold).then(|| (((ow as f64 / k).round() as usize).max(1), ((oh as f64 / k).round() as usize).max(1)));
        let (bw, bh) = prefilter.unwrap_or((ow, oh));
        let (sx, sy) = (bw as f64 / ow as f64, bh as f64 / oh as f64);
        let mode = if self.warp.is_some() {
            SampleMode::Warp(self.out_to_oriented(w, h))
        } else if self.crop.is_identity() && !self.flip_h && !self.flip_v && bw == w && bh == h {
            SampleMode::Copy
        } else {
            SampleMode::Affine(Affine::scale(sx, sy) * self.out_to_oriented(w, h))
        };
        SamplePlan { ow, oh, prefilter, filter: self.downscale, sx, sy, mode }
    }

    /// The part of the source that [`Frame::sample`] of `w × h` reads with `plan`, when it can be bounded and is
    /// not the whole image (a window of a zoomed view: a small part of a big original). `None`: the whole source.
    pub fn source_cut(&self, plan: &SamplePlan, w: usize, h: usize) -> Option<SourceCut> {
        let (bw, bh) = plan.prefilter.unwrap_or((plan.ow, plan.oh));
        let corners = |xf: &Affine| {
            let ps =
                [(0.5, 0.5), (w as f64 - 0.5, 0.5), (0.5, h as f64 - 0.5), (w as f64 - 0.5, h as f64 - 0.5)].map(|(x, y)| xf.apply(Point::new(x, y)));
            let (xs, ys) = (ps.map(|p| p.x), ps.map(|p| p.y));
            let (min, max) =
                (|v: [f64; 4]| v.into_iter().fold(f64::INFINITY, f64::min), |v: [f64; 4]| v.into_iter().fold(f64::NEG_INFINITY, f64::max));
            Some([min(xs), min(ys), max(xs), max(ys)])
        };
        let b = match (&plan.mode, self.warp.as_ref()) {
            (SampleMode::Copy, _) => None,
            (SampleMode::Affine(xf), _) => corners(xf),
            (SampleMode::Warp(o2t), None) => corners(&(Affine::scale(plan.sx, plan.sy) * *o2t)),
            (SampleMode::Warp(o2t), Some(wp)) => {
                wp.source_bounds(o2t, w, h, self.expands()).map(|[x0, y0, x1, y1]| [x0 * plan.sx, y0 * plan.sy, x1 * plan.sx, y1 * plan.sy])
            }
        }?;
        if !b.iter().all(|v| v.is_finite()) || w == 0 || h == 0 {
            return None;
        }
        // a bilinear sample at p reads pixels ⌊p − 0.5⌋ and the one after; one more each way for the GPU's f32
        let lo = |v: f64, n: usize| ((v - 0.5).floor() - 1.0).clamp(0.0, n as f64) as usize;
        let hi = |v: f64, n: usize| ((v - 0.5).floor() + 3.0).clamp(0.0, n as f64) as usize;
        let base = [lo(b[0], bw), lo(b[1], bh), hi(b[2], bw), hi(b[3], bh)];
        if base[2] <= base[0] || base[3] <= base[1] || base == [0, 0, bw, bh] {
            return None;
        }
        let src = match plan.prefilter {
            None => base,
            Some((pw, ph)) => {
                // the oriented pixels the prefilter's taps for those reach
                let span = |n: usize, m: usize, a: usize, b: usize| {
                    let w = weights(n, m, plan.filter);
                    let taps = w.get(a..b)?;
                    Some((taps.iter().map(|t| t.0).min()?, taps.iter().map(|t| t.0 + t.1.len()).max()?))
                };
                let ((x0, x1), (y0, y1)) = (span(plan.ow, pw, base[0], base[2])?, span(plan.oh, ph, base[1], base[3])?);
                [x0, y0, x1, y1]
            }
        };
        Some(SourceCut { base, src })
    }

    /// Sample the source into a `w × h` output buffer: orientation, crop, rotation, flips — one
    /// bilinear resample from a pre-filtered (area-downscaled) copy, so minification never aliases.
    ///
    /// A source in half floats ([`PixelView::F16`]) is read the same way, the part a window reads widened to floats
    /// as it is read; only a sample that reads it all at full size (a whole-frame 1:1 render) widens it whole.
    pub fn sample<'a>(&self, src: impl Into<PixelView<'a>>, w: usize, h: usize) -> Rgb32f {
        let src: PixelView<'a> = src.into();
        let plan = self.sample_plan(src.width(), src.height(), w, h);
        let half = matches!(src, PixelView::F16(_));
        // a window of a big original reads a small part of it: only that part is oriented and prefiltered
        // (the same pixels; read in place when there is neither to do, and widened when it is in half floats)
        let cut = if half || self.orient != Orientation::Normal || plan.prefilter.is_some() { self.source_cut(&plan, w, h) } else { None };
        let (base, off) = match cut {
            Some(c) => (std::borrow::Cow::Owned(c.base(src, self.orient, &plan)), [c.base[0] as f32, c.base[1] as f32]),
            None => {
                let base = match (plan.prefilter, self.orient) {
                    // (an upright picture is prefiltered from its rows as they are, half floats widened row by row)
                    (Some((nw, nh)), Orientation::Normal) => std::borrow::Cow::Owned(resize_view(src, nw, nh, self.downscale)),
                    (Some((nw, nh)), o) => std::borrow::Cow::Owned(resize(&oriented(src, o), nw, nh, self.downscale)),
                    (None, Orientation::Normal) => src.to_f32(),
                    (None, o) => std::borrow::Cow::Owned(oriented(src, o)),
                };
                (base, [0.0; 2])
            }
        };
        self.sample_base(base, off, plan, w, h)
    }

    /// [`Frame::sample`] of each of `windows` of this frame at its `full_w × full_h` output size: the
    /// same pixels, with the source oriented and prefiltered once for all of them rather than per window.
    pub fn sample_windows(&self, src: &Rgb32f, full_w: usize, full_h: usize, windows: &[crate::PixelWindow]) -> Vec<Rgb32f> {
        let oriented = if self.orient == Orientation::Normal { None } else { Some(src.oriented(self.orient)) };
        let o = oriented.as_ref().unwrap_or(src);
        let plans: Vec<(Frame, SamplePlan)> = windows
            .iter()
            .map(|t| {
                let frame = if (t.w, t.h) == (full_w, full_h) { self.clone() } else { self.window(full_w, full_h, *t) };
                let plan = frame.sample_plan(src.width, src.height, t.w, t.h);
                (frame, plan)
            })
            .collect();
        let mut bases: Vec<((usize, usize), Rgb32f)> = Vec::new();
        for dims in plans.iter().filter_map(|p| p.1.prefilter) {
            if !bases.iter().any(|b| b.0 == dims) {
                bases.push((dims, resize(o, dims.0, dims.1, self.downscale)));
            }
        }
        plans
            .into_iter()
            .zip(windows)
            .map(|((frame, plan), t)| {
                let base = match plan.prefilter.and_then(|dims| bases.iter().find(|b| b.0 == dims)) {
                    Some(b) => std::borrow::Cow::Borrowed(&b.1),
                    None => std::borrow::Cow::Borrowed(o),
                };
                frame.sample_base(base, [0.0; 2], plan, t.w, t.h)
            })
            .collect()
    }

    /// Where [`Frame::sample`] into a `w × h` output reads each plane of an output pixel from, in pixels of
    /// the `src_w × src_h` source. `None` when its reads are not single source points: a turned source, or
    /// a prefiltered (downscaled) one.
    pub fn source_map(&self, src_w: usize, src_h: usize, w: usize, h: usize) -> Option<SourceMap> {
        if self.orient != Orientation::Normal {
            return None;
        }
        let plan = self.sample_plan(src_w, src_h, w, h);
        if plan.prefilter.is_some() {
            return None;
        }
        Some(SourceMap { plan, warp: self.warp.clone() })
    }

    /// The sampling of [`Frame::sample`] from the oriented, prefiltered source `base`, whose pixel `(0, 0)` is the
    /// prefiltered source's pixel `off` (a cut of it, [`Frame::source_cut`]; `[0, 0]`: all of it).
    fn sample_base(&self, base: std::borrow::Cow<'_, Rgb32f>, off: [f32; 2], plan: SamplePlan, w: usize, h: usize) -> Rgb32f {
        let affine = |xf: Affine| {
            let mut out = Rgb32f::new(w, h);
            par_rows(&mut out.data, w, |y, row| {
                for (x, px) in row.iter_mut().enumerate() {
                    let p = xf.apply(Point::new(x as f64 + 0.5, y as f64 + 0.5));
                    *px = base.sample_bilinear(p.x as f32 - off[0], p.y as f32 - off[1]);
                }
            });
            out
        };
        let mut out = match (plan.mode, self.warp.as_ref()) {
            // (a copy is the whole photo: nothing past it)
            (SampleMode::Copy, _) => return base.into_owned(),
            (SampleMode::Warp(o2t), Some(warp)) => sample_warped(&base, off, plan.sx, plan.sy, warp, o2t, w, h, self.expands()),
            // `sample_plan` plans a warp only when there is one; without it the same mapping is affine
            (SampleMode::Warp(o2t), None) => affine(Affine::scale(plan.sx, plan.sy) * o2t),
            (SampleMode::Affine(xf), _) => affine(xf),
        };
        if let Some(ex) = &self.expand {
            crate::expand::composite(self, ex, &mut out);
        }
        out
    }

    /// Whether this frame may show area past the photo (Generative Expand on).
    pub fn expands(&self) -> bool {
        self.expand.is_some()
    }

    /// The crop rectangle as a quad in normalized oriented coordinates (for overlays).
    pub fn crop_quad_norm(&self) -> [Point; 4] {
        let r = self.crop.rect_px(self.ow, self.oh);
        let back = Affine::rotate_about(-self.crop.angle.to_radians(), Point::new(self.ow / 2.0, self.oh / 2.0));
        r.corners().map(|p| {
            let q = back.apply(p);
            Point::new(q.x / self.ow, q.y / self.oh)
        })
    }
}

/// Mask coordinates `n` (on the photo before `warp`, normalized to `ow × oh`) → normalized
/// transformed coordinates. A point the warp can't invert (far outside a strong one) stays put.
fn mask_to_norm(warp: Option<&Warp>, ow: f64, oh: f64, n: Point) -> Point {
    match warp.and_then(|w| w.from_source(Point::new(n.x * ow, n.y * oh))) {
        Some(t) => Point::new(t.x / ow, t.y / oh),
        None => n,
    }
}

/// Output pixel → mask coordinates of a frame ([`Frame::out_to_mask`]).
#[derive(Clone, Debug)]
pub struct MaskMap {
    /// Output px → transformed px, and → normalized transformed coordinates.
    o2t: Affine,
    to_norm: Affine,
    ow: f64,
    oh: f64,
    warp: Option<Warp>,
}

impl MaskMap {
    /// The mask coordinates at output position `p` (px; pixel centres at `x + 0.5`).
    #[inline]
    pub fn apply(&self, p: Point) -> Point {
        match &self.warp {
            Some(w) => {
                let s = w.to_source(self.o2t.apply(p), 1);
                Point::new(s.x / self.ow, s.y / self.oh)
            }
            None => self.to_norm.apply(p),
        }
    }
}

/// Output pixel → the source position each plane is read from ([`Frame::source_map`]).
#[derive(Clone, Debug)]
pub struct SourceMap {
    plan: SamplePlan,
    warp: Option<Warp>,
}

impl SourceMap {
    /// Where plane `ch` of output pixel `(x, y)` is read from, in source pixels (pixel centres at `.5`);
    /// `None` where the output shows no photo.
    pub fn at(&self, x: usize, y: usize, ch: usize) -> Option<Point> {
        let centre = Point::new(x as f64 + 0.5, y as f64 + 0.5);
        let (sx, sy) = (self.plan.sx, self.plan.sy);
        match (&self.plan.mode, self.warp.as_ref()) {
            (SampleMode::Copy, _) => Some(centre),
            (SampleMode::Warp(o2t), Some(wp)) => {
                let (c, g) = wp.frame(o2t, x, y)?;
                let q = if ch != 1 && wp.per_channel() { wp.corrected_to_source(c, ch) } else { g };
                Some(Point::new(q.x * sx, q.y * sy))
            }
            (SampleMode::Warp(o2t), None) => Some((Affine::scale(sx, sy) * *o2t).apply(centre)),
            (SampleMode::Affine(xf), _) => Some(xf.apply(centre)),
        }
    }

    /// Whether every plane of every pixel is read from the same pixel of the source.
    pub fn is_identity(&self) -> bool {
        matches!(self.plan.mode, SampleMode::Copy)
    }
}

/// How a render resamples its source (see [`Frame::sample_plan`]).
#[derive(Clone, Debug)]
pub struct SamplePlan {
    /// Oriented source size.
    pub ow: usize,
    pub oh: usize,
    /// Size of the prefilter ([`Frame::downscale`]: area downscale before the bilinear resample), if any.
    pub prefilter: Option<(usize, usize)>,
    /// The prefilter's filter ([`Frame::downscale`]), which a [`SourceCut`] makes its taps with too.
    pub filter: Filter,
    /// Oriented-source px → prefiltered px.
    pub sx: f64,
    pub sy: f64,
    pub mode: SampleMode,
}

/// `src` turned upright by `o`, in floats (half floats widened as they are read: one float copy, not two).
fn oriented(src: PixelView<'_>, o: Orientation) -> Rgb32f {
    match src {
        PixelView::F32(i) => i.oriented(o),
        PixelView::F16(_) => {
            let (w, h) = if o.swaps_axes() { (src.height(), src.width()) } else { (src.width(), src.height()) };
            SourceCut { base: [0, 0, w, h], src: [0, 0, w, h] }.cut(src, o)
        }
    }
}

/// The part of the source a sample reads ([`Frame::source_cut`]): what a window of a big original is made from,
/// instead of orienting, prefiltering (and on the GPU, uploading) the whole image. The same pixels as the
/// whole-image path: the base is the whole prefilter's pixels, made with its taps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceCut {
    /// The base pixels the sample reads, `[x0, y0, x1, y1]` (end exclusive): prefiltered pixels, or oriented
    /// source pixels without a prefilter.
    pub base: [usize; 4],
    /// The oriented source pixels those are made from (the prefilter's taps), `[x0, y0, x1, y1]`.
    pub src: [usize; 4],
}

impl SourceCut {
    /// The base's size.
    pub fn base_size(&self) -> (usize, usize) {
        (self.base[2].saturating_sub(self.base[0]), self.base[3].saturating_sub(self.base[1]))
    }

    /// The oriented source pixels' size.
    pub fn src_size(&self) -> (usize, usize) {
        (self.src[2].saturating_sub(self.src[0]), self.src[3].saturating_sub(self.src[1]))
    }

    /// The oriented pixels [`Self::src`] of `img` (the frame's orientation `orient` on top of it), as
    /// `img.oriented(orient)` holds them.
    pub fn cut<'a>(&self, img: impl Into<PixelView<'a>>, orient: Orientation) -> Rgb32f {
        let img: PixelView<'a> = img.into();
        let (w, h) = self.src_size();
        let [x0, y0, ..] = self.src;
        if orient == Orientation::Normal {
            let mut out = img.region(x0, y0, x0 + w, y0 + h);
            if (out.width, out.height) != (w, h) {
                // (a cut past the picture reads black there, as it always did)
                let mut padded = Rgb32f::new(w, h);
                for (dst, src) in padded.data.chunks_mut(w.max(1)).zip(out.data.chunks(out.width.max(1))) {
                    dst.iter_mut().zip(src).for_each(|(d, s)| *d = *s);
                }
                out = padded;
            }
            return out;
        }
        let mut out = Rgb32f::new(w, h);
        let (iw, ih) = (img.width(), img.height());
        let m = orient_map(orient, iw, ih);
        par_rows(&mut out.data, w, |y, row| {
            let oy = (y0 + y) as i64;
            for (x, px) in row.iter_mut().enumerate() {
                let ox = (x0 + x) as i64;
                let (sx, sy) = (m[0] * ox + m[1] * oy + m[2], m[3] * ox + m[4] * oy + m[5]);
                if let (Ok(sx), Ok(sy)) = (usize::try_from(sx), usize::try_from(sy))
                    && let Some(v) = img.get(sx, sy)
                {
                    *px = v;
                }
            }
        });
        out
    }

    /// The prefilter's taps for the base pixels (`None` without one), columns then rows, as indices into the
    /// oriented source from `from` on.
    fn taps(&self, plan: &SamplePlan, from: [usize; 2]) -> Option<[Vec<(usize, Vec<f32>)>; 2]> {
        let (pw, ph) = plan.prefilter?;
        let part = |n: usize, m: usize, a: usize, b: usize, from: usize| {
            weights(n, m, plan.filter).into_iter().skip(a).take(b.saturating_sub(a)).map(|(lo, w)| (lo.saturating_sub(from), w)).collect::<Vec<_>>()
        };
        Some([part(plan.ow, pw, self.base[0], self.base[2], from[0]), part(plan.oh, ph, self.base[1], self.base[3], from[1])])
    }

    /// The base pixels of `img` (`orient` on top of it): its cut, prefiltered (an upright image's rows are read in
    /// place: a window of a frame two thirds of a 48 MP original's size holds no 290 MB cut).
    pub fn base<'a>(&self, img: impl Into<PixelView<'a>>, orient: Orientation, plan: &SamplePlan) -> Rgb32f {
        let img: PixelView<'a> = img.into();
        match orient {
            Orientation::Normal => match self.taps(plan, [0, self.src[1]]) {
                Some([wx, wy]) => resize_view_with(img, self.src[1]..self.src[3], &wx, &wy),
                None => self.cut(img, orient),
            },
            _ => {
                let cut = self.cut(img, orient);
                match self.taps(plan, [self.src[0], self.src[1]]) {
                    Some([wx, wy]) => resize_with(&cut, 0..cut.height, &wx, &wy),
                    None => cut,
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum SampleMode {
    /// The (prefiltered) oriented source is the output.
    Copy,
    /// Bilinear through this affine (output px → prefiltered px).
    Affine(Affine),
    /// Through the warp; the affine maps output px → transformed px.
    Warp(Affine),
}

/// The perspective homography of the settings (Upright, then the manual Transform sliders), lens-corrected →
/// transformed, in centred coordinates.
pub fn perspective(s: &DevelopSettings, ow: f64, oh: f64) -> Homography {
    if !s.section_enabled("geometry") {
        return Homography::IDENTITY;
    }
    crate::transform::manual(&s.geometry).mul(&crate::upright::homography(&s.geometry, ow, oh))
}

/// One resample through the warp: `o2t` maps output px → transformed px, the warp maps those to source px
/// (scaled by `sx, sy` into the base, of which `base` holds the part from `off` on). Past the image is the blank canvas,
/// or with `held` (Generative Expand on) the image's nearest edge: every stage after this reads the pixels round a
/// pixel, and a glow or a local tone took the canvas for light of the photo's (HB-1113). What shows nothing is cleared
/// at the end ([`crate::expand::mark_missing`]).
#[allow(clippy::too_many_arguments)]
fn sample_warped(base: &Rgb32f, off: [f32; 2], sx: f64, sy: f64, wp: &Warp, o2t: Affine, w: usize, h: usize, held: bool) -> Rgb32f {
    let per_channel = wp.per_channel();
    let gain = wp.has_gain();
    let mut out = Rgb32f::new(w, h);
    par_rows(&mut out.data, w, |y, row| {
        for (x, px) in row.iter_mut().enumerate() {
            let (c, g) = match wp.frame(&o2t, x, y) {
                Some((c, g)) => (Some(c), g),
                None if held => (None, wp.edge_pos(&o2t, x, y)),
                None => {
                    *px = BLANK;
                    continue;
                }
            };
            let mut v = base.sample_bilinear((g.x * sx) as f32 - off[0], (g.y * sy) as f32 - off[1]);
            if let Some(c) = c.filter(|_| per_channel) {
                for ch in [0usize, 2] {
                    let q = wp.corrected_to_source(c, ch);
                    v[ch] = base.sample_bilinear((q.x * sx) as f32 - off[0], (q.y * sy) as f32 - off[1])[ch];
                }
            }
            if gain {
                let k = wp.gain(g);
                v = v.map(|c| c * k);
            }
            *px = v;
        }
    });
    out
}

/// Whole-image rectangle in normalized coordinates.
pub const FULL: Rect = Rect::UNIT;

#[cfg(test)]
mod tests {
    use super::*;

    /// Issue #2555: a turned crop rect of 0..1000 (from a sidecar or an agent) made the native size
    /// of a 6000 × 4000 photo ~2.4·10¹³ pixels, which a full-size export allocated.
    #[test]
    fn a_crop_far_past_the_photo_keeps_the_native_size_near_the_source() {
        let mut s = DevelopSettings::default();
        s.crop.geometry = lightcraft_geom::CropGeometry { rect: lightcraft_geom::Rect::new(0.0, 0.0, 1000.0, 1000.0), angle: 5.0 };
        let (w, h) = crate::native_output_size(6000, 4000, &s);
        assert!(w <= 12_000.0 && h <= 8_000.0, "{w} x {h}");
        // an untouched photo is its own size
        assert_eq!(crate::native_output_size(6000, 4000, &DevelopSettings::default()), (6000.0, 4000.0));
    }

    #[test]
    fn default_frame_is_identity() {
        let s = DevelopSettings::default();
        let f = Frame::new(300, 200, &s, true);
        assert_eq!(f.fit(3000, 3000), (3000, 2000));
        let m = f.out_to_norm(300, 200);
        let p = m.apply(Point::new(150.0, 100.0));
        assert!((p.x - 0.5).abs() < 1e-9 && (p.y - 0.5).abs() < 1e-9);
        assert!((f.px_per_long(300) - 300.0).abs() < 1e-9);
    }

    /// Past an uncropped photo drawn at its own size nothing shows the photo, the first pixel past its edge included
    /// (its centre is half a pixel past, and it used to count); past a crop's edge the photo the crop leaves out does.
    #[test]
    fn only_pixels_wholly_on_the_photo_show_it() {
        let f = Frame::new(100, 80, &DevelopSettings::default(), true);
        let past = f.window_at(100, 80, [90.0, 70.0, 110.0, 90.0]);
        let shows = past.shows_photo(20, 20);
        for (i, s) in shows.iter().enumerate() {
            assert_eq!(*s, i % 20 < 10 && i / 20 < 10, "pixel ({}, {}) of the window", 90 + i % 20, 70 + i / 20);
        }
        let mut s = DevelopSettings::default();
        s.crop.geometry.rect = lightcraft_geom::Rect::new(0.25, 0.25, 0.75, 0.75);
        let cropped = Frame::new(100, 80, &s, true).window_at(50, 40, [40.0, 30.0, 60.0, 50.0]);
        assert!(cropped.shows_photo(20, 20).iter().all(|s| *s), "the photo past the crop");
    }

    #[test]
    fn sharp_downscale_filters_mild_reductions_and_native_size_stays_identical() {
        let src = Rgb32f::from_fn(100, 100, |x, y| [((x + y) % 2) as f32; 3]);
        for filter in [Filter::Mitchell, Filter::Lanczos3] {
            let mut f = Frame::new(100, 100, &DevelopSettings::default(), true);
            f.downscale = filter;
            let edge = if filter == Filter::Lanczos3 { 90 } else { 70 };
            assert_eq!(f.sample_plan(100, 100, edge, edge).prefilter, Some((edge, edge)));
            assert_eq!(f.sample(&src, edge, edge).data, resize(&src, edge, edge, filter).data);
            if filter == Filter::Mitchell {
                assert_eq!(f.sample_plan(100, 100, 90, 90).prefilter, None);
            }
            assert_eq!(f.sample_plan(100, 100, 100, 100).prefilter, None);
            assert_eq!(f.sample(&src, 100, 100).data, src.data);
            assert_eq!(f.sample_plan(100, 100, 110, 110).prefilter, None);
        }
    }

    #[test]
    fn rotation_swaps_aspect() {
        let s = DevelopSettings { orientation: Orientation::Rotate90, ..Default::default() };
        let f = Frame::new(300, 200, &s, true);
        assert_eq!(f.fit(1000, 1000), (667, 1000));
    }

    #[test]
    fn crop_changes_aspect_and_mapping() {
        let mut s = DevelopSettings::default();
        s.crop.geometry.rect = Rect::new(0.5, 0.0, 1.0, 1.0);
        let f = Frame::new(400, 200, &s, true);
        assert_eq!(f.fit(1000, 1000), (1000, 1000));
        let p = f.out_to_norm(100, 100).apply(Point::new(0.0, 0.0));
        assert!((p.x - 0.5).abs() < 1e-9 && p.y.abs() < 1e-9);
        let back = f.norm_to_out(100, 100).apply(Point::new(0.75, 0.5));
        assert!((back.x - 50.0).abs() < 1e-6 && (back.y - 50.0).abs() < 1e-6);
    }

    /// A crop of no size (or under a pixel wide) gave a NaN or infinite aspect; each side now
    /// counts as at least one source pixel.
    #[test]
    fn degenerate_crops_have_a_finite_aspect() {
        let mut s = DevelopSettings::default();
        for (rect, want) in [
            (Rect::new(0.5, 0.5, 0.5, 0.5), 1.0),
            (Rect::new(0.0, 0.0, 1e-9, 1.0), 1.0 / 200.0),
            (Rect::new(0.0, 0.5, 1.0, 0.5), 400.0),
            (Rect::new(0.25, 0.0, 0.75, 1.0), 1.0),
        ] {
            s.crop.geometry.rect = rect;
            let f = Frame::new(400, 200, &s, true);
            assert!((f.aspect() - want).abs() < 1e-9, "{rect:?}: {}", f.aspect());
            let (w, h) = f.fit(1000, 1000);
            assert!((1..=1000).contains(&w) && (1..=1000).contains(&h), "{rect:?}: {w}×{h}");
        }
    }

    #[test]
    fn flip_mirrors() {
        let mut s = DevelopSettings::default();
        s.crop.flip_h = true;
        let src = Rgb32f::from_fn(4, 1, |x, _| [x as f32, 0.0, 0.0]);
        let f = Frame::new(4, 1, &s, true);
        let out = f.sample(&src, 4, 1);
        assert!((out.get(0, 0)[0] - 3.0).abs() < 1e-5);
        assert!((out.get(3, 0)[0] - 0.0).abs() < 1e-5);
    }

    /// The crop tool's uncropped frame keeps the flips: Flip H / Flip V show while cropping, and
    /// screen points map back through the mirror (the crop box is drawn and dragged right).
    #[test]
    fn uncropped_frame_keeps_the_flips() {
        let mut s = DevelopSettings::default();
        s.crop.flip_h = true;
        s.crop.flip_v = true;
        s.crop.geometry.rect = Rect::new(0.1, 0.2, 0.6, 0.9);
        let src = Rgb32f::from_fn(4, 2, |x, y| [x as f32, y as f32, 0.0]);
        let f = Frame::new(4, 2, &s, false);
        let out = f.sample(&src, 4, 2);
        assert!((out.get(0, 0)[0] - 3.0).abs() < 1e-5 && (out.get(0, 0)[1] - 1.0).abs() < 1e-5, "{:?}", out.get(0, 0));
        assert!((out.get(3, 1)[0] - 0.0).abs() < 1e-5 && (out.get(3, 1)[1] - 0.0).abs() < 1e-5, "{:?}", out.get(3, 1));
        // the whole image, mirrored: output top-left is the image's bottom-right
        let p = f.out_to_norm(400, 200).apply(Point::new(0.0, 0.0));
        assert!((p.x - 1.0).abs() < 1e-9 && (p.y - 1.0).abs() < 1e-9, "{p:?}");
    }

    /// [`Frame::sample`] as it was before [`SourceCut`]: the whole source oriented and prefiltered.
    fn sample_whole(f: &Frame, src: &Rgb32f, w: usize, h: usize) -> Rgb32f {
        let o = src.oriented(f.orient);
        let plan = f.sample_plan(src.width, src.height, w, h);
        let base = match plan.prefilter {
            Some((nw, nh)) => resize(&o, nw, nh, Filter::Mitchell),
            None => o,
        };
        let affine = |xf: Affine| {
            Rgb32f::from_fn(w, h, |x, y| {
                let p = xf.apply(Point::new(x as f64 + 0.5, y as f64 + 0.5));
                base.sample_bilinear(p.x as f32, p.y as f32)
            })
        };
        match (plan.mode, f.warp.as_ref()) {
            (SampleMode::Warp(o2t), Some(wp)) => sample_warped(&base, [0.0; 2], plan.sx, plan.sy, wp, o2t, w, h, false),
            (SampleMode::Warp(o2t), None) => affine(Affine::scale(plan.sx, plan.sy) * o2t),
            (SampleMode::Affine(xf), _) => affine(xf),
            (SampleMode::Copy, _) => base,
        }
    }

    /// A window of a big original reads its own part of the source only, and gets the very pixels the whole
    /// oriented, prefiltered source gives.
    #[test]
    fn a_window_is_sampled_from_its_cut_of_the_source() {
        let src =
            Rgb32f::from_fn(900, 600, |x, y| [((x * 7 + y * 13) % 101) as f32 / 100.0, ((x * x + y) % 37) as f32 / 36.0, (x ^ y) as f32 / 1024.0]);
        let rotated = DevelopSettings { orientation: Orientation::Rotate90, ..Default::default() };
        let mut straightened = rotated.clone();
        straightened.crop.geometry.angle = 4.0;
        straightened.crop.flip_h = true;
        let mut lens = DevelopSettings::default();
        lens.optics.distortion = 30.0;
        lens.optics.ca_red = 40.0;
        lens.optics.ca_blue = -30.0;
        lens.optics.vignetting = -20.0;
        for (name, s) in [("rotated", &rotated), ("straightened, flipped", &straightened), ("lens", &lens)] {
            // 1:1 (no prefilter) and two smaller frames (prefiltered), a window near the middle and one at an edge
            for full_long in [900, 600, 410] {
                let frame = Frame::new(900, 600, s, true);
                let (fw, fh) = frame.fit(full_long, full_long);
                for win in [
                    crate::PixelWindow { x: fw / 3, y: fh / 4, w: fw / 4, h: fh / 5 },
                    crate::PixelWindow { x: 0, y: fh - fh / 6, w: fw / 3, h: fh / 6 },
                ] {
                    let f = frame.window(fw, fh, win);
                    let plan = f.sample_plan(900, 600, win.w, win.h);
                    let cut = f.source_cut(&plan, win.w, win.h).unwrap_or_else(|| panic!("{name}, {full_long}: no cut"));
                    let (cw, ch) = cut.src_size();
                    assert!(cw * ch * 4 < 900 * 600, "{name}, {full_long}: the cut {cut:?} is small");
                    let (a, b) = (f.sample(&src, win.w, win.h), sample_whole(&f, &src, win.w, win.h));
                    assert!(a.data == b.data, "{name}, {full_long}, {win:?}: other pixels from the cut {cut:?}");
                }
            }
        }
    }
}
