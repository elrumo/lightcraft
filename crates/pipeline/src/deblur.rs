//! Deblur: areas of the photo a model restored detail in ([`lightcraft_develop::Deblur`]), drawn just before the spots.
//!
//! Making one: [`DeblurInput::new`] reads the area from the original, one to one, in its plain light (the decode with its
//! Denoise: no look, local tone map, white balance or negative conversion, no other Deblur and no spot), and
//! [`DeblurInput::restore`] hands it to the network in overlapping tiles. Each answer is matched to the photo's own tones
//! over [`TONE_SIGMA`] pixels (the networks shift a tile's brightness by a few levels), so a tile adds detail and never a
//! tone, and tiles meet without a seam. Pixels too bright for the network stay the photo's.
//!
//! Drawing one ([`apply`]): the stored pixels get the Camera Matching look, are laid over the output, and get the very steps
//! the photo got before the retouching stage, so every later edit of the photo applies to them too. No detail is
//! synthesized and no edge is matched: the fill is the photo.
//!
//! The whole photo is another matter ([`whole`]): its pixels would be too many to store.

use lightcraft_develop::{Deblur, DeblurFill, DevelopSettings, MAX_DEBLUR, MAX_DEBLUR_SIDE, SpotMode};
use lightcraft_geom::{Affine, Point};
use lightcraft_raster::blur::gaussian;
use lightcraft_raster::resample::{Filter, resize};
use lightcraft_raster::{PixelView, Rgb32f, par_rows};

use crate::masks::SegGrid;
use crate::spots::{dist_to_path, distance_to_inside, edge_radii, radius_px, smooth};
use crate::{Plan, SourceInfo, colorize};

pub mod whole;

/// Side of the square the networks take.
pub const TILE: usize = 512;
/// How far neighbouring tiles overlap at least, and how wide the ramp between them is.
const OVERLAP: usize = 64;
/// Photo the network sees around the area on every side, where there is some.
const CONTEXT: usize = 64;
/// Width of the tone match, in pixels of the original (a Gaussian's sigma).
const TONE_SIGMA: f32 = 16.0;
/// Largest side of an area, in pixels of the original (its picture adds the feather's reach). A settings file may hold a
/// larger picture ([`MAX_DEBLUR_SIDE`]), but one that size is 4 to 10 MB, written again with every later edit.
pub const MAX_AREA: usize = 1024;
/// The error for a larger one (frontends translate it: keep the words).
pub const TOO_LARGE: &str = "The area is too large: paint a smaller part of the photo";
/// Display encoding of what the network sees.
const GAMMA: f32 = 2.2;
/// Encoded brightness from which the photo's own pixels come back; at 1 (clipped for the network) they are all there is.
const BRIGHT: f32 = 0.95;
/// Pixels further than this past what the area can ever show are stored flat, so they pack to nothing. (Pixels nearer are
/// the photo's: a small preview averages a few of them into the area's edge.)
const SPARE: f32 = 32.0;
/// Side of the blocks that decides for, for a stroke.
const BLOCK: usize = 8;

/// The area a network restores, and what it takes to store its answer.
pub struct DeblurInput {
    /// The area and its context, encoded for the network: `(v / scale)^(1 / 2.2)`, 0..=1.
    image: Rgb32f,
    /// The same in linear plain light.
    lin: Rgb32f,
    scale: f32,
    /// The area in `image`: x0, y0, x1, y1.
    area: [usize; 4],
    /// The area on the photo, normalized.
    rect: [f64; 4],
    /// For each pixel of the area, whether it is worth keeping (see [`SPARE`]).
    near: Vec<bool>,
}

