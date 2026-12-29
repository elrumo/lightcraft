//! **Generative Expand** in the render: the crop's Expand lets the frame reach past the photo's
//! edges, and the area there shows what a model painted ([`ExpandFill`], made off the render path
//! by the engine with `lightcraft-erase`), or nothing yet.
//!
//! - **Where it goes.** The fill is put in at the resample ([`Frame::sample`]), in the resampled
//!   source's own light, before white balance: every edit after that (white balance, tone,
//!   colour, masks, Remove spots, grain…) applies to the new area exactly as to the photo, and a
//!   later change carries over. The photo's own pixels never change.
//! - **The Camera Matching look.** The engine puts it on the source before the resample, so a fill
//!   stored in the plain light ([`SpotFill::plain`]: the model was given the photo without it) gets
//!   it where it is put in ([`Expansion::with_look`], from [`crate::frame_for`]); switching the
//!   profile after Generate moves the new area with the photo. An older fill holds the light of the
//!   source it was painted from and is put in as it is.
//! - **What reads a source position.** The camera's local tone map ([`crate::local_tone`]) and the planes laid
//!   over the source (mattes, depth: [`crate::masks::source_to_out`]) are looked up by where a pixel sits in the
//!   photo. Past it they take the photo's nearest edge, in a frame with a lens or perspective warp too
//!   ([`crate::optics::Warp::source_pos`]): left out, the new area stayed as painted beside a photo the map lifts.
//! - **The edge.** The fill holds the photo's pixels for a few pixels inside its edge, so the
//!   bilinear lookup at the edge reads the photo; without a lens or perspective warp, the last
//!   fill pixel outside the edge fades from the photo's edge pixels into the fill.
//! - **Nothing there yet.** Area past the photo with no fill (Expand on, Generate not run, or the
//!   crop moved past the fill) is developed as the photo's nearest edge, and is made the light
//!   neutral of an empty canvas ([`BLANK`]) when the development is done, transparent in the 8-bit
//!   result ([`mark_missing`]), which the crop tool shows as a checkerboard. Until HB-1113 the
//!   neutral was put in at the resample: every stage that reads a pixel's surroundings (Glow, local
//!   tone, Dehaze) took it for a bright part of the photo.
//! - **What the model sees** ([`expand_input`]): the crop's bounding box (and a little more) at up
//!   to 1024 pixels a side, resampled like any render and display-encoded as AI Remove does; its
//!   answer is kept over the new area and a thin ring of the photo ([`ExpandInput::finish`]).
//!
//! With the crop tool open (an uncropped render), the frame shows the photo, a margin around it
//! for room to drag into, and wherever the crop and the fill reach ([`view_rect`]).

use std::sync::{Arc, OnceLock};

use lightcraft_develop::{DevelopSettings, ExpandFill, SpotFill};
use lightcraft_geom::{Affine, CropGeometry, EXPAND_MAX, Point, Rect};
use lightcraft_raster::{PixelView, Plane, Rgb32f, Rgba8, par_rows};

use crate::geometry::{BLANK, Frame};
use crate::{DeepImage, DeepSamples, OutputSpace};

/// Longest side of the canvas the models are given, and of the stored fill
/// ([`lightcraft_develop::segmask::MAX_FILL_SIDE`]).
pub const MAX_CANVAS: usize = lightcraft_develop::segmask::MAX_FILL_SIDE;
/// The crop tool's room around the photo with Expand on, in photo widths / heights per side.
pub const VIEW_MARGIN: f64 = 0.25;
/// Context the model gets around the crop, as a fraction of the crop's bounding box per side.
const CONTEXT: f64 = 0.03;
/// Pixels of the photo kept in a stored fill inside its edge (for the lookup and blend there).
const RING: usize = 3;
/// How far past the photo's edge a stored fill's level is moved to meet the photo's, as a fraction of the canvas's longest
/// side ([`ExpandInput::joined`]): wide, so even a large difference makes a gradient too gentle to see.
const JOIN: f32 = 0.2;
/// How far along the photo's edge the difference between the photo and the fill is smoothed, as a fraction of the
/// canvas's longest side ([`ExpandInput::joined`]): wider than grain and texture, finer than a change of colour along it.
const ALONG: f32 = 1.0 / 96.0;
/// Weights that read a straight line through four pixels 0.5, 1.5, 2.5 and 3.5 pixels from the photo's edge at the edge
/// itself (least squares; they add up to 1).
const EDGE_LINE: [f32; 4] = [0.85, 0.45, 0.05, -0.35];

/// Generative Expand on a frame: the stored fill, if any (decoded once, on first use).
#[derive(Clone)]
pub struct Expansion {
    inner: Arc<Inner>,
}

impl PartialEq for Expansion {
    /// Two expansions are the same when they draw the same fill (`key` identifies it).
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner) || self.inner.key == other.inner.key
    }
}

struct Inner {
    fill: Option<ExpandFill>,
    /// The Camera Matching look, put on a fill stored in the plain light ([`Expansion::with_look`]).
    look: Option<Arc<crate::CameraMatch>>,
    /// Identifies the fill in the stage cache's key (see `Frame`'s `Debug`).
    key: u64,
    decoded: OnceLock<Option<Decoded>>,
}

struct Decoded {
    w: usize,
    h: usize,
    rect: [f64; 4],
    px: Vec<[f32; 3]>,
}

impl std::fmt::Debug for Expansion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Expansion({:016x})", self.inner.key)
    }
}

impl Expansion {
    /// Expand with `fill` (or none yet).
    pub fn new(fill: Option<&ExpandFill>) -> Expansion {
        let key = fill.map_or(0, |f| {
            use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
            BuildHasherDefault::<DefaultHasher>::default().hash_one((
                &f.fill.data,
                f.fill.w,
                f.fill.h,
                f.fill.rect.map(f64::to_bits),
                f.fill.scale.to_bits(),
            ))
        });
        Expansion { inner: Arc::new(Inner { fill: fill.cloned(), look: None, key, decoded: OnceLock::new() }) }
    }

    /// This expansion with the Camera Matching look `look` on its fill, when the fill is stored in the plain light
    /// ([`SpotFill::plain`]: as the photo's source before the engine puts the look on it); unchanged otherwise.
    pub fn with_look(&self, look: Arc<crate::CameraMatch>) -> Expansion {
        if !self.inner.fill.as_ref().is_some_and(|f| f.fill.plain) {
            return self.clone();
        }
        // (the look is in the stage cache's key: a profile switch is a new resample)
        let key = self.inner.key ^ (Arc::as_ptr(&look) as usize as u64).rotate_left(17) ^ 0x9e37_79b9_7f4a_7c15;
        Expansion { inner: Arc::new(Inner { fill: self.inner.fill.clone(), look: Some(look), key, decoded: OnceLock::new() }) }
    }

    /// Whether the stored fill is kept without the vignetting gain ([`ExpandFill::ungained`]).
    fn ungained(&self) -> bool {
        self.inner.fill.as_ref().is_some_and(|f| f.ungained)
    }

    /// Whether there is a stored fill.
    pub fn has_fill(&self) -> bool {
        self.inner.fill.is_some()
    }

    /// The part of the transformed image the fill covers, normalized (`None`: no fill, or damaged).
    pub fn fill_bounds(&self) -> Option<[f64; 4]> {
        self.inner.fill.as_ref().and_then(|f| f.fill.bounds())
    }

    fn decoded(&self) -> Option<&Decoded> {
        self.inner
            .decoded
            .get_or_init(|| {
                let f = &self.inner.fill.as_ref()?.fill;
                let rect = f.bounds()?;
                let mut px = f.pixels()?;
                if let Some(look) = &self.inner.look {
                    let look = look.look();
                    px.iter_mut().for_each(|p| *p = look.apply(*p));
                }
                Some(Decoded { w: f.w as usize, h: f.h as usize, rect, px })
            })
            .as_ref()
    }
}

impl Decoded {
    /// The fill at normalized point `n` (bilinear, edge-clamped inside its rect); `None` outside it.
    fn at(&self, n: Point) -> Option<[f32; 3]> {
        let [x0, y0, x1, y1] = self.rect;
        if !(n.x >= x0 && n.x <= x1 && n.y >= y0 && n.y <= y1) {
            return None;
        }
        let fx = ((n.x - x0) / (x1 - x0) * self.w as f64 - 0.5) as f32;
        let fy = ((n.y - y0) / (y1 - y0) * self.h as f64 - 0.5) as f32;
        let (ix, iy) = (fx.floor(), fy.floor());
        let (tx, ty) = (fx - ix, fy - iy);
        let px = |x: f32, y: f32| {
            let (x, y) = ((x.max(0.0) as usize).min(self.w - 1), (y.max(0.0) as usize).min(self.h - 1));
            self.px.get(y * self.w + x).copied().unwrap_or(BLANK)
        };
        let (a, b, c, d) = (px(ix, iy), px(ix + 1.0, iy), px(ix, iy + 1.0), px(ix + 1.0, iy + 1.0));
        Some(std::array::from_fn(|i| {
            let top = a[i] + (b[i] - a[i]) * tx;
            let bot = c[i] + (d[i] - c[i]) * tx;
            top + (bot - top) * ty
        }))
    }

    /// One fill pixel, in pixels of the transformed image (`ow × oh`).
    fn pixel(&self, ow: f64, oh: f64) -> f64 {
        let [x0, y0, x1, y1] = self.rect;
        ((x1 - x0) * ow / self.w as f64).max((y1 - y0) * oh / self.h as f64)
    }
}

/// What an output pixel shows.
enum Px {
    /// The photo.
    Photo,
    /// Past the photo, at normalized point `n`, `d` transformed pixels past its edge (`None`: a
    /// warped frame, where the distance isn't known).
    Past { n: Point, d: Option<f64> },
}