impl DeblurInput {
    /// The pixels `d` needs on `src`, the photo's original in its plain light, framed by `s`.
    pub fn new<'a>(src: impl Into<PixelView<'a>>, info: &SourceInfo, s: &DevelopSettings, d: &Deblur) -> Result<DeblurInput, String> {
        const OUTSIDE: &str = "the area is outside the photo";
        let src: PixelView<'a> = src.into();
        let mut whole = s.clone();
        whole.crop = Default::default();
        whole.expand_fill = None;
        let whole = crate::upright::resolve(src, info, &crate::profiles::effective(&whole, info)).into_owned();
        let frame = crate::frame_for(src, info, &whole, false);
        let (w, h) = (frame.ow as usize, frame.oh as usize);
        let to_px = Affine::scale(frame.ow, frame.oh);
        let area = Area::new(d, &to_px, frame.ow.max(frame.oh)).ok_or(OUTSIDE)?;
        // (as far as Feather 100 reaches: Feather changes later without a new run)
        let reach = area.outer(100.0);
        let b = area.span(reach).ok_or(OUTSIDE)?;
        let [x0, y0, x1, y1] = [b[0].floor().max(0.0), b[1].floor().max(0.0), b[2].ceil().min(w as f64), b[3].ceil().min(h as f64)];
        if x1 <= x0 || y1 <= y0 {
            return Err(OUTSIDE.into());
        }
        let [x0, y0, x1, y1] = [x0, y0, x1, y1].map(|v| v as usize);
        let (aw, ah) = (x1 - x0, y1 - y0);
        if aw > MAX_DEBLUR_SIDE || ah > MAX_DEBLUR_SIDE || area_side(d, frame.ow, frame.oh) > MAX_AREA as f64 + 1.0 {
            return Err(TOO_LARGE.into());
        }
        let ((rx0, rx1), (ry0, ry1)) = (with_context(x0, x1, w), with_context(y0, y1, h));
        let part = frame.window_at(w, h, [rx0, ry0, rx1, ry1].map(|v| v as f64));
        let lin = part.sample(src, rx1 - rx0, ry1 - ry0).map(|p| p.map(|v| if v.is_finite() { v.max(0.0) } else { 0.0 }));
        let scale = white_of(&lin);
        let image = lin.map(|p| p.map(|v| (v / scale).clamp(0.0, 1.0).powf(1.0 / GAMMA)));
        let near = area.near((x0, y0), aw, ah, &to_px, reach + SPARE);
        let rect = [x0 as f64 / frame.ow, y0 as f64 / frame.oh, x1 as f64 / frame.ow, y1 as f64 / frame.oh];
        Ok(DeblurInput { image, lin, scale, area: [x0 - rx0, y0 - ry0, x1 - rx0, y1 - ry0], rect, near })
    }

    /// Run the network over the area: `run` gets a tile (`3 × 512 × 512` numbers, a channel after the other), its number and
    /// how many there are, and answers as many numbers, or `None` to stop (then so does this).
    pub fn restore(&self, run: &mut dyn FnMut(Vec<f32>, usize, usize) -> Result<Option<Vec<f32>>, String>) -> Result<Option<DeblurFill>, String> {
        let (w, h) = (self.image.width, self.image.height);
        let (xs, ys) = (starts(w), starts(h));
        let ramp = tile_ramp();
        // (colours and the weight they were added with)
        let mut sum = vec![[0f32; 4]; w * h];
        let count = xs.len() * ys.len();
        for (k, (y0, x0)) in ys.iter().flat_map(|y| xs.iter().map(move |x| (*y, *x))).enumerate() {
            // (a photo smaller than a tile is mirrored at its edges)
            let photo = Rgb32f::from_fn(TILE, TILE, |x, y| self.image.get(mirrored(x0 + x, w), mirrored(y0 + y, h)));
            let input: Vec<f32> = (0..3).flat_map(|c| photo.data.iter().map(move |p| p[c])).collect();
            let Some(answer) = run(input, k, count)? else { return Ok(None) };
            let tile = toned(&answer, &photo).ok_or("Deblur's model gave a picture of another size")?;
            for (y, wy) in ramp.iter().enumerate().take(h - y0) {
                for (x, wx) in ramp.iter().enumerate().take(w - x0) {
                    if let Some(s) = sum.get_mut((y0 + y) * w + x0 + x) {
                        let (p, a) = (tile.get(x, y), wx * wy);
                        *s = [s[0] + p[0] * a, s[1] + p[1] * a, s[2] + p[2] * a, s[3] + a];
                    }
                }
            }
        }
        self.finish(&sum).map(Some).ok_or_else(|| "Deblur made no picture".to_string())
    }

    fn finish(&self, sum: &[[f32; 4]]) -> Option<DeblurFill> {
        let [x0, y0, x1, y1] = self.area;
        let (aw, ah) = (x1 - x0, y1 - y0);
        let mut px = vec![[0f32; 3]; aw * ah];
        par_rows(&mut px, aw, |y, row| {
            for (x, out) in row.iter_mut().enumerate() {
                let (ix, iy) = (x0 + x, y0 + y);
                let (seen, photo) = (self.image.get(ix, iy), self.lin.get(ix, iy));
                let s = sum.get(iy * self.image.width + ix).copied().unwrap_or_default();
                let keep = if s[3] > 0.0 { smooth(BRIGHT, 1.0, seen[0].max(seen[1]).max(seen[2])) } else { 1.0 };
                *out = std::array::from_fn(|c| {
                    let made = if keep < 1.0 { self.scale * (s[c] / s[3]).clamp(0.0, 1.0).powf(GAMMA) } else { 0.0 };
                    made + (photo[c] - made) * keep
                });
            }
        });
        let kept = || px.iter().zip(&self.near).filter(|(_, n)| **n).map(|(p, _)| p);
        let n = kept().count().max(1) as f64;
        let flat: [f32; 3] = std::array::from_fn(|c| (kept().map(|p| f64::from(p[c])).sum::<f64>() / n) as f32);
        px.iter_mut().zip(&self.near).filter(|(_, n)| !**n).for_each(|(p, _)| *p = flat);
        DeblurFill::from_linear(aw, ah, self.rect, &px)
    }
}

/// The longer side of what was painted (the points and the brush, or a mask's own box) on a photo of `w × h` pixels, cut to
/// the photo: what [`MAX_AREA`] limits. The feather's reach is not counted.
pub fn area_side(d: &Deblur, w: f64, h: f64) -> f64 {
    let reach = if d.shape.is_some() { 0.0 } else { radius_px(d.size, w.max(h)) };
    let Some(b) = span(d.points.iter().map(|p| (p.x * w, p.y * h)), reach) else { return 0.0 };
    let side = |lo: f64, hi: f64, n: f64| (hi.min(n) - lo.max(0.0)).max(0.0);
    side(b[0], b[2], w).max(side(b[1], b[3], h))
}

/// `x0..x1` with its context on a photo `n` long: at least a tile, where the photo is that long.
fn with_context(x0: usize, x1: usize, n: usize) -> (usize, usize) {
    let (lo, hi) = (x0.saturating_sub(CONTEXT), (x1 + CONTEXT).min(n));
    let lo = lo.saturating_sub(TILE.saturating_sub(hi - lo) / 2);
    let hi = hi.max(lo + TILE).min(n);
    (lo.min(hi.saturating_sub(TILE)), hi)
}

/// Where the tiles along a side of `n` pixels start: each [`OVERLAP`] into the one before, the last one moved back to fit.
fn starts(n: usize) -> Vec<usize> {
    let last = n.saturating_sub(TILE);
    (0..last).step_by(TILE - OVERLAP).chain([last]).collect()
}

/// How much each of a tile's rows and columns counts where tiles overlap.
fn tile_ramp() -> Vec<f32> {
    (0..TILE).map(|i| smooth(0.0, OVERLAP as f32, i.min(TILE - 1 - i) as f32 + 0.5)).collect()
}

/// Pixel `i` of a side of `n`, mirrored at its end.
fn mirrored(i: usize, n: usize) -> usize {
    let n = n.max(1);
    let t = i % (2 * n);
    if t < n { t } else { 2 * n - 1 - t }
}

/// The linear value the network sees as white: the brightest one, but at most twice what all but one pixel in a hundred
/// stay under, so a lamp in the area doesn't leave the rest in the dark.
fn white_of(img: &Rgb32f) -> f32 {
    let mut v: Vec<f32> = img.data.iter().map(|p| p[0].max(p[1]).max(p[2])).collect();
    let top = v.iter().copied().fold(0.0, f32::max);
    if v.is_empty() {
        return 1.0;
    }
    let at = v.len() * 99 / 100;
    let usual = *v.select_nth_unstable_by(at, f32::total_cmp).1;
    // (a black area with a speck of light keeps the speck's scale)
    if usual > 1e-4 { top.min(2.0 * usual) } else { top.max(1e-4) }
}

/// The network's `answer` for the tile `photo` with the photo's tones: its own detail finer than [`TONE_SIGMA`] on the
/// photo's broader one. `None` when it isn't a tile.
fn toned(answer: &[f32], photo: &Rgb32f) -> Option<Rgb32f> {
    let n = TILE * TILE;
    let (r, g, b) = (answer.get(..n)?, answer.get(n..2 * n)?, answer.get(2 * n..3 * n)?);
    // (held near the range: a wild value would spread through the blur)
    let made =
        Rgb32f { width: TILE, height: TILE, data: r.iter().zip(g).zip(b).map(|((r, g), b)| [*r, *g, *b].map(|v| v.clamp(-0.5, 1.5))).collect() };
    let (of_made, of_photo) = (gaussian(&made, TONE_SIGMA), gaussian(photo, TONE_SIGMA));
    let data =
        made.data.iter().zip(&of_made.data).zip(&of_photo.data).map(|((m, a), b)| std::array::from_fn(|c| (m[c] - a[c] + b[c]).clamp(0.0, 1.0)));
    Some(Rgb32f { width: TILE, height: TILE, data: data.collect() })
}

/// An area in the pixels of some picture of the photo: a stroke, or a mask's outline.
struct Area {
    shape: Option<SegGrid>,
    /// The stroke's points, or the corners of the outline's box.
    pts: Vec<(f32, f32)>,
    radius: f32,
}

impl Area {
    /// `d` on a picture `to_px` maps normalized places to, `ppl` pixels to the long edge. `None` when it has no place.
    fn new(d: &Deblur, to_px: &Affine, ppl: f64) -> Option<Area> {
        let (shape, places) = match &d.shape {
            Some(m) => {
                let r = m.bounds()?;
                (Some(SegGrid::new(m)?), [(r[0], r[1]), (r[2], r[1]), (r[0], r[3]), (r[2], r[3])].map(|(x, y)| Point::new(x, y)).to_vec())
            }
            None => (None, d.points.clone()),
        };
        let mut pts: Vec<(f32, f32)> = Vec::with_capacity(places.len());
        for p in places.iter().map(|p| to_px.apply(*p)).filter(|p| p.x.is_finite() && p.y.is_finite()) {
            let p = (p.x as f32, p.y as f32);
            // (a slow stroke's points sit on each other)
            if shape.is_some() || pts.last().is_none_or(|q| (p.0 - q.0).hypot(p.1 - q.1) >= 0.5) {
                pts.push(p);
            }
        }
        (!pts.is_empty()).then(|| Area { shape, pts, radius: radius_px(d.size, ppl) as f32 })
    }

    /// The distance at which the area ends for a feather of `feather` %; it starts to fade at [`Self::inner`]. A stroke fades
    /// as a Remove spot; an outline is not widened by the size, and fades as far out from it.
    fn outer(&self, feather: f64) -> f32 {
        let outer = edge_radii(SpotMode::Remove, self.radius, feather).1;
        if self.shape.is_some() { (outer - self.radius).max(0.5) } else { outer }
    }

    fn inner(&self) -> f32 {
        if self.shape.is_some() { 0.0 } else { self.radius }
    }

    /// The box that holds everything within `reach` of the area.
    fn span(&self, reach: f32) -> Option<[f64; 4]> {
        span(self.pts.iter().map(|p| (f64::from(p.0), f64::from(p.1))), f64::from(reach))
    }

    /// The distance to an outline of each pixel of the `w × h` box at `at`, measured past the box too as far as `outer`
    /// (`None` for a stroke: [`dist_to_path`] says it).
    fn shape_distance(&self, at: (usize, usize), w: usize, h: usize, to_norm: &Affine, outer: f32) -> Option<Vec<f32>> {
        let grid = self.shape.as_ref()?;
        let m = outer.ceil().max(0.0) as usize + 1;
        let (bw, bh) = (w + 2 * m, h + 2 * m);
        let mut inside = vec![false; bw * bh];
        par_rows(&mut inside, bw, |y, row| {
            for (x, on) in row.iter_mut().enumerate() {
                let px = |v: usize, at: usize| (at + v) as f64 - m as f64 + 0.5;
                let n = to_norm.apply(Point::new(px(x, at.0), px(y, at.1)));
                *on = grid.contains(n) && grid.logit(n) > 0.0;
            }
        });
        let d = distance_to_inside(bw, bh, &inside);
        Some((0..h).flat_map(|y| d.get((y + m) * bw + m..(y + m) * bw + m + w).unwrap_or_default().iter().copied()).collect())
    }