/// Classify output pixel `(x, y)` of a `w × h` render of `frame`, through `o2t` (output px →
/// transformed px).
fn classify(frame: &Frame, o2t: &Affine, x: usize, y: usize) -> Px {
    let p = o2t.apply(Point::new(x as f64 + 0.5, y as f64 + 0.5));
    let (ow, oh) = (frame.ow, frame.oh);
    let n = Point::new(p.x / ow, p.y / oh);
    match &frame.warp {
        Some(wp) => {
            if wp.covers(o2t, x, y) {
                Px::Photo
            } else {
                Px::Past { n, d: None }
            }
        }
        None => {
            let d = (-p.x).max(p.x - ow).max(-p.y).max(p.y - oh);
            if d <= 0.0 { Px::Photo } else { Px::Past { n, d: Some(d) } }
        }
    }
}

/// Put the stored fill into `out` (a `Frame::sample` result of `frame`) wherever it shows no photo. Where there is no
/// fill the photo's nearest edge stays, as the resample carried it there ([`mark_missing`] clears it at the end).
pub(crate) fn composite(frame: &Frame, ex: &Expansion, out: &mut Rgb32f) {
    let (w, h) = (out.width, out.height);
    let o2t = frame.out_to_oriented(w, h);
    let fill = ex.decoded();
    let band = fill.map_or(1.0, |f| f.pixel(frame.ow, frame.oh)).max(1e-9);
    // a fill stored without the vignetting gain takes the photo's nearest edge's, as the photo has it now
    let gained = frame.warp.as_ref().filter(|wp| wp.has_gain() && ex.ungained());
    par_rows(&mut out.data, w, |y, row| {
        for (x, px) in row.iter_mut().enumerate() {
            let Px::Past { n, d } = classify(frame, &o2t, x, y) else { continue };
            let Some(f) = fill.and_then(|f| f.at(n)) else { continue };
            let k = gained.map_or(1.0, |wp| wp.edge_gain(&o2t, x, y));
            let f = f.map(|c| c * k);
            // the photo's edge pixels (edge-clamped by the resample) fade into the fill
            let t = d.map_or(1.0, |d| (d / band).clamp(0.0, 1.0)) as f32;
            let t = t * t * (3.0 - 2.0 * t);
            *px = std::array::from_fn(|c| px[c] + (f[c].max(0.0) - px[c]) * t);
        }
    });
}

/// Which pixels of a `w × h` render of `frame` show nothing (past the photo, where the fill doesn't
/// reach), row-major; `None` when there are none (or the frame doesn't expand).
pub fn missing(frame: &Frame, w: usize, h: usize) -> Option<Vec<bool>> {
    let ex = frame.expand.as_ref()?;
    let o2t = frame.out_to_oriented(w, h);
    let fill = ex.decoded();
    let mut m = vec![false; w.checked_mul(h)?];
    par_rows(&mut m, w, |y, row| {
        for (x, v) in row.iter_mut().enumerate() {
            if let Px::Past { n, .. } = classify(frame, &o2t, x, y) {
                *v = fill.and_then(|f| f.at(n)).is_none();
            }
        }
    });
    m.contains(&true).then_some(m)
}

/// The empty canvas in an 8-bit picture in `space`: its neutral, transparent.
pub fn canvas(space: OutputSpace) -> [u8; 4] {
    let trc = space.trc();
    let [r, g, b] = BLANK.map(|v| (trc.encode(v) * 255.0).round() as u8);
    [r, g, b, 0]
}

/// Make the pixels of `img` (a render of `frame` in `space`) that show nothing the empty canvas: its neutral
/// ([`BLANK`], which a file with no transparency keeps), transparent. Returns which they are, if any.
pub fn mark_missing(img: &mut Rgba8, frame: &Frame, space: OutputSpace) -> Option<Vec<bool>> {
    let m = missing(frame, img.width, img.height)?;
    let canvas = canvas(space);
    for (p, _) in img.data.iter_mut().zip(&m).filter(|(_, gone)| **gone) {
        *p = canvas;
    }
    Some(m)
}

/// [`mark_missing`] for a 16-bit or float render, which has no transparency: the empty canvas's neutral.
pub fn mark_missing_deep(img: &mut DeepImage, frame: &Frame) {
    let Some(m) = missing(frame, img.width, img.height) else { return };
    let trc = img.space.trc();
    match &mut img.samples {
        DeepSamples::U16(v) => clear(v, &m, BLANK.map(|c| (trc.encode(c) * 65535.0).round() as u16)),
        DeepSamples::F32(v) => clear(v, &m, BLANK),
    }
}

/// Set the RGB samples of the pixels `gone` to `canvas`.
fn clear<T: Copy>(samples: &mut [T], gone: &[bool], canvas: [T; 3]) {
    for (p, _) in samples.as_chunks_mut::<3>().0.iter_mut().zip(gone).filter(|(_, gone)| **gone) {
        *p = canvas;
    }
}

/// The crop's quad in normalized transformed coordinates, for a `ow × oh` transformed image.
fn crop_quad(g: &CropGeometry, ow: f64, oh: f64) -> [Point; 4] {
    let r = g.rect_px(ow, oh);
    let back = Affine::rotate_about(-g.angle.to_radians(), Point::new(ow / 2.0, oh / 2.0));
    r.corners().map(|p| {
        let q = back.apply(p);
        Point::new(q.x / ow, q.y / oh)
    })
}

fn bounds(pts: &[Point]) -> Option<Rect> {
    let first = pts.first()?;
    let r =
        pts.iter().fold(Rect::new(first.x, first.y, first.x, first.y), |r, p| Rect::new(r.x0.min(p.x), r.y0.min(p.y), r.x1.max(p.x), r.y1.max(p.y)));
    [r.x0, r.y0, r.x1, r.y1].iter().all(|v| v.is_finite()).then_some(r)
}

/// Keep `r` within the grown photo (`-EXPAND_MAX ..= 1 + EXPAND_MAX`).
fn within_limit(r: Rect) -> Rect {
    let c = |v: f64| v.clamp(-EXPAND_MAX, 1.0 + EXPAND_MAX);
    Rect::new(c(r.x0), c(r.y0), c(r.x1), c(r.y1))
}

/// What the crop tool shows with Expand on (normalized transformed coordinates): the photo with
/// [`VIEW_MARGIN`] around it, and wherever the crop or the fill reach beyond that.
pub fn view_rect(s: &DevelopSettings, ow: f64, oh: f64) -> Rect {
    let m = VIEW_MARGIN;
    let mut r = Rect::new(-m, -m, 1.0 + m, 1.0 + m);
    if let Some(q) = bounds(&crop_quad(&s.crop.geometry, ow, oh)) {
        r = r.union(&q);
    }
    if let Some([x0, y0, x1, y1]) = s.expand_fill.as_ref().and_then(|f| f.fill.bounds()) {
        r = r.union(&Rect::new(x0, y0, x1, y1));
    }
    within_limit(r)
}

/// What Generative Expand gives a model for photo settings `s`, and what it needs to store the
/// answer.
pub struct ExpandInput {
    /// The canvas, display-encoded (`(v / scale)^(1/2.2)`, 0..=1); 0 where `known` isn't set.
    pub image: Rgb32f,
    /// The canvas pixels that show the photo (the rest is what the model paints).
    pub known: Vec<bool>,
    /// The canvas as resampled, linear (before white balance).
    lin: Rgb32f,
    scale: f32,
    /// The canvas, normalized `[x0, y0, x1, y1]` of the transformed image.
    rect: [f64; 4],
    /// The canvas's longest side in pixels of the source it was rendered from.
    pub native: f64,
    /// The variation of the texture synthesized from the photo (0: the one it always was; Regenerate gives another).
    pub seed: u64,
    /// The vignetting gain at each canvas pixel ([`Warp::edge_gain`](crate::optics::Warp::edge_gain)), which the stored
    /// fill is kept without ([`ExpandFill::ungained`]); `None` without one.
    gain: Option<Vec<f32>>,
}

/// The canvas a model needs to fill the area past the photo under `s`'s crop: the crop's bounding
/// box with a little context, resampled from `src` at its own resolution up to `max_side` pixels
/// (at most [`MAX_CANVAS`]). `None` when Expand is off or the crop shows no area past the photo.
pub fn expand_input<'a>(src: impl Into<PixelView<'a>>, info: &crate::SourceInfo, s: &DevelopSettings, max_side: usize) -> Option<ExpandInput> {
    let src: PixelView<'a> = src.into();
    if !s.crop.expand {
        return None;
    }
    let frame = crate::frame_for(src, info, s, true);
    let (ow, oh) = (frame.ow, frame.oh);
    let q = bounds(&crop_quad(&frame.crop, ow, oh))?;
    // a little more on every side, past the photo only where the crop already is
    let (mx, my) = (CONTEXT * q.width(), CONTEXT * q.height());
    let lo = |v: f64, m: f64| if v < 0.0 { v - m } else { (v - m).max(0.0) };
    let hi = |v: f64, m: f64| if v > 1.0 { v + m } else { (v + m).min(1.0) };
    let r = within_limit(Rect::new(lo(q.x0, mx), lo(q.y0, my), hi(q.x1, mx), hi(q.y1, my)));
    if r.is_empty() || r.width() <= 0.0 || r.height() <= 0.0 {
        return None;
    }
    // the canvas alone: a crop of exactly it, unturned, no flips, no old fill
    let mut area = s.clone();
    area.crop.geometry = CropGeometry { rect: r, angle: 0.0 };
    (area.crop.flip_h, area.crop.flip_v) = (false, false);
    area.expand_fill = None;
    let native = (r.width() * ow).max(r.height() * oh);
    let side = native.min(max_side.min(MAX_CANVAS) as f64).round().max(1.0) as usize;
    let p = crate::plan(src, info, &area, &crate::RenderRequest::fit(side, side));
    let lin = p.frame.sample(src, p.w, p.h);
    let gone = missing(&p.frame, p.w, p.h)?;
    let known: Vec<bool> = gone.iter().map(|g| !g).collect();
    if !known.contains(&true) {
        return None;
    }
    // exposure for the model: the photo's bright end (99th percentile) near white
    let mut bright: Vec<f32> =
        lin.data.iter().zip(&known).filter(|(_, k)| **k).map(|(p, _)| p[0].max(p[1]).max(p[2])).filter(|v| v.is_finite()).collect();
    let at = (bright.len() * 99 / 100).min(bright.len().saturating_sub(1));
    let scale = if bright.is_empty() { 1.0 } else { *bright.select_nth_unstable_by(at, f32::total_cmp).1 }.max(1e-4);
    let mut image = lin.map(|p| p.map(|v| (v / scale).clamp(0.0, 1.0).powf(1.0 / 2.2)));
    for (o, &k) in image.data.iter_mut().zip(&known) {
        if !k {
            *o = [0.0; 3];
        }
    }
    let o2t = p.frame.out_to_oriented(p.w, p.h);
    let gain = p.frame.warp.as_ref().filter(|wp| wp.has_gain()).map(|wp| (0..p.w * p.h).map(|i| wp.edge_gain(&o2t, i % p.w, i / p.w)).collect());
    Some(ExpandInput { image, known, lin, scale, rect: [r.x0, r.y0, r.x1, r.y1], native, seed: 0, gain })
}