    /// Whether each pixel of the `w × h` box at `at` is within `reach` of the area (a stroke is measured a block at a time).
    fn near(&self, at: (usize, usize), w: usize, h: usize, to_px: &Affine, reach: f32) -> Vec<bool> {
        let to_norm = to_px.inverse().unwrap_or(Affine::IDENTITY);
        // (what is past the box can't be nearer than its own edge by more than the reach that made the box)
        if let Some(d) = self.shape_distance(at, w, h, &to_norm, 1.0) {
            return d.iter().map(|d| *d < reach).collect();
        }
        let blocks = w.div_ceil(BLOCK);
        let mut on = vec![false; blocks * h.div_ceil(BLOCK)];
        let half = BLOCK as f32 / 2.0;
        par_rows(&mut on, blocks, |y, row| {
            for (x, on) in row.iter_mut().enumerate() {
                let q = ((at.0 + x * BLOCK) as f32 + half, (at.1 + y * BLOCK) as f32 + half);
                *on = dist_to_path(&self.pts, q) < reach + half * std::f32::consts::SQRT_2;
            }
        });
        (0..w * h).map(|i| on.get(i / w / BLOCK * blocks + i % w / BLOCK).copied().unwrap_or(true)).collect()
    }
}

/// The box around `pts`, `grow` wider on every side.
fn span(pts: impl Iterator<Item = (f64, f64)>, grow: f64) -> Option<[f64; 4]> {
    let b = pts.fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |b, p| [b[0].min(p.0), b[1].min(p.1), b[2].max(p.0), b[3].max(p.1)]);
    let b = [b[0] - grow, b[1] - grow, b[2] + grow, b[3] + grow];
    (b[0] <= b[2] && b[1] <= b[3] && b.iter().all(|v| v.is_finite())).then_some(b)
}

/// What the areas of `s` add to a render's cache key: everything about them, the pictures by their digest.
pub(crate) fn key(s: &DevelopSettings) -> u64 {
    let of = |d: &Deblur| {
        let fill = d.fill.as_ref().map(|f| (f.digest(), f.w, f.h, f.rect.map(f64::to_bits), f.scale.to_bits()));
        // (the whole photo's is on the source picture already)
        (format!("{:?}", Deblur { fill: None, detail: None, ..d.clone() }), fill, d.detail.as_ref().map(|d| d.digest()))
    };
    let lift = if s.deblur.is_empty() { 0.0 } else { s.hdr.expand_amount() };
    crate::hash_of((s.deblur.iter().map(of).collect::<Vec<_>>(), lift.to_bits()))
}

/// Draw the areas of `p`'s settings on `img` (drawn in `p`'s frame, at the retouching stage), in the list's order. One without
/// a readable picture draws nothing.
pub(crate) fn apply(img: &mut Rgb32f, info: &SourceInfo, p: &Plan<'_>, colorize: Option<&colorize::Setup>) {
    for d in p.settings.deblur.iter().take(MAX_DEBLUR) {
        // (`None`: nothing of it is in the picture)
        let _ = draw(img, info, p, colorize, d);
    }
}

fn draw(img: &mut Rgb32f, info: &SourceInfo, p: &Plan<'_>, colorize: Option<&colorize::Setup>, d: &Deblur) -> Option<()> {
    let fill = d.fill.as_ref()?;
    let r = fill.bounds()?;
    let opacity = (d.opacity / 100.0).clamp(0.0, 1.0) as f32;
    if opacity.is_nan() || opacity <= 0.0 {
        return None;
    }
    let (w, h) = (img.width, img.height);
    let (to_norm, to_out) = (p.frame.out_to_norm(w, h), p.frame.norm_to_out(w, h));
    let area = Area::new(d, &to_out, p.px_per_long)?;
    let (inner, outer) = (area.inner(), area.outer(d.feather));
    // the pixels both the area and its picture reach
    let corners = [(r[0], r[1]), (r[2], r[1]), (r[0], r[3]), (r[2], r[3])].map(|(x, y)| to_out.apply(Point::new(x, y)));
    let (a, b) = (area.span(outer)?, span(corners.iter().map(|q| (q.x, q.y)), 0.0)?);
    let lo = |a: f64, b: f64, n: usize| a.max(b).floor().clamp(0.0, n as f64) as usize;
    let hi = |a: f64, b: f64, n: usize| a.min(b).ceil().clamp(0.0, n as f64) as usize;
    let (x0, y0, x1, y1) = (lo(a[0], b[0], w), lo(a[1], b[1], h), hi(a[2], b[2], w), hi(a[3], b[3], h));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (bw, bh) = (x1 - x0, y1 - y0);
    // the picture over that box, in the light the photo has here
    let mut made = Rgb32f { width: fill.w as usize, height: fill.h as usize, data: fill.pixels()? };
    if let Some(look) = crate::camera_look_of(info, &p.settings) {
        look.look().apply_image(&mut made);
    }
    // (an HDR render of a photo without HDR data starts from its highlights lifted by SDR to HDR, `DecodedSource::hdr_input` in the
    // engine; an SDR render's settings have HDR off)
    let hdr = &p.settings.hdr;
    if hdr.expand_amount() > 0.0 && !info.raw && info.hdr_gain.is_none() {
        let y = lightcraft_color::LUMA_2020;
        for c in &mut made.data {
            let g = hdr.expand_gain(y[0] * c[0] + y[1] * c[1] + y[2] * c[2]);
            *c = c.map(|v| v * g);
        }
    }
    let made = shrunk(made, &r, &to_norm);
    let (kx, ky) = (made.width as f64 / (r[2] - r[0]), made.height as f64 / (r[3] - r[1]));
    let place = |x: usize, y: usize| to_norm.apply(Point::new((x0 + x) as f64 + 0.5, (y0 + y) as f64 + 0.5));
    let mut patch = Rgb32f::new(bw, bh);
    par_rows(&mut patch.data, bw, |y, row| {
        for (x, c) in row.iter_mut().enumerate() {
            let n = place(x, y);
            *c = made.sample_bilinear(((n.x - r[0]) * kx) as f32, ((n.y - r[1]) * ky) as f32);
        }
    });
    let part = p.part(p.frame.window_at(w, h, [x0, y0, x1, y1].map(|v| v as f64)), bw, bh, [0, 0]);
    crate::before_spots(&mut patch, info, &part, colorize);
    let shape = area.shape_distance((x0, y0), bw, bh, &to_norm, outer);
    // (a plan that keeps signed samples keeps the noise below black at the area's edge too)
    let least = if p.signed_nr { f32::MIN } else { 0.0 };
    par_rows(img.data.get_mut(y0 * w..y1 * w)?, w, |y, row| {
        for (x, t) in row.iter_mut().skip(x0).take(bw).enumerate() {
            let n = place(x, y);
            if n.x < r[0] || n.y < r[1] || n.x > r[2] || n.y > r[3] {
                continue;
            }
            let far = match &shape {
                Some(s) => s.get(y * bw + x).copied().unwrap_or(f32::MAX),
                None => dist_to_path(&area.pts, ((x0 + x) as f32 + 0.5, (y0 + y) as f32 + 0.5)),
            };
            let a = (1.0 - smooth(inner, outer, far)) * opacity;
            if a > 0.0 {
                let v = patch.get(x, y);
                *t = std::array::from_fn(|c| (t[c] + (v[c] - t[c]) * a).max(least));
            }
        }
    });
    Some(())
}