impl ExpandInput {
    /// The canvas size.
    pub fn size(&self) -> (usize, usize) {
        (self.image.width, self.image.height)
    }

    /// The stored fill from a model's answer `filled` (the canvas, display-encoded): its pixels over
    /// the new area, the photo's for [`RING`] pixels inside the photo's edge, black elsewhere.
    /// `None` when `filled` doesn't match the canvas.
    pub fn finish(&self, filled: &Rgb32f, model: &str) -> Option<ExpandFill> {
        let (w, h) = self.size();
        if filled.width != w || filled.height != h || filled.data.len() != w * h {
            return None;
        }
        let filled = &self.joined(filled);
        let near = near_new(&self.known, w, h, RING);
        // (stored without the vignetting gain, which a render puts back as it has it then)
        let gain = |i: usize| self.gain.as_ref().and_then(|g| g.get(i).copied()).filter(|g| g.is_finite() && *g > 1e-6).unwrap_or(1.0);
        let px: Vec<[f32; 3]> = (0..w * h)
            .map(|i| {
                let v = if !self.known.get(i).copied().unwrap_or(true) {
                    filled.data.get(i).map_or([0.0; 3], |e| e.map(|c| self.scale * c.clamp(0.0, 1.0).powf(2.2)))
                } else if near.get(i).copied().unwrap_or(false) {
                    self.lin.data.get(i).map_or([0.0; 3], |p| p.map(|v| v.max(0.0)))
                } else {
                    [0.0; 3]
                };
                v.map(|c| c / gain(i))
            })
            .collect();
        SpotFill::from_linear(w, h, self.rect, &px).map(|fill| ExpandFill {
            fill: SpotFill { plain: true, ..fill },
            model: model.to_string(),
            ungained: true,
        })
    }