/// The picture `made` over `r` as the photo itself is shrunk for a smaller output ([`crate::geometry::Frame::sample`]): filtered
/// down first when an output pixel covers more than 1.25 of its own.
fn shrunk(made: Rgb32f, r: &[f64; 4], to_norm: &Affine) -> Rgb32f {
    let (fw, fh) = (made.width as f64, made.height as f64);
    let (a, b) = (to_norm.apply(Point::new(0.0, 0.0)), to_norm.apply(Point::new(1.0, 0.0)));
    let k = ((b.x - a.x) * fw / (r[2] - r[0])).hypot((b.y - a.y) * fh / (r[3] - r[1]));
    if k.is_nan() || k <= 1.25 {
        return made;
    }
    let side = |n: f64| ((n / k).round() as usize).max(1);
    resize(&made, side(fw), side(fh), Filter::Mitchell)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spots::tests::{camera_info, with_light_edits, with_profile};
    use crate::{PixelWindow, RenderRequest};
    use lightcraft_develop::SegMask;
    use lightcraft_geom::{Orientation, Rect};

    /// A photo with detail at every scale and no two places alike.
    fn photo(w: usize, h: usize) -> Rgb32f {
        Rgb32f::from_fn(w, h, |x, y| {
            let (x, y) = (x as f32, y as f32);
            let v = 0.3 + 0.12 * (x / 23.0).sin() * (y / 17.0).cos() + 0.05 * (x * 0.9 + y * 0.4).sin();
            [v, 0.8 * v + 0.1 * x / w as f32, 0.6 * v + 0.1 * y / h as f32]
        })
    }

    fn dab(x: f64, y: f64, size: f64) -> Deblur {
        Deblur { points: vec![Point::new(x, y)], size, ..Default::default() }
    }

    type Answer = Result<Option<Vec<f32>>, String>;

    fn filled(img: &Rgb32f, info: &SourceInfo, s: &DevelopSettings, d: &Deblur, mut run: impl FnMut(Vec<f32>, usize, usize) -> Answer) -> Deblur {
        let fill = DeblurInput::new(img, info, s, d).unwrap().restore(&mut run).unwrap();
        assert!(fill.is_some());
        Deblur { fill, ..d.clone() }
    }

    fn with(s: &DevelopSettings, d: Deblur) -> DevelopSettings {
        DevelopSettings { deblur: vec![d], ..s.clone() }
    }

    /// `img` (a plain decode) at the retouching stage, as the engine hands it over: the look on the source first.
    fn drawn(img: &Rgb32f, info: &SourceInfo, s: &DevelopSettings, req: &RenderRequest) -> Rgb32f {
        let mut src = img.clone();
        if let Some(m) = crate::camera_look_of(info, s) {
            m.look().apply_image(&mut src);
        }
        let p = crate::plan(&src, info, s, req);
        let mut out = p.frame.sample(&src, p.w, p.h);
        crate::lin_cpu_around(&mut out, info, &p, Some((&src).into()), None);
        out
    }

    fn worst(a: &Rgb32f, b: &Rgb32f) -> f32 {
        assert_eq!((a.width, a.height), (b.width, b.height));
        a.data.iter().flatten().zip(b.data.iter().flatten()).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max)
    }

    #[test]
    fn a_model_that_changes_nothing_leaves_the_photo_as_it_was_whatever_the_edits() {
        let img = photo(700, 600);
        let info = camera_info();
        let mut s = DevelopSettings::default();
        let d = filled(&img, &info, &with_profile(with_light_edits(s.clone()), true, true), &dab(0.45, 0.5, 0.12), |t, _, _| Ok(Some(t)));
        let f = d.fill.as_ref().unwrap();
        // one to one: the rectangle holds as many of the original's pixels as the picture
        assert!((f64::from(f.w) - (f.rect[2] - f.rect[0]) * 700.0).abs() < 1e-6, "{} {:?}", f.w, f.rect);
        // (the photo rounded as the picture stores it: these edits enlarge that rounding a hundredfold above white, and a step
        // of the light left out would hide behind it)
        let mut seen = img.clone();
        let (x0, y0) = ((f.rect[0] * 700.0).round() as usize, (f.rect[1] * 600.0).round() as usize);
        for (i, made) in f.pixels().unwrap().into_iter().enumerate() {
            let (x, y) = (x0 + i % f.w as usize, y0 + i / f.w as usize);
            // (as far as the area is drawn, 84 px and 15 %: the picture is flat further out)
            if (x as f64 - 315.0).hypot(y as f64 - 300.0) < 100.0 {
                seen.data[y * 700 + x] = made;
            }
        }
        assert!(worst(&seen, &img) < 0.003, "the rounding: {}", worst(&seen, &img));
        for (camera, tone, edits) in [(false, false, false), (true, false, false), (false, true, true), (true, true, true)] {
            s = with_profile(if edits { with_light_edits(DevelopSettings::default()) } else { DevelopSettings::default() }, camera, tone);
            let req = RenderRequest::fit(700, 600);
            let (plain, with) = (drawn(&seen, &info, &s, &req), drawn(&seen, &info, &with(&s, d.clone()), &req));
            let off = worst(&plain, &with);
            assert!(off < 1e-3, "Camera Matching {camera}, local tone {tone}, edits {edits}: {off}");
        }
    }

    #[test]
    fn it_draws_what_the_model_made_and_only_there() {
        let img = photo(700, 600);
        let info = SourceInfo::default();
        let s = DevelopSettings::default();
        // (detail the photo doesn't have: a fine checkerboard)
        let run = |t: Vec<f32>, _: usize, _: usize| {
            Ok(Some(t.iter().enumerate().map(|(i, v)| v + if (i % TILE / 2 + i / TILE / 2).is_multiple_of(2) { 0.1 } else { -0.1 }).collect()))
        };
        let d = filled(&img, &info, &s, &dab(0.5, 0.5, 0.1), run);
        let req = RenderRequest::fit(700, 600);
        let (plain, out) = (drawn(&img, &info, &s, &req), drawn(&img, &info, &with(&s, d.clone()), &req));
        let moved = |x: usize, y: usize| (out.get(x, y)[0] - plain.get(x, y)[0]).abs();
        assert!((340..360).all(|x| moved(x, 300) > 0.02), "the middle");
        // the radius is 70 px and Feather 50 ends 15 % further out
        assert!((0..700usize).filter(|x| x.abs_diff(350) > 82).all(|x| moved(x, 300) == 0.0), "outside");
        let half = drawn(&img, &info, &with(&s, Deblur { opacity: 50.0, ..d.clone() }), &req);
        let (a, b, c) = (plain.get(350, 300)[0], half.get(350, 300)[0], out.get(350, 300)[0]);
        assert!((b - (a + c) / 2.0).abs() < 1e-5, "{a} {b} {c}");
        for d in [Deblur { opacity: 0.0, ..d.clone() }, Deblur { fill: None, ..d.clone() }, Deblur { opacity: f64::NAN, ..d }] {
            assert_eq!(drawn(&img, &info, &with(&s, d), &req).data, plain.data);
        }
    }

    #[test]
    fn a_models_own_brightness_in_each_tile_leaves_no_trace() {
        let img = photo(1500, 700);
        let info = SourceInfo::default();
        let s = DevelopSettings::default();
        let stroke = Deblur { points: vec![Point::new(0.22, 0.5), Point::new(0.78, 0.5)], size: 0.06, ..Default::default() };
        let mut tiles = 0;
        let shifted = filled(&img, &info, &s, &stroke, |t, k, n| {
            tiles = n;
            Ok(Some(t.iter().map(|v| v + [0.06, -0.05, 0.03][k % 3]).collect()))
        });
        assert!(tiles > 2, "several tiles");
        let same = filled(&img, &info, &s, &stroke, |t, _, _| Ok(Some(t)));
        let (a, b) = (shifted.fill.unwrap().pixels().unwrap(), same.fill.unwrap().pixels().unwrap());
        let off = a.iter().flatten().zip(b.iter().flatten()).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
        assert!(off < 0.01, "{off}");
    }

    #[test]
    fn a_clipped_highlight_stays_the_photos() {
        let mut img = photo(600, 600);
        for (x, y) in (290..310).flat_map(|x| (290..310).map(move |y| (x, y))) {
            img.set(x, y, [6.0, 5.5, 5.0]);
        }
        let (info, s) = (SourceInfo::default(), DevelopSettings::default());
        let d = filled(&img, &info, &s, &dab(0.5, 0.5, 0.1), |t, _, _| Ok(Some(t.iter().map(|v| v * 0.8).collect())));
        let out = drawn(&img, &info, &with(&s, d), &RenderRequest::fit(600, 600));
        let c = out.get(300, 300);
        assert!((c[0] - 6.0).abs() < 0.06 && (c[1] - 5.5).abs() < 0.06 && (c[2] - 5.0).abs() < 0.06, "{c:?}");
    }

    /// An HDR render of a JPEG starts from its highlights lifted by SDR to HDR: the area's go with them.
    #[test]
    fn an_hdr_render_lifts_the_areas_highlights_as_the_photos() {
        let img = photo(640, 560).map(|p| p.map(|v| (v * 1.7).min(0.85)));
        let info = SourceInfo::default();
        let mut s = DevelopSettings::default();
        s.hdr.enabled = true;
        s.hdr.expand = 100.0;
        let d = filled(&img, &info, &s, &dab(0.5, 0.5, 0.1), |t, _, _| Ok(Some(t)));
        let y = lightcraft_color::LUMA_2020;
        let lifted = img.map(|p| p.map(|v| v * s.hdr.expand_gain(y[0] * p[0] + y[1] * p[1] + y[2] * p[2])));
        assert!(worst(&lifted, &img) > 0.2, "the highlights rise");
        let req = RenderRequest { depth: crate::OutputDepth::F32Hdr, ..RenderRequest::fit(640, 560) };
        let off = worst(&drawn(&lifted, &info, &s, &req), &drawn(&lifted, &info, &with(&s, d), &req));
        assert!(off < 0.05, "{off}");
    }

    #[test]
    fn a_second_run_reads_the_photo_not_the_first_result() {
        let img = photo(640, 560);
        let (info, s) = (SourceInfo::default(), DevelopSettings::default());
        let run = |t: Vec<f32>, _: usize, _: usize| Ok(Some(t.iter().enumerate().map(|(i, v)| v + (i % 7) as f32 * 0.01).collect()));
        let first = filled(&img, &info, &s, &dab(0.5, 0.5, 0.1), run);
        let mut later = with(&s, first.clone());
        later.spots.push(lightcraft_develop::Spot { points: vec![Point::new(0.5, 0.5)], ..Default::default() });
        let second = filled(&img, &info, &with_light_edits(later), &Deblur { fill: None, ..first.clone() }, run);
        assert_eq!(first.fill, second.fill);
    }

    /// Structure of its own in the fill, coarse enough to be seen at half size.
    fn bands(t: Vec<f32>, _: usize, _: usize) -> Answer {
        Ok(Some(t.iter().enumerate().map(|(i, v)| v + 0.12 * ((i % TILE) as f32 / 3.0).sin()).collect()))
    }

    #[test]
    fn a_preview_and_the_full_size_agree() {
        let img = photo(1200, 900);
        let (info, s) = (SourceInfo::default(), DevelopSettings::default());
        let s = with(&s, filled(&img, &info, &s, &dab(0.5, 0.5, 0.1), bands));
        let full = drawn(&img, &info, &s, &RenderRequest::fit(1200, 900));
        let small = drawn(&img, &info, &s, &RenderRequest::fit(400, 300));
        let off = worst(&small, &resize(&full, 400, 300, Filter::Mitchell));
        assert!(off < 0.03, "{off}");
        // and larger than the photo: smooth, no holes
        let large = drawn(&img, &info, &s, &RenderRequest { exact_size: true, ..RenderRequest::fit(1800, 1350) });
        assert!(large.data.iter().flatten().all(|v| v.is_finite()));
    }

    #[test]
    fn a_window_shows_the_whole_renders_pixels() {
        let img = photo(900, 700);
        let (info, s) = (SourceInfo::default(), DevelopSettings::default());
        let mut s = with(&with_light_edits(s.clone()), filled(&img, &info, &s, &dab(0.5, 0.5, 0.15), bands));
        s.optics = Default::default();
        s.red_eye.clear();
        let req = RenderRequest::fit(900, 700);
        let full = drawn(&img, &info, &s, &req);
        let win = drawn(&img, &info, &s, &RenderRequest { window: Some(PixelWindow { x: 400, y: 300, w: 200, h: 150 }), ..req });
        let off = worst(&win, &Rgb32f::from_fn(200, 150, |x, y| full.get(400 + x, 300 + y)));
        assert!(off < 1e-3, "{off}");
    }

    #[test]
    fn it_moves_with_the_crop_flips_and_turns() {
        let img = photo(800, 600);
        let (info, s) = (SourceInfo::default(), DevelopSettings::default());
        let d = filled(&img, &info, &s, &dab(0.4, 0.6, 0.1), bands);
        let full = drawn(&img, &info, &with(&s, d.clone()), &RenderRequest::fit(800, 600));
        let mut cut = with(&s, d.clone());
        cut.crop.geometry.rect = Rect::new(0.25, 0.25, 0.75, 0.75);
        cut.crop.flip_h = true;
        let out = drawn(&img, &info, &cut, &RenderRequest::fit(400, 300));
        assert!(worst(&out, &Rgb32f::from_fn(400, 300, |x, y| full.get(599 - x, 150 + y))) < 1e-3);
        let mut turned = with(&s, d);
        turned.orientation = Orientation::Rotate90;
        crate::mask_space::turn_deblur(&mut turned.deblur[0], Orientation::Rotate90);
        let out = drawn(&img, &info, &turned, &RenderRequest::fit(600, 800));
        // clockwise: the output's (x, y) shows (y, 599 - x)
        assert!(worst(&out, &Rgb32f::from_fn(600, 800, |x, y| full.get(y, 599 - x))) < 0.01);
    }

    #[test]
    fn an_outline_is_not_widened_by_the_size() {
        let img = photo(640, 640);
        let (info, s) = (SourceInfo::default(), DevelopSettings::default());
        let square: Vec<f32> = (0..64 * 64).map(|i| if (24..40).contains(&(i % 64)) && (24..40).contains(&(i / 64)) { 8.0 } else { -8.0 }).collect();
        let d = Deblur { shape: Some(SegMask::from_logits(64, &square)), size: 0.05, feather: 0.0, ..dab(0.5, 0.5, 0.05) };
        let run = |t: Vec<f32>, _: usize, _: usize| Ok(Some(t.iter().enumerate().map(|(i, v)| if i % 2 == 0 { v + 0.1 } else { v - 0.1 }).collect()));
        let d = filled(&img, &info, &s, &d, run);
        let req = RenderRequest::fit(640, 640);
        let plain = drawn(&img, &info, &s, &req);
        let reached = |d: &Deblur| {
            let out = drawn(&img, &info, &with(&s, d.clone()), &req);
            (0..640).filter(|x| out.get(*x, 320) != plain.get(*x, 320)).count()
        };
        // the square is 160 px across; hard, then with Feather 100's 0.3 of a 32 px radius on both sides
        let (hard, soft) = (reached(&d), reached(&Deblur { feather: 100.0, ..d.clone() }));
        assert!((150..=170).contains(&hard), "{hard}");
        assert!((hard + 10..=hard + 22).contains(&soft), "{hard} {soft}");
    }

    #[test]
    fn areas_that_cannot_be_read_are_refused() {
        let img = Rgb32f::filled(4000, 300, [0.2, 0.2, 0.2]);
        let (info, s) = (SourceInfo::default(), DevelopSettings::default());
        let fail = |d: &Deblur| DeblurInput::new(&img, &info, &s, d).err().unwrap();
        let long = Deblur { points: vec![Point::new(0.1, 0.5), Point::new(0.9, 0.5)], size: 0.01, ..Default::default() };
        assert_eq!(fail(&long), TOO_LARGE);
        // (what was painted counts, not how far its feather reaches: 1000 px fits, 1040 does not)
        let wide = Rgb32f::filled(1600, 1600, [0.2, 0.2, 0.2]);
        assert!(DeblurInput::new(&wide, &info, &s, &dab(0.5, 0.5, 0.25)).is_ok());
        let two = |x: f64| Deblur { points: vec![Point::new(0.5 - x, 0.5), Point::new(0.5 + x, 0.5)], size: 0.05, ..Default::default() };
        assert!(DeblurInput::new(&wide, &info, &s, &two(420.0 / 1600.0)).is_ok());
        assert_eq!(DeblurInput::new(&wide, &info, &s, &two(440.0 / 1600.0)).err().unwrap(), TOO_LARGE);
        for d in [dab(5.0, 5.0, 0.01), dab(f64::NAN, 0.5, 0.01), Deblur { points: Vec::new(), ..Default::default() }] {
            assert!(fail(&d).contains("outside the photo"));
        }
        let small = Rgb32f::filled(90, 60, [0.2, 0.2, 0.2]);
        // a photo smaller than a tile, a wrong answer, and a stop
        let input = DeblurInput::new(&small, &info, &s, &dab(0.5, 0.5, f64::NAN)).unwrap();
        assert!(input.restore(&mut |t, _, n| Ok((n == 1).then_some(t))).unwrap().is_some());
        assert!(input.restore(&mut |_, _, _| Ok(Some(vec![0.0; 7]))).is_err());
        assert_eq!(input.restore(&mut |_, _, _| Ok(None)), Ok(None));
    }

    #[test]
    fn the_cache_key_follows_the_area_and_its_picture() {
        let img = photo(600, 520);
        let (info, s) = (SourceInfo::default(), DevelopSettings::default());
        let d = filled(&img, &info, &s, &dab(0.5, 0.5, 0.05), bands);
        let key = |s: &DevelopSettings| crate::plan(&img, &info, s, &RenderRequest::fit(300, 260)).lin_key;
        let other = filled(&img, &info, &s, &dab(0.5, 0.5, 0.05), |t, _, _| Ok(Some(t)));
        let keys = [key(&s), key(&with(&s, d.clone())), key(&with(&s, other)), key(&with(&s, Deblur { feather: 10.0, ..d.clone() }))];
        assert!((0..4).all(|i| (i + 1..4).all(|k| keys[i] != keys[k])));
        assert!(crate::lin_needs_cpu(&with(&s, d), &info));
    }

    #[test]
    fn tiles_cover_a_side_and_context_stays_on_the_photo() {
        assert_eq!((starts(300), starts(512), starts(513), starts(1000)), (vec![0], vec![0], vec![0, 1], vec![0, 448, 488]));
        assert_eq!(with_context(1000, 1100, 4000), (794, 1306));
        assert_eq!(with_context(0, 100, 4000), (0, 512));
        assert_eq!(with_context(3950, 4000, 4000), (3488, 4000));
        assert_eq!(with_context(10, 90, 100), (0, 100));
        assert_eq!(with_context(1000, 2000, 4000), (936, 2064));
        assert_eq!([0, 9, 10, 19, 20].map(|i| mirrored(i, 10)), [0, 9, 9, 0, 0]);
    }
}