    /// `filled` (the canvas, display-encoded) joined to the photo along its edge, in the gradient domain (Poisson image
    /// editing, Pérez, Gangnet & Blake, 2003): at each pixel of the photo's edge, the photo's colour and the fill's are
    /// each carried to the edge by a straight line through [`EDGE_LINE`]'s four pixels on their side (so a gradient that
    /// runs across the edge, light falling off on a wall, counts as no difference), the difference is smoothed along the
    /// edge ([`ALONG`]: colour and light, not texture or grain), carried into the new area by membrane interpolation and
    /// faded out over [`JOIN`] of the canvas. The fill keeps its own gradients and detail, a model's shapes, and
    /// structures that cross the edge; only its level moves, so it meets the photo with no step.
    ///
    /// Before 2026-12-13 the fill's local mean was drawn to the photo's edge colours carried outward flat: a gradient
    /// across the edge stopped there (a band along it, darker or lighter than both sides), and a perfect answer (the
    /// photo's own missing pixels) came back up to 28 levels off where a beard and a shadow crossed the edge
    /// (`expand_eval`).
    fn joined(&self, filled: &Rgb32f) -> Rgb32f {
        let (w, h) = self.size();
        if filled.width != w || filled.height != h || self.image.data.len() != w * h || self.known.len() != w * h {
            return filled.clone();
        }
        let known = |x: i64, y: i64| -> Option<bool> {
            (x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h).then(|| self.known.get(y as usize * w + x as usize).copied().unwrap_or(true))
        };
        // `img` carried to the edge from (x, y) on, a pixel at a time along `step` while the pixels are on the side asked
        // for (the last one repeated past that), within the samples' range (a structure along the edge doesn't overshoot)
        let carried = |img: &Rgb32f, (x, y): (i64, i64), step: (i64, i64), inside: bool| -> [f32; 3] {
            let mut last = img.get(x as usize, y as usize);
            let (mut lo, mut hi, mut sum) = (last, last, [0.0f32; 3]);
            for (k, wk) in EDGE_LINE.iter().enumerate() {
                let (px, py) = (x + step.0 * k as i64, y + step.1 * k as i64);
                if known(px, py) == Some(inside) {
                    last = img.get(px as usize, py as usize);
                }
                for c in 0..3 {
                    (lo[c], hi[c]) = (lo[c].min(last[c]), hi[c].max(last[c]));
                    sum[c] += wk * last[c];
                }
            }
            std::array::from_fn(|c| sum[c].clamp(lo[c], hi[c]))
        };
        let mut diff = Rgb32f::new(w, h);
        let mut weight = Plane { width: w, height: h, data: vec![0.0; w * h] };
        for y in 0..h as i64 {
            for x in 0..w as i64 {
                if known(x, y) != Some(true) {
                    continue;
                }
                let (mut sum, mut n) = ([0.0f32; 3], 0.0f32);
                for (dx, dy) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                    if known(x + dx, y + dy) != Some(false) {
                        continue;
                    }
                    let photo = carried(&self.image, (x, y), (-dx, -dy), true);
                    let fill = carried(filled, (x + dx, y + dy), (dx, dy), false);
                    for c in 0..3 {
                        sum[c] += photo[c] - fill[c];
                    }
                    n += 1.0;
                }
                if n > 0.0 {
                    let i = y as usize * w + x as usize;
                    diff.data[i] = sum.map(|v| v / n);
                    weight.data[i] = 1.0;
                }
            }
        }
        if !weight.data.contains(&1.0) {
            return filled.clone();
        }
        let sigma = (w.max(h) as f32 * ALONG).max(2.0);
        let (bd, bw) = (lightcraft_raster::blur::gaussian(&diff, sigma), lightcraft_raster::blur::gaussian(&weight, sigma));
        let hole: Vec<bool> = self.known.iter().map(|k| !k).collect();
        let field: Vec<f32> = bd
            .data
            .iter()
            .zip(&bw.data)
            .zip(&hole)
            .flat_map(|((d, wt), &new)| if !new && *wt > 1e-4 { d.map(|v| v / wt) } else { [0.0; 3] })
            .collect();
        let field = lightcraft_inpaint::membrane_fill(w, h, 3, &field, &hole);
        let from_photo = crate::spots::distance_to_inside(w, h, &self.known);
        let reach = (w.max(h) as f32 * JOIN).max(8.0);
        let mut out = filled.clone();
        for (i, o) in out.data.iter_mut().enumerate() {
            if !hole.get(i).copied().unwrap_or(false) {
                continue;
            }
            let t = (from_photo.get(i).copied().unwrap_or(f32::MAX) / reach).clamp(0.0, 1.0);
            let t = 1.0 - t * t * (3.0 - 2.0 * t);
            *o = std::array::from_fn(|c| (o[c] + field.get(i * 3 + c).copied().unwrap_or(0.0) * t).clamp(0.0, 1.0));
        }
        out
    }

    /// A model's answer `ai` (the canvas, display-encoded, with the network's 512 pixels of
    /// detail) with the photo's grain and fine texture added over the new area: `ai` blurred by about
    /// a network pixel and a half plus the photo's [`Self::grain`] finer than that, as AI Remove does
    /// for its spots (the blur also takes out the networks' faint upsampling grid). The photo's
    /// pixels stay as they are.
    pub fn with_texture(&self, ai: &Rgb32f) -> Rgb32f {
        let (w, h) = self.size();
        if ai.width != w || ai.height != h {
            return ai.clone();
        }
        self.textured(ai, 1.5 * self.network_px())
    }

    /// The new area filled without a model: the photo's edge colours diffused outward for the
    /// structure (a sky or a sea goes on as it ends), with texture synthesized from the photo (the
    /// Remove tool's content-aware fill, as the panorama's Fill Edges uses) for what is finer than a
    /// few network pixels. Synthesis alone, coarse to fine, copies whole bands of the photo (a
    /// sunset's glow) into the new area. Display-encoded like [`Self::image`].
    pub fn classic(&self) -> Rgb32f {
        self.textured(&self.diffused(), 4.0 * self.network_px())
    }

    /// The photo's edge colours diffused outward over the new area, display-encoded: a sky or a sea
    /// goes on as it ends, with no texture and no shapes.
    fn diffused(&self) -> Rgb32f {
        let (w, h) = self.size();
        let hole: Vec<bool> = self.known.iter().map(|k| !k).collect();
        let flat: Vec<f32> = self.lin.data.iter().flat_map(|p| p.iter().copied()).collect();
        let out = lightcraft_inpaint::membrane_fill(w, h, 3, &flat, &hole);
        let diffused = Rgb32f::from_fn(w, h, |x, y| {
            let i = (y * w + x) * 3;
            [0, 1, 2].map(|c| out.get(i + c).copied().unwrap_or(0.0))
        });
        self.encode(&diffused)
    }

    /// The canvas as a picture for a painter outside the engine to continue (Apple's Image
    /// Playground): the photo where it is, and the [`Self::classic`] fill as a placeholder over the
    /// new area so the picture is whole. Display-encoded like [`Self::image`].
    pub fn placeholder(&self) -> Rgb32f {
        self.classic()
    }

    /// A picture of the whole canvas made outside the engine, as a model's answer for
    /// [`Self::finish`]: resized to the canvas, its tones matched to the photo (a mean and spread per
    /// channel over the strip of photo along the new area, since such a painter may have
    /// re-rendered the colours), the photo's pixels kept, and the photo's grain added
    /// ([`Self::with_texture`]); [`Self::finish`] joins it to the photo as it joins any answer. `None` when the picture is empty or isn't the canvas's shape (more
    /// than 8 % off in its proportions).
    pub fn from_picture(&self, answer: &Rgb32f) -> Option<Rgb32f> {
        let (w, h) = self.size();
        if answer.width == 0 || answer.height == 0 || answer.data.len() != answer.width.checked_mul(answer.height)? {
            return None;
        }
        let ratio = (w as f64 / h as f64) / (answer.width as f64 / answer.height as f64);
        if !ratio.is_finite() || (ratio - 1.0).abs() > 0.08 {
            return None;
        }
        let pic = if (answer.width, answer.height) == (w, h) {
            answer.clone()
        } else {
            lightcraft_raster::resample::resize(answer, w, h, lightcraft_raster::resample::Filter::Mitchell)
        };
        // tones: the picture's strip along the new area made to look like the photo's
        let band = near_new(&self.known, w, h, (w.max(h) / 25).max(4));
        let stats = |img: &Rgb32f| -> Option<([f32; 3], [f32; 3])> {
            let px: Vec<&[f32; 3]> = img.data.iter().zip(&band).filter(|(_, b)| **b).map(|(p, _)| p).collect();
            if px.is_empty() {
                return None;
            }
            let n = px.len() as f32;
            let mean: [f32; 3] = std::array::from_fn(|c| px.iter().map(|p| p[c]).sum::<f32>() / n);
            let spread: [f32; 3] = std::array::from_fn(|c| (px.iter().map(|p| (p[c] - mean[c]).powi(2)).sum::<f32>() / n).sqrt());
            Some((mean, spread))
        };
        let ((mp, sp), (mq, sq)) = (stats(&self.image)?, stats(&pic)?);
        let gain: [f32; 3] = std::array::from_fn(|c| if sq[c] > 1e-4 { (sp[c] / sq[c]).clamp(0.5, 2.0) } else { 1.0 });
        let matched = pic.map(|p| [0, 1, 2].map(|c| ((p[c] - mq[c]) * gain[c] + mp[c]).clamp(0.0, 1.0)));
        // the join is `finish`'s, as for every painter: a fade to the photo's flat edge colours here flattened the
        // shading along the edge (a wall's light, a sky's gradient) before 2026-12-13
        let mut out = self.image.clone();
        for ((o, m), known) in out.data.iter_mut().zip(&matched.data).zip(&self.known) {
            if !known {
                *o = *m;
            }
        }
        Some(self.with_texture(&out))
    }

    /// A model's answer for this canvas painted on another device (it was sent [`Self::image`] and [`Self::known`]), as
    /// [`Self::finish`] takes it: the photo's pixels kept, the network's structure given the photo's grain
    /// ([`Self::with_texture`]) unless `own_detail` (a diffusion model's answer), as a Generate here does. Resized when the
    /// other device's canvas had another size of the same shape; `None` when it is empty or of another shape (more than 2 %
    /// off in its proportions).
    pub fn from_painted(&self, answer: &Rgb32f, own_detail: bool) -> Option<Rgb32f> {
        let (w, h) = self.size();
        if answer.width == 0 || answer.height == 0 || answer.data.len() != answer.width.checked_mul(answer.height)? {
            return None;
        }
        let ratio = (w as f64 / h as f64) / (answer.width as f64 / answer.height as f64);
        if !ratio.is_finite() || (ratio - 1.0).abs() > 0.02 {
            return None;
        }
        let pic = if (answer.width, answer.height) == (w, h) {
            answer.clone()
        } else {
            lightcraft_raster::resample::resize(answer, w, h, lightcraft_raster::resample::Filter::Mitchell)
        };
        let mut out = self.image.clone();
        for ((o, p), known) in out.data.iter_mut().zip(&pic.data).zip(&self.known) {
            if !known {
                *o = p.map(|v| v.clamp(0.0, 1.0));
            }
        }
        Some(if own_detail { out } else { self.with_texture(&out) })
    }

    /// One network pixel (the networks see the canvas at 512 pixels), in canvas pixels.
    fn network_px(&self) -> f32 {
        let (w, h) = self.size();
        (w.max(h) as f32 / 512.0).max(1.0)
    }

    /// Linear canvas pixels display-encoded like [`Self::image`].
    fn encode(&self, lin: &Rgb32f) -> Rgb32f {
        lin.map(|p| p.map(|v| (v / self.scale).clamp(0.0, 1.0).powf(1.0 / 2.2)))
    }

    /// The photo's grain and texture finer than `sigma` pixels, carried over the new area by the Remove tool's
    /// content-aware fill: display-encoded, about 0 (what the photo has above and below its local mean); 0 over the photo
    /// and where nothing can be copied. Before 2026-12-13 the fill copied the photo's pixels and their detail was taken
    /// after: the copy meets the photo's level at the edge and has another a few pixels out (the patches it brings from
    /// elsewhere), and that step read as detail, a line up to 5 levels dark along the join on a wall.
    fn grain(&self, sigma: f32) -> Rgb32f {
        // (lifted: the fill reads pictures of light, which aren't negative)
        const LIFT: f32 = 0.5;
        let (w, h) = self.size();
        let hole: Vec<bool> = self.known.iter().map(|k| !k).collect();
        let is_hole = |i: usize| hole.get(i).copied().unwrap_or(true);
        let photo = Rgb32f::from_fn(w, h, |x, y| if is_hole(y * w + x) { [0.0; 3] } else { self.image.get(x, y) });
        let mask = Plane { width: w, height: h, data: (0..w * h).map(|i| if is_hole(i) { 0.0 } else { 1.0 }).collect() };
        let (mean, n) = (lightcraft_raster::blur::gaussian(&photo, sigma), lightcraft_raster::blur::gaussian(&mask, sigma));
        let detail = Rgb32f::from_fn(w, h, |x, y| {
            let i = y * w + x;
            match (is_hole(i), mean.data.get(i), n.data.get(i)) {
                (false, Some(m), Some(n)) => {
                    let p = self.image.get(x, y);
                    std::array::from_fn(|c| (p[c] - m[c] / n.max(1e-6) + LIFT).max(0.0))
                }
                _ => [LIFT; 3],
            }
        });
        match crate::inpaint::fill_detail(&detail, 0, 0, w, h, &hole, reach(&hole, w, h), (0.0, 0.0), self.seed) {
            Some(data) => Rgb32f::from_fn(w, h, |x, y| {
                let i = y * w + x;
                match (is_hole(i), data.get(i)) {
                    (true, Some(d)) => d.map(|v| v - LIFT),
                    _ => [0.0; 3],
                }
            }),
            None => Rgb32f::new(w, h),
        }
    }

    /// `base` over the new area, blurred by `sigma` pixels over the new area alone, with the photo's [`Self::grain`] finer
    /// than that. Blurred with the photo, the answer took some of the photo's level for a few pixels past its edge.
    fn textured(&self, base: &Rgb32f, sigma: f32) -> Rgb32f {
        let (w, h) = self.size();
        let new = |i: usize| !self.known.get(i).copied().unwrap_or(true);
        let only = Rgb32f::from_fn(w, h, |x, y| match (new(y * w + x), base.data.get(y * w + x)) {
            (true, Some(b)) => *b,
            _ => [0.0; 3],
        });
        let mask = Plane { width: w, height: h, data: (0..w * h).map(|i| if new(i) { 1.0 } else { 0.0 }).collect() };
        let (low, n) = (lightcraft_raster::blur::gaussian(&only, sigma), lightcraft_raster::blur::gaussian(&mask, sigma));
        let grain = self.grain(sigma);
        let mut out = self.image.clone();
        for (i, o) in out.data.iter_mut().enumerate() {
            if !new(i) {
                continue;
            }
            if let (Some(l), Some(n), Some(g)) = (low.data.get(i), n.data.get(i), grain.data.get(i)) {
                let n = n.max(1e-6);
                *o = std::array::from_fn(|c| (l[c] / n + g[c]).clamp(0.0, 1.0));
            }
        }
        out
    }
}

/// The pixels set in `known` within `r` pixels (square neighbourhood) of one that isn't.
fn near_new(known: &[bool], w: usize, h: usize, r: usize) -> Vec<bool> {
    // rows, then columns: a separable dilation of the new area
    let n = w.saturating_mul(h);
    let rows: Vec<bool> = (0..n)
        .map(|i| {
            let (x, y) = (i % w.max(1), i / w.max(1));
            let (a, b) = (x.saturating_sub(r), (x + r).min(w.saturating_sub(1)));
            (a..=b).any(|xx| !known.get(y * w + xx).copied().unwrap_or(true))
        })
        .collect();
    (0..n)
        .map(|i| {
            let (x, y) = (i % w.max(1), i / w.max(1));
            let (a, b) = (y.saturating_sub(r), (y + r).min(h.saturating_sub(1)));
            known.get(i).copied().unwrap_or(false) && (a..=b).any(|yy| rows.get(yy * w + x).copied().unwrap_or(false))
        })
        .collect()
}

/// How far (px) the hole reaches from the nearest pixel outside it, on a grid of at most 512 cells
/// a side (it sizes the synthesis pyramid).
fn reach(hole: &[bool], w: usize, h: usize) -> f32 {
    let f = (w.max(h) / 512).max(1);
    let (gw, gh) = (w.div_ceil(f), h.div_ceil(f));
    let mut d = vec![u32::MAX; gw * gh];
    let mut queue = std::collections::VecDeque::new();
    for (i, _) in hole.iter().enumerate().filter(|(_, m)| !**m) {
        let c = (i / w / f) * gw + (i % w) / f;
        if let Some(v) = d.get_mut(c)
            && *v != 0
        {
            *v = 0;
            queue.push_back(c);
        }
    }
    let mut far = 0;
    while let Some(c) = queue.pop_front() {
        let (x, y) = (c % gw, c / gw);
        let next = d.get(c).copied().unwrap_or(0).saturating_add(1);
        far = far.max(next - 1);
        for (nx, ny) in [(x.wrapping_sub(1), y), (x + 1, y), (x, y.wrapping_sub(1)), (x, y + 1)] {
            if nx < gw && ny < gh {
                let j = ny * gw + nx;
                if let Some(v) = d.get_mut(j)
                    && *v == u32::MAX
                {
                    *v = next;
                    queue.push_back(j);
                }
            }
        }
    }
    ((far as usize * f) as f32).max(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RenderRequest, SourceInfo, render};

    fn photo(w: usize, h: usize) -> Rgb32f {
        Rgb32f::from_fn(w, h, |x, y| [0.1 + 0.6 * x as f32 / w as f32, 0.3, 0.2 + 0.5 * y as f32 / h as f32])
    }

    fn expanded(rect: Rect) -> DevelopSettings {
        let mut s = DevelopSettings::default();
        s.crop.expand = true;
        s.crop.geometry.rect = rect;
        s
    }

    /// A fill of one flat colour over the canvas the settings ask for.
    fn flat_fill(src: &Rgb32f, s: &DevelopSettings, v: f32) -> ExpandFill {
        let input = expand_input(src, &SourceInfo::default(), s, 256).unwrap();
        let (w, h) = input.size();
        let painted = Rgb32f::from_fn(w, h, |x, y| if input.known[y * w + x] { input.image.get(x, y) } else { [v; 3] });
        input.finish(&painted, "test").unwrap()
    }

    #[test]
    fn without_a_fill_the_new_area_is_blank_and_transparent() {
        let src = photo(120, 80);
        let s = expanded(Rect::new(-0.25, 0.0, 1.0, 1.0));
        let frame = Frame::new(120, 80, &s, true);
        assert!(frame.expand.is_some());
        let out = frame.sample(&src, 150, 80);
        // (developed as the photo's edge: the empty canvas is put in at the end)
        assert_eq!(out.get(5, 40), src.get(0, 40));
        assert!((out.get(100, 40)[0] - src.get(70, 40)[0]).abs() < 0.02);
        let gone = missing(&frame, 150, 80).unwrap();
        assert!(gone[40 * 150 + 5] && !gone[40 * 150 + 100]);
        let mut img = render(&src, &SourceInfo::default(), &s, &RenderRequest::fit(150, 80)).image;
        assert_eq!((img.width, img.height), (150, 80));
        assert_eq!(img.get(5, 40)[3], 0);
        assert_eq!(img.get(100, 40)[3], 255);
        let before = img.data.clone();
        assert_eq!(mark_missing(&mut img, &frame, OutputSpace::Srgb), Some(gone));
        assert_eq!(img.data, before, "marked once");
        // Expand off: the same crop smears the photo's edge as before, and nothing is transparent
        let mut off = s.clone();
        off.crop.expand = false;
        let f = Frame::new(120, 80, &off, true);
        assert!(f.expand.is_none() && missing(&f, 150, 80).is_none());
    }

    /// HB-1113: the empty canvas never enters the development. A photo of one flat dark colour stays that colour up to its
    /// edge under every stage that reads a pixel's surroundings, next to a new area with no fill, with and without a warp.
    /// The canvas's bright neutral was developed with the photo and only made transparent at the end: Streak spread each
    /// row's light along the row, so the rows of a lens-corrected photo that had a sliver of canvas at the side came out as
    /// bright bands with hard edges beside rows that had none.
    #[test]
    fn an_empty_new_area_puts_no_light_on_the_photo() {
        use lightcraft_develop::GlowStyle;
        let src = Rgb32f::filled(120, 80, [0.02, 0.02, 0.02]);
        let mut cases: Vec<(String, DevelopSettings)> = Vec::new();
        for warped in [false, true] {
            let mut base = expanded(if warped { Rect::new(0.0, 0.0, 1.0, 1.0) } else { Rect::new(-0.25, -0.1, 1.0, 1.0) });
            base.geometry.vertical = if warped { 30.0 } else { 0.0 };
            for style in GlowStyle::ALL {
                let mut s = base.clone();
                (s.glow.amount, s.glow.style, s.glow.range, s.glow.spread) = (100.0, style, 80.0, 60.0);
                cases.push((format!("{style:?}, warped: {warped}"), s));
            }
            let mut s = base.clone();
            (s.effects.clarity, s.effects.texture, s.light.shadows, s.light.highlights) = (80.0, 60.0, 60.0, -60.0);
            cases.push((format!("local tone, warped: {warped}"), s));
            let mut s = base.clone();
            s.effects.dehaze = 60.0;
            cases.push((format!("dehaze, warped: {warped}"), s));
        }
        for (what, s) in cases {
            let img = render(&src, &SourceInfo::default(), &s, &RenderRequest::fit(300, 300)).image;
            let photo: Vec<[u8; 4]> = img.data.iter().copied().filter(|p| p[3] == 255).collect();
            assert!(photo.len() > 1000 && photo.len() < img.data.len(), "{what}: photo and empty canvas in the frame");
            for c in 0..3 {
                let (lo, hi) = photo.iter().fold((255, 0), |(lo, hi), p| (p[c].min(lo), p[c].max(hi)));
                assert!(hi - lo <= 2, "{what}: a flat photo runs from {lo} to {hi} (channel {c})");
            }
        }
    }

    /// The empty canvas is the same neutral in a picture of any depth, whatever the settings, and not the photo's edge
    /// carried outward (which the development sees there).
    #[test]
    fn an_empty_new_area_is_the_same_canvas_at_every_depth() {
        use crate::{DeepSamples, OutputDepth};
        let src = photo(120, 80);
        for warped in [false, true] {
            let mut s = expanded(Rect::new(-0.25, 0.0, 1.0, 1.0));
            s.geometry.vertical = if warped { 20.0 } else { 0.0 };
            s.light.exposure = 1.0;
            let at = |depth| render(&src, &SourceInfo::default(), &s, &RenderRequest { depth, ..RenderRequest::fit(150, 150) });
            let img = at(OutputDepth::U8).image;
            let i = (img.height / 2) * img.width + 3;
            assert_eq!(img.data[i], [196, 196, 196, 0], "warped: {warped}");
            match at(OutputDepth::U16).deep.unwrap().samples {
                DeepSamples::U16(v) => assert!(v[i * 3].abs_diff((196.0 / 255.0 * 65535.0) as u16) < 200, "{}", v[i * 3]),
                DeepSamples::F32(_) => panic!("16-bit asked for"),
            }
            for depth in [OutputDepth::F32Linear, OutputDepth::F32Hdr] {
                match at(depth).deep.unwrap().samples {
                    DeepSamples::F32(v) => assert_eq!(v[i * 3..i * 3 + 3], BLANK),
                    DeepSamples::U16(_) => panic!("floats asked for"),
                }
            }
        }
    }

    /// A window of a warped frame with an empty new area reads only its part of the source, and shows there what the whole
    /// frame shows, the photo's edge carried into the new area included.
    #[test]
    fn a_window_past_the_edge_reads_what_the_whole_frame_does() {
        let src = Rgb32f::from_fn(600, 400, |x, y| [0.1 + 0.6 * x as f32 / 600.0, 0.3, 0.2 + 0.5 * y as f32 / 400.0]);
        let mut s = expanded(Rect::new(-0.5, -0.4, 1.2, 1.3));
        s.geometry.vertical = 35.0;
        let frame = Frame::new(600, 400, &s, true);
        let (w, h) = frame.fit(300, 300);
        let whole = frame.sample(&src, w, h);
        let mut cuts = 0;
        for [x, y, ww, wh] in [[0, 0, 40, 40], [0, h / 2, 60, 30], [w - 50, h - 40, 50, 40], [w / 2, h / 2, 48, 48], [w / 4, 0, 64, h / 3]] {
            let win = frame.window(w, h, crate::PixelWindow { x, y, w: ww, h: wh });
            cuts += usize::from(win.source_cut(&win.sample_plan(600, 400, ww, wh), ww, wh).is_some());
            let part = win.sample(&src, ww, wh);
            for (i, p) in part.data.iter().enumerate() {
                let q = whole.get(x + i % ww, y + i / ww);
                assert!((0..3).all(|c| (p[c] - q[c]).abs() < 2e-3), "window at {x}, {y}, pixel {i}: {p:?}, whole {q:?}");
            }
        }
        assert!(cuts >= 4, "{cuts} of the windows read a part of the source");
    }

    #[test]
    fn the_fill_shows_past_the_edge_and_the_photo_is_unchanged() {
        let src = photo(120, 80);
        let mut s = expanded(Rect::new(-0.25, -0.1, 1.0, 1.0));
        s.expand_fill = Some(flat_fill(&src, &s, 0.8));
        let frame = Frame::new(120, 80, &s, true);
        let (w, h) = frame.fit(1000, 1000);
        let out = frame.sample(&src, w, h);
        let at = |n: Point| {
            let p = frame.norm_to_out(w, h).apply(n);
            out.get(p.x as usize, p.y as usize)
        };
        // the painted value is display-encoded: 0.8^2.2 × scale in linear light (out at the fill's
        // far side, where the join has let go of the photo's colours)
        let far = at(Point::new(-0.24, 0.5));
        assert!((far[0] - far[1]).abs() < 1e-3 && far[0] > 0.3, "{far:?}");
        // inside the photo: the photo
        let inside = at(Point::new(0.5, 0.5));
        assert!((inside[0] - src.get(60, 40)[0]).abs() < 0.02, "{inside:?}");
        assert!(missing(&frame, w, h).is_none());
        // the fill is in the stage cache key: a new fill is a new resample
        let other = {
            let mut o = s.clone();
            o.expand_fill = Some(flat_fill(&src, &o, 0.3));
            Frame::new(120, 80, &o, true)
        };
        assert_ne!(format!("{frame:?}"), format!("{other:?}"));
        // the crop moved past the fill: the part beyond it shows nothing
        let mut moved = s.clone();
        moved.crop.geometry.rect = Rect::new(-0.6, 0.0, 1.0, 1.0);
        let f = Frame::new(120, 80, &moved, true);
        let (w2, h2) = f.fit(400, 400);
        let gone = missing(&f, w2, h2).unwrap();
        assert!(gone[(h2 / 2) * w2 + 1]);
    }

    /// A picture from outside (a painter that re-rendered the whole canvas with its own tones) is
    /// a model's answer: the photo is untouched, and the new area carries the picture's content in
    /// the photo's tones.
    #[test]
    fn a_picture_from_outside_is_matched_to_the_photo_and_keeps_it() {
        // a photo with a little grain (the texture added over the new area is the photo's own)
        let src = Rgb32f::from_fn(200, 100, |x, y| {
            let g = ((x * 7 + y * 13) % 11) as f32 * 0.006;
            [0.35 + g, 0.3 + g, 0.25 + g]
        });
        let s = expanded(Rect::new(0.0, 0.0, 1.4, 1.0));
        let input = expand_input(&src, &SourceInfo::default(), &s, 256).unwrap();
        let (w, h) = input.size();
        // the painter's picture: vertical stripes in the new area, and the whole picture brighter and
        // bluer than the photo (it re-rendered the colours), at twice the canvas's size
        let pic = Rgb32f::from_fn(w * 2, h * 2, |x, y| {
            let base = input.image.get(x / 2, y / 2);
            let stripe = if (x / 32) % 2 == 0 { 0.15 } else { -0.15 };
            if input.known[(y / 2) * w + x / 2] { base.map(|v| v * 0.8 + 0.2) } else { [0.55 + stripe, 0.55 + stripe, 0.7 + stripe] }
        });
        let out = input.from_picture(&pic).unwrap();
        assert_eq!((out.width, out.height), (w, h));
        // the photo's pixels are the photo's
        for (i, k) in input.known.iter().enumerate().filter(|(_, k)| **k).take(2000) {
            assert!(*k);
            assert_eq!(out.data[i], input.image.data[i]);
        }
        // far from the photo the picture's stripes show (texture and tone matching keep their contrast)
        let far = |x: usize| out.get(x, h / 2);
        let known_w = (0..w).rev().find(|x| input.known[(h / 2) * w + x]).unwrap();
        // (stripes 16 canvas pixels wide: two columns in different ones, near the far end)
        let (a, b) = (far(w - 40), far(w - 40 - 16));
        assert!((a[0] - b[0]).abs() > 0.03, "the picture's content shows: {a:?} {b:?}");
        // tones matched: the picture was bluer, the photo's blue is lower
        let mean_blue = (known_w + 1..w).map(|x| out.get(x, h / 2)[2]).sum::<f32>() / (w - known_w - 1) as f32;
        assert!(mean_blue < 0.7, "{mean_blue}");
        // the join (`finish`'s) is smooth: right at the edge the new area is the photo's own colours
        let joined = input.joined(&out);
        let (edge_in, edge_out) = (joined.get(known_w, h / 2), joined.get(known_w + 1, h / 2));
        for c in 0..3 {
            assert!((edge_in[c] - edge_out[c]).abs() < 0.08, "{edge_in:?} {edge_out:?}");
        }
        // a picture of another shape, and an empty one, are refused
        assert!(input.from_picture(&Rgb32f::filled(w, h * 2, [0.5; 3])).is_none());
        assert!(input.from_picture(&Rgb32f::filled(0, 0, [0.5; 3])).is_none());
        // and it stores like any model's answer
        assert_eq!(input.finish(&out, "appleCloud").unwrap().model, "appleCloud");
    }

    #[test]
    fn the_stored_fill_keeps_only_the_new_area_and_a_ring() {
        let src = photo(200, 100);
        let s = expanded(Rect::new(0.0, 0.0, 1.3, 1.0));
        let input = expand_input(&src, &SourceInfo::default(), &s, 512).unwrap();
        let (w, h) = input.size();
        assert!(w <= 512 && h <= 512 && input.known.iter().any(|k| !k) && input.known.iter().any(|k| *k));
        let painted = Rgb32f::filled(w, h, [0.5; 3]);
        let f = input.finish(&painted, "migan").unwrap();
        assert_eq!(f.model, "migan");
        let px = f.fill.pixels().unwrap();
        // deep inside the photo: black (not stored); at its edge and past it: values
        let row = h / 2;
        assert_eq!(px[row * w + 5], [0.0; 3]);
        let edge = (0..w).find(|&x| !input.known[row * w + x]).unwrap();
        assert!(px[row * w + edge - 1][0] > 0.0 && px[row * w + edge + 2][0] > 0.0);
        // a canvas over the photo only: nothing to fill
        let inside = expanded(Rect::new(0.1, 0.1, 0.9, 0.9));
        assert!(expand_input(&src, &SourceInfo::default(), &inside, 512).is_none());
        assert!(expand_input(&src, &SourceInfo::default(), &DevelopSettings::default(), 512).is_none());
        assert!(input.finish(&Rgb32f::new(3, 3), "x").is_none());
    }

    #[test]
    fn the_fill_takes_the_photos_tone_along_its_edge() {
        // a photo and a darker fill with a fine checker: along the edge the stored fill has the photo's tone, past
        // the band its own, and the checker (finer than the blur) keeps its contrast
        // (darker towards the new area, so its edge is not the top of the canvas's encoding)
        let src = Rgb32f::from_fn(200, 100, |x, _| [0.6 - 0.4 * x as f32 / 200.0; 3]);
        let input = expand_input(&src, &SourceInfo::default(), &expanded(Rect::new(0.0, 0.0, 1.5, 1.0)), 512).unwrap();
        let (w, h) = input.size();
        let checker = |x: usize, y: usize| [if (x + y).is_multiple_of(2) { 0.25 } else { 0.35 }; 3];
        let painted = Rgb32f::from_fn(w, h, |x, y| if input.known[y * w + x] { input.image.get(x, y) } else { checker(x, y) });
        let px = input.finish(&painted, "test").unwrap().fill.pixels().unwrap();
        let encoded = |x: usize| (px[h / 2 * w + x][1] / input.scale).clamp(0.0, 1.0).powf(1.0 / 2.2);
        let edge = (0..w).find(|&x| !input.known[h / 2 * w + x]).unwrap();
        let photo = input.image.get(edge - 1, h / 2)[1];
        let near = (encoded(edge) + encoded(edge + 1)) / 2.0;
        assert!((near - photo).abs() < 0.03, "at the edge {near} against the photo's {photo}");
        let far = (encoded(w - 3) + encoded(w - 2)) / 2.0;
        assert!((far - 0.3).abs() < 0.01, "past the band the fill's own tone, {far}");
        assert!((encoded(edge) - encoded(edge + 1)).abs() > 0.08, "the checker stays at the edge");
    }

    #[test]
    fn the_classic_fill_continues_the_photo() {
        let src = photo(160, 100);
        let s = expanded(Rect::new(0.0, -0.2, 1.0, 1.2));
        let input = expand_input(&src, &SourceInfo::default(), &s, 200).unwrap();
        let out = input.classic();
        let (w, h) = input.size();
        assert_eq!((out.width, out.height), (w, h));
        // the strip above the photo continues its colours (blue rises downwards, so it's low there)
        let top = out.get(w / 2, 1);
        assert!(top.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v)), "{top:?}");
        assert!((top[1] - input.image.get(w / 2, h / 2)[1]).abs() < 0.1, "{top:?}");
    }

    #[test]
    fn texture_adds_the_photos_grain_to_a_smooth_answer() {
        // a noisy photo: the new strip, painted flat, gets grain like it
        let src = Rgb32f::from_fn(300, 200, |x, y| {
            let n = ((x * 7919 + y * 104_729) % 97) as f32 / 97.0;
            [0.3 + 0.1 * n, 0.3, 0.3]
        });
        let s = expanded(Rect::new(0.0, 0.0, 1.0, 1.3));
        let input = expand_input(&src, &SourceInfo::default(), &s, 512).unwrap();
        let (w, h) = input.size();
        let flat = Rgb32f::from_fn(w, h, |x, y| if input.known[y * w + x] { input.image.get(x, y) } else { [0.6, 0.58, 0.58] });
        let out = input.with_texture(&flat);
        let strip: Vec<f32> = (0..w).map(|x| out.get(x, h - 5)[0]).collect();
        let mean = strip.iter().sum::<f32>() / w as f32;
        let var = strip.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / w as f32;
        assert!(var > 1e-5, "grain in the new strip: {var}");
        assert!((mean - 0.6).abs() < 0.05, "the answer's colour stays: {mean}");
        // the photo's own pixels are untouched
        for (i, k) in input.known.iter().enumerate() {
            if *k {
                assert_eq!(out.data[i], flat.data[i]);
            }
        }
        assert_eq!(input.with_texture(&Rgb32f::new(2, 2)).width, 2);
    }

    #[test]
    fn the_crop_tool_view_holds_the_photo_the_crop_and_the_fill() {
        let src = photo(120, 80);
        let mut s = expanded(Rect::new(-0.6, 0.0, 1.0, 1.0));
        let v = view_rect(&s, 120.0, 80.0);
        assert!(v.x0 <= -0.6 && v.y0 <= -VIEW_MARGIN && v.x1 >= 1.0 + VIEW_MARGIN);
        let f = Frame::new(120, 80, &s, false);
        assert_eq!(f.crop.rect, v);
        // the photo shows inside the view, the rest is empty until generated
        let (w, h) = f.fit(600, 600);
        let out = f.sample(&src, w, h);
        let c = f.norm_to_out(w, h).apply(Point::new(0.5, 0.5));
        assert!((out.get(c.x as usize, c.y as usize)[0] - src.get(60, 40)[0]).abs() < 0.02);
        assert!(missing(&f, w, h).is_some());
        // a fill beyond the margin widens the view; hostile numbers stay within the limit
        s.crop.geometry.rect = Rect::new(f64::NAN, 0.0, 9.0, 1.0);
        let v = view_rect(&s, 120.0, 80.0);
        assert!(v.x1 <= 1.0 + EXPAND_MAX && v.x0 >= -EXPAND_MAX && v.x0.is_finite());
    }

    /// A fill of a flat colour (display-encoded) over the new area, for `s`'s crop.
    fn coloured_fill(src: &Rgb32f, s: &DevelopSettings, rgb: [f32; 3]) -> ExpandFill {
        let input = expand_input(src, &SourceInfo::default(), s, 256).unwrap();
        let (w, h) = input.size();
        let painted = Rgb32f::from_fn(w, h, |x, y| if input.known[y * w + x] { input.image.get(x, y) } else { rgb });
        input.finish(&painted, "test").unwrap()
    }

    /// The photo the crop reaches past on the left, as `warped` (a perspective correction, which is how a lens
    /// correction frames a photo too) or not, with a coloured fill.
    fn expanded_with_fill(src: &Rgb32f, warped: bool) -> DevelopSettings {
        let mut s = expanded(Rect::new(-0.25, -0.1, 1.0, 1.0));
        s.geometry.vertical = if warped { 40.0 } else { 0.0 };
        s.expand_fill = Some(coloured_fill(src, &s, [0.8, 0.5, 0.3]));
        s
    }

    /// The pixels of `img` (a render of `s`) around the normalized point `n`: one in the new area, one in the photo.
    fn around(img: &Rgba8, s: &DevelopSettings, n: Point) -> Vec<[u8; 4]> {
        let frame = Frame::new(120, 80, s, true);
        let (w, h) = frame.fit(img.width, img.height);
        assert_eq!((w, h), (img.width, img.height));
        let p = frame.norm_to_out(w, h).apply(n);
        let (cx, cy) = (p.x as usize, p.y as usize);
        (cy - 3..=cy + 3).flat_map(|y| (cx - 3..=cx + 3).map(move |x| img.get(x, y))).collect()
    }

    /// How far, per pixel and summed over the channels, `a` is from `b`.
    fn distance(a: &[[u8; 4]], b: &[[u8; 4]]) -> f64 {
        a.iter().zip(b).map(|(p, q)| (0..3).map(|c| f64::from(p[c].abs_diff(q[c]))).sum::<f64>()).sum::<f64>() / a.len() as f64
    }

    /// HB-904: a fill meets the photo in the vignetting correction the photo has when it is drawn, not the one it had when
    /// the fill was painted. A CR3's vignetting is measured from its pixels and came out otherwise in another session
    /// (on the reported photo the wall's green at the edge went from 217 to 234 while the fill stayed at 216), and the
    /// Vignetting slider can move after Generate: the fill, stored in the corrected light it was painted in, stepped
    /// against the photo, more toward the corners. It is stored without the gain and takes the photo's edge's.
    #[test]
    fn a_fill_takes_the_vignetting_correction_the_photo_has_when_drawn() {
        let src = Rgb32f::filled(120, 80, [0.3; 3]);
        // the model continues the photo: each new pixel the colour of the photo's nearest canvas pixel
        let fill_at = |vignetting: f64| {
            let mut s = expanded(Rect::new(-0.25, -0.2, 1.0, 1.0));
            s.optics.vignetting = vignetting;
            let input = expand_input(&src, &SourceInfo::default(), &s, 256).unwrap();
            let (w, h) = input.size();
            let nearest = |x: usize, y: usize| {
                let (mut best, mut d) = ([0.0; 3], usize::MAX);
                for (i, k) in input.known.iter().enumerate() {
                    let (kx, ky) = (i % w, i / w);
                    let e = kx.abs_diff(x).max(ky.abs_diff(y));
                    if *k && e < d {
                        (best, d) = (input.image.get(kx, ky), e);
                    }
                }
                best
            };
            let painted = Rgb32f::from_fn(w, h, |x, y| if input.known[y * w + x] { input.image.get(x, y) } else { nearest(x, y) });
            let fill = input.finish(&painted, "test").unwrap();
            assert!(fill.ungained);
            fill
        };
        let req = RenderRequest::fit(300, 300);
        for (painted, drawn) in [(0.0, 80.0), (80.0, 0.0), (80.0, 40.0)] {
            let mut s = expanded(Rect::new(-0.25, -0.2, 1.0, 1.0));
            s.expand_fill = Some(fill_at(painted));
            s.optics.vignetting = drawn;
            let img = render(&src, &SourceInfo::default(), &s, &req).image;
            let frame = Frame::new(120, 80, &s, true);
            let at = |n: Point| {
                let p = frame.norm_to_out(img.width, img.height).apply(n);
                img.get(p.x as usize, p.y as usize)
            };
            // a pixel either side of the left edge and of the top edge
            for (outside, inside) in [(Point::new(-0.006, 0.5), Point::new(0.006, 0.5)), (Point::new(0.5, -0.009), Point::new(0.5, 0.009))] {
                let (a, b) = (at(outside), at(inside));
                let step = (0..3).map(|c| a[c].abs_diff(b[c])).max().unwrap_or(0);
                assert!(step <= 3, "painted at {painted}, drawn at {drawn}: {a:?} past the edge, {b:?} on the photo");
            }
        }
    }

    /// Every edit that works on a pixel's own colour and place reaches the new area as it reaches the photo: the fill
    /// is put in at the resample, before white balance, and nothing after that tells the two apart.
    #[test]
    fn edits_reach_the_new_area_as_they_reach_the_photo() {
        let src = photo(120, 80);
        let edits: Vec<(&str, fn(&mut DevelopSettings))> = vec![
            ("exposure", |s| s.light.exposure = 1.0),
            ("contrast", |s| s.light.contrast = 60.0),
            ("highlights", |s| s.light.highlights = -80.0),
            ("temperature", |s| {
                s.wb.mode = lightcraft_develop::WbMode::Custom;
                s.wb.temp = 9000.0;
            }),
            ("saturation", |s| s.color.saturation = -80.0),
            ("vibrance", |s| s.color.vibrance = 80.0),
            ("tone curve", |s| s.curve.highlights = -60.0),
            ("dehaze", |s| s.effects.dehaze = 60.0),
            ("vignette", |s| s.vignette.amount = -80.0),
            ("grain", |s| s.grain.amount = 80.0),
            ("black and white", |s| s.treatment = lightcraft_develop::Treatment::Bw),
            ("calibration", |s| s.calibration.red_hue = 50.0),
        ];
        let req = RenderRequest::fit(300, 300);
        for warped in [false, true] {
            let base = expanded_with_fill(&src, warped);
            let before = render(&src, &SourceInfo::default(), &base, &req).image;
            let past = Point::new(-0.2, 0.5);
            let was = around(&before, &base, past);
            for (name, edit) in &edits {
                let mut s = base.clone();
                edit(&mut s);
                let after = render(&src, &SourceInfo::default(), &s, &req).image;
                let moved = distance(&around(&after, &s, past), &was);
                assert!(moved > 3.0, "{name} (warped: {warped}) left the new area as it was: {moved}");
            }
        }
    }

    /// The model is given the photo as the render resamples it, before any of the user's edits of light and colour: the
    /// same crop gives the same canvas whatever the sliders say, and the fill is stored in that light.
    #[test]
    fn the_model_sees_the_photo_without_the_users_edits() {
        let src = photo(120, 80);
        let plain = expanded(Rect::new(-0.25, -0.1, 1.0, 1.0));
        let mut edited = plain.clone();
        edited.light.exposure = 1.5;
        edited.wb = lightcraft_develop::WhiteBalance { mode: lightcraft_develop::WbMode::Custom, temp: 3200.0, tint: 30.0, ..Default::default() };
        edited.color.saturation = -60.0;
        edited.curve.highlights = -50.0;
        edited.effects.dehaze = 40.0;
        edited.optics.defringe_purple_amount = 10.0;
        edited.spots.push(lightcraft_develop::Spot { points: vec![Point::new(0.5, 0.5)], size: 0.05, ..Default::default() });
        let (a, b) =
            (expand_input(&src, &SourceInfo::default(), &plain, 256).unwrap(), expand_input(&src, &SourceInfo::default(), &edited, 256).unwrap());
        assert_eq!(a.image.data, b.image.data);
        assert_eq!(a.lin.data, b.lin.data);
    }

    /// Generative Expand's fill is stored in the plain light (the model is given the photo without the Camera Matching
    /// look) and gets the look where it goes in, as the photo's source got it from the engine: switching the profile after
    /// Generate moves the new area with the photo. A fill from before (unmarked) is put in as it was.
    #[test]
    fn a_plain_fill_takes_the_camera_matching_look_like_the_photo() {
        let src = photo(120, 80);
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
        let info = SourceInfo { raw: true, camera_match: Some(Arc::new(look.clone())), ..SourceInfo::default() };
        let mut colour = expanded(Rect::new(-0.25, -0.1, 1.0, 1.0));
        colour.expand_fill = Some(coloured_fill(&src, &colour, [0.8, 0.5, 0.3]));
        assert!(colour.expand_fill.as_ref().is_some_and(|f| f.fill.plain));
        let mut camera = colour.clone();
        camera.profile.id = crate::profiles::CAMERA.into();
        // the engine puts the look on the source of a render with the profile
        let mut looked = src.clone();
        look.look().apply_image(&mut looked);
        let sample = |src: &Rgb32f, s: &DevelopSettings, n: Point| {
            let frame = crate::frame_for(src, &info, s, true);
            let (w, h) = frame.fit(300, 300);
            let out = frame.sample(src, w, h);
            let p = frame.norm_to_out(w, h).apply(n);
            out.get(p.x as usize, p.y as usize)
        };
        let (past, inside) = (Point::new(-0.2, 0.5), Point::new(0.5, 0.5));
        let (plain, matched) = (sample(&src, &colour, past), sample(&looked, &camera, past));
        let want = look.look().apply(plain);
        assert!((0..3).all(|c| (matched[c] - want[c]).abs() < 2e-3 * want[c].max(0.05)), "the new area: {matched:?} vs {want:?}");
        let want = look.look().apply(sample(&src, &colour, inside));
        let got = sample(&looked, &camera, inside);
        assert!((0..3).all(|c| (got[c] - want[c]).abs() < 2e-3 * want[c].max(0.05)), "the photo: {got:?} vs {want:?}");
        // an older fill (not stored plain) is put in as it is, with the profile or without
        let mut old = camera.clone();
        if let Some(f) = old.expand_fill.as_mut() {
            f.fill.plain = false;
        }
        let mut old_colour = old.clone();
        old_colour.profile.id = "lc.color".into();
        let whole = |s: &DevelopSettings| {
            let frame = crate::frame_for(&looked, &info, s, true);
            let (w, h) = frame.fit(300, 300);
            frame.sample(&looked, w, h).data
        };
        assert_eq!(whole(&old), whole(&old_colour));
        assert!((0..3).all(|c| (sample(&looked, &old, past)[c] - plain[c]).abs() < 1e-6), "the fill as painted");
    }

    /// An Apple ProRAW's local tone map (a gain per pixel) reaches the new area, in a frame with a lens or perspective
    /// warp too (its pixels past the photo have no source position there: they take the photo's nearest edge's gain).
    /// Without it the new area stayed as the model painted it while the photo was lifted by the map.
    #[test]
    fn the_cameras_local_tone_map_reaches_the_new_area_under_a_warp() {
        use lightcraft_raw::gaintable::{GainTableMap, SourcePlacement};
        let src = photo(120, 80);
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
            gains: vec![2.0, 2.0],
        };
        let placement = SourcePlacement { rect: [0.0, 0.0, 1.0, 1.0], orientation: lightcraft_geom::Orientation::Normal };
        let plain = SourceInfo { raw: true, ..SourceInfo::default() };
        let toned = SourceInfo { local_tone: Some(Arc::new(crate::local_tone::LocalTone { map, placement })), ..plain.clone() };
        let req = RenderRequest::fit(300, 300);
        for warped in [false, true] {
            let s = expanded_with_fill(&src, warped);
            let (a, b) = (render(&src, &plain, &s, &req).image, render(&src, &toned, &s, &req).image);
            for (what, n) in [("the new area", Point::new(-0.2, 0.5)), ("the photo", Point::new(0.5, 0.5))] {
                // (twice the light is well over 30 levels brighter at both)
                let lifted = distance(&around(&b, &s, n), &around(&a, &s, n));
                assert!(lifted > 30.0, "the local tone map lifts {what} (warped: {warped}): {lifted}");
            }
        }
    }

    /// A plane over the source (a segmentation matte, a depth map) goes on into the new area as its nearest edge, in a
    /// frame with a warp as in one without; outside a warp's image without Expand it is still 0.
    #[test]
    fn a_plane_over_the_source_goes_on_into_the_new_area() {
        let plane = lightcraft_raster::Plane { width: 8, height: 8, data: vec![1.0; 64] };
        for warped in [false, true] {
            let mut s = expanded(Rect::new(-0.25, -0.1, 1.0, 1.0));
            s.geometry.vertical = if warped { 40.0 } else { 0.0 };
            let frame = Frame::new(120, 80, &s, true);
            let (w, h) = frame.fit(300, 300);
            let p = frame.norm_to_out(w, h).apply(Point::new(-0.2, 0.5));
            let out = crate::masks::source_to_out(&plane, &frame, w, h);
            assert_eq!(out.get(p.x as usize, p.y as usize), 1.0, "warped: {warped}");
        }
        // without Expand a warp's empty corners stay 0
        let mut s = DevelopSettings::default();
        s.geometry.vertical = 40.0;
        let frame = Frame::new(120, 80, &s, true);
        let (w, h) = frame.fit(300, 300);
        assert!(crate::masks::source_to_out(&plane, &frame, w, h).data.contains(&0.0));
    }

    #[test]
    fn hostile_fills_render_blank_not_panic() {
        let src = photo(60, 40);
        let mut s = expanded(Rect::new(-0.5, 0.0, 1.0, 1.0));
        let mut f = flat_fill(&src, &s, 0.5);
        f.fill.data = "!!".into();
        s.expand_fill = Some(f.clone());
        let out = Frame::new(60, 40, &s, true).sample(&src, 90, 40);
        assert_eq!(out.get(2, 20), src.get(0, 20), "no fill: the photo's edge, which the render then clears");
        assert_eq!(render(&src, &SourceInfo::default(), &s, &RenderRequest::fit(90, 40)).image.get(2, 20)[3], 0);
        f.fill.w = 100_000;
        f.fill.rect = [f64::NAN, 0.0, 1.0, 1.0];
        s.expand_fill = Some(f);
        let _ = render(&src, &SourceInfo::default(), &s, &RenderRequest::fit(90, 40));
        assert!(near_new(&[], 0, 0, 3).is_empty());
        assert_eq!(reach(&[], 0, 0), 1.0);
    }

    /// A wall lit from below with `grain`, `w` × `h`, the new area `up` of its height above it.
    fn lit_wall(w: usize, h: usize, up: f64, grain: f32) -> ExpandInput {
        let src = Rgb32f::from_fn(w, h, |x, y| {
            let noise = ((x * 7919 + y * 104_729) % 97) as f32 / 97.0 - 0.5;
            let v = 0.08 + 0.5 * y as f32 / h as f32 + grain * noise;
            // a dark post crossing the edge
            let v = if (w * 9 / 20..w * 11 / 20).contains(&x) { v * 0.25 } else { v };
            [v, v * 0.8, v * 0.6]
        });
        expand_input(&src, &SourceInfo::default(), &expanded(Rect::new(0.0, -up, 1.0, 1.0)), 256).unwrap()
    }

    /// First row of the photo on the canvas (the new area is above it).
    fn top_row(input: &ExpandInput) -> usize {
        let (w, h) = input.size();
        (0..h).find(|&y| input.known.get(y * w + w / 4).copied().unwrap_or(false)).unwrap()
    }

    /// An answer that goes on as the photo does (the wall's light, a post crossing the edge) is kept
    /// as it was painted: the join takes out a difference at the edge and there is none. Before
    /// 2026-12-13 it faded the answer in from the photo's edge colours spread flat, which bent the
    /// light and smeared the post along the edge: the line seen above an expanded photo.
    #[test]
    fn an_answer_that_continues_the_photo_meets_it_with_no_line() {
        // (no grain: the answer couldn't know it)
        let input = lit_wall(240, 160, 0.3, 0.0);
        let (w, h) = input.size();
        let top = top_row(&input);
        // the truth: each column's light carried on upwards as it goes along the photo's first rows
        // (a line in linear light)
        let truth = Rgb32f::from_fn(w, h, |x, y| {
            if input.known[y * w + x] {
                return input.image.get(x, y);
            }
            let (a, b) = (top, top + 3);
            let (pa, pb) = (input.lin.get(x, a), input.lin.get(x, b));
            let t = (y as f32 - a as f32) / (b - a) as f32;
            std::array::from_fn(|c| ((pa[c] + (pb[c] - pa[c]) * t).max(0.0) / input.scale).clamp(0.0, 1.0).powf(1.0 / 2.2))
        });
        let joined = input.joined(&truth);
        let (worst, at) = (top.saturating_sub(24)..top)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .map(|(x, y)| ((0..3).map(|c| (joined.get(x, y)[c] - truth.get(x, y)[c]).abs()).fold(0.0, f32::max), (x, top - y)))
            .fold((0.0, (0, 0)), |a, b| if b.0 > a.0 { b } else { a });
        assert!(worst < 2.0 / 255.0, "the join moved a perfect answer by {:.2} levels at {at:?} (column, rows above the edge)", worst * 255.0);
    }

    /// Classic's fill on a wall stays at the wall's level along the photo's edge. Before 2026-12-13
    /// it took its grain from a copy of the photo's pixels, whose level dropped to the photo's over
    /// its last rows: a line some 5 levels dark along the edge.
    #[test]
    fn the_classic_fill_has_no_rim_along_the_edge() {
        let input = lit_wall(300, 200, 0.3, 0.01);
        let (w, _) = input.size();
        let top = top_row(&input);
        let fill = input.classic();
        // the wall left of the post
        let row = |img: &Rgb32f, y: usize| (0..w * 2 / 5).map(|x| img.get(x, y)[0]).sum::<f32>() / (w * 2 / 5) as f32;
        let edge = row(&input.image, top);
        for y in top - 4..top {
            let off = (row(&fill, y) - edge) * 255.0;
            assert!(off.abs() < 1.0, "row {} above the edge is {off:.2} levels off", top - y);
        }
    }
}
