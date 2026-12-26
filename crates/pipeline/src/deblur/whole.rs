//! The whole photo restored ([`lightcraft_develop::DeblurDetail`]): what the network changed in it, kept as stops of
//! brightness for each pixel of the original.
//!
//! Making it: [`WholeInput::restore`] goes over the original in the same overlapping tiles as an area, a row of them at a
//! time, so that a phone never holds a second copy of the photo. Only the change of each pixel's luminance is kept: blur takes
//! light from edges, and giving it back in the pixel's own colour keeps the photo's colours and its full precision where
//! nothing changed.
//!
//! Drawing it ([`WholeGain`]): on the source picture, before the camera's look, the frame and every edit.

use lightcraft_color::LUMA_2020;
use lightcraft_develop::DeblurDetail;
use lightcraft_develop::deblur::{MARK_SIDE, MAX_DETAIL_PIXELS, MAX_DETAIL_SIDE, MAX_MARKS};
use lightcraft_raster::{PixelView, Rgb32f, SourcePixels, par_rows};

use super::{BRIGHT, GAMMA, TILE, mirrored, starts, tile_ramp, toned};
use crate::spots::smooth;

/// The most text a photo's changes take: the size of one area of [`super::MAX_AREA`] pixels, since it is written with every later
/// edit in the same way.
pub const MAX_TEXT: usize = 2_000_000;
/// The error for a photo larger than any picture of changes.
const TOO_LARGE: &str = "The photo is too large for Deblur";
/// Largest change that is kept, in stops.
const MAX_STOPS: f32 = 4.0;
/// Codes of a change while the photo is worked on, to the stop.
const FINE: f32 = 8191.0;
/// Added to both luminances before they are compared, as a fraction of the network's white: noise in black is no change.
const TOE: f32 = 1e-3;
/// JPEG qualities, the best that keeps to [`MAX_TEXT`] is taken.
const QUALITIES: [u8; 11] = [85, 80, 75, 70, 65, 60, 55, 50, 45, 40, 35];
/// The code of no change, and codes to the picture's `range`.
const NONE: f32 = 128.0;
const CODES: f32 = 127.0;
/// Source pixels of the original to one drawn from which the changes are left out: they average to nothing.
const TOO_SMALL: f64 = 8.0;

/// A photo's original for the network.
pub struct WholeInput {
    src: SourcePixels,
    /// The linear value the network sees as white ([`super::white_of`]).
    scale: f32,
}

impl WholeInput {
    /// `src`: the original at its own size, in its plain light.
    pub fn new(src: &SourcePixels) -> Result<WholeInput, String> {
        let (w, h) = (src.width() as u64, src.height() as u64);
        if w == 0 || h == 0 || w * h > MAX_DETAIL_PIXELS || w.max(h) > u64::from(MAX_DETAIL_SIDE) {
            return Err(TOO_LARGE.into());
        }
        let v = src.view();
        // (a million pixels spread over the photo say as much as all of them)
        let every = (v.len() / 1_000_000).max(1);
        let some = (0..v.len()).step_by(every).filter_map(|i| v.get(i % src.width(), i / src.width())).map(finite).collect::<Vec<_>>();
        let scale = super::white_of(&Rgb32f { width: some.len(), height: 1, data: some });
        Ok(WholeInput { src: src.clone(), scale })
    }

    /// Run the network over the photo; `run` as [`super::DeblurInput::restore`]'s.
    pub fn restore(&self, run: &mut dyn FnMut(Vec<f32>, usize, usize) -> Result<Option<Vec<f32>>, String>) -> Result<Option<DeblurDetail>, String> {
        let (w, h) = (self.src.width(), self.src.height());
        let (xs, ys) = (starts(w), starts(h));
        let ramp = tile_ramp();
        let count = xs.len() * ys.len();
        let mut stops = vec![0i16; w * h];
        // the rows a row of tiles covers: colours and the weight they were added with
        let mut sum = vec![[0f32; 4]; w * TILE];
        let mut k = 0;
        for (row, y0) in ys.iter().copied().enumerate() {
            let lin = self.src.view().region(0, y0, w, (y0 + TILE).min(h)).map(finite);
            let rows = lin.height;
            let mut seen = lin.clone();
            par_rows(&mut seen.data, w, |_, px| px.iter_mut().for_each(|p| *p = p.map(|v| self.encoded(v))));
            for x0 in xs.iter().copied() {
                let photo = Rgb32f::from_fn(TILE, TILE, |x, y| seen.get(mirrored(x0 + x, w), mirrored(y, rows)));
                let input: Vec<f32> = (0..3).flat_map(|c| photo.data.iter().map(move |p| p[c])).collect();
                let Some(answer) = run(input, k, count)? else { return Ok(None) };
                k += 1;
                let tile = toned(&answer, &photo).ok_or("Deblur's model gave a picture of another size")?;
                let cols = TILE.min(w - x0);
                for ((into, made), wy) in sum.chunks_mut(w).zip(tile.data.chunks(TILE)).zip(&ramp).take(rows) {
                    for ((s, p), wx) in into.iter_mut().skip(x0).zip(made).zip(&ramp).take(cols) {
                        let a = wx * wy;
                        *s = [s[0] + p[0] * a, s[1] + p[1] * a, s[2] + p[2] * a, s[3] + a];
                    }
                }
            }
            // the rows no later tile reaches
            let done = ys.get(row + 1).map_or(rows, |next| next - y0);
            if let Some(out) = stops.get_mut(y0 * w..(y0 + done) * w) {
                par_rows(out, w, |y, out| {
                    for (x, out) in out.iter_mut().enumerate() {
                        let made = sum.get(y * w + x).copied().unwrap_or_default();
                        *out = (self.change(lin.get(x, y), seen.get(x, y), made) * FINE) as i16;
                    }
                });
            }
            sum.copy_within(done * w.., 0);
            sum.iter_mut().rev().take(done * w).for_each(|s| *s = [0.0; 4]);
        }
        drop(sum);
        self.packed(&stops, MAX_TEXT).map(Some)
    }

    fn encoded(&self, v: f32) -> f32 {
        (v / self.scale).clamp(0.0, 1.0).powf(1.0 / GAMMA)
    }

    /// How many stops the network changed a pixel: `lin` in the photo's light, `seen` as the network got it, `made` its answers.
    fn change(&self, lin: [f32; 3], seen: [f32; 3], made: [f32; 4]) -> f32 {
        let keep = smooth(BRIGHT, 1.0, seen[0].max(seen[1]).max(seen[2]));
        if made[3] <= 0.0 || keep >= 1.0 {
            return 0.0;
        }
        let made: [f32; 3] = std::array::from_fn(|c| self.scale * (made[c] / made[3]).clamp(0.0, 1.0).powf(GAMMA));
        let toe = self.scale * TOE;
        let stops = ((luma(made) + toe) / (luma(lin) + toe)).log2() * (1.0 - keep);
        if stops.is_finite() { stops.clamp(-MAX_STOPS, MAX_STOPS) } else { 0.0 }
    }

    /// The changes as they are stored, in at most `text` characters.
    fn packed(&self, stops: &[i16], text: usize) -> Result<DeblurDetail, String> {
        let (w, h) = (self.src.width(), self.src.height());
        let range = range_of(stops);
        let (marks, squares) = marks(self.src.view(), self.scale);
        let mut made = None;
        // (a photo so large or so noisy that the lowest quality doesn't do is kept at half its size, then a quarter)
        for step in [1u32, 2, 4] {
            let shape = DeblurDetail { w: w as u32, h: h as u32, step, range, marks: marks.clone(), data: "".into(), grid: None };
            let (pw, ph) = shape.picture_size();
            if pw.max(ph) > usize::from(u16::MAX) {
                continue;
            }
            let codes = picture(&shape, stops, &squares);
            let image =
                lightcraft_codecs::EncodeImage { width: pw as u32, height: ph as u32, channels: 1, samples: lightcraft_codecs::Samples::U8(&codes) };
            let encode = |q: u8| {
                lightcraft_codecs::encode_jpeg(&image, q, lightcraft_codecs::ChromaSubsampling::S444, &Default::default()).map_err(|e| e.to_string())
            };
            // (the best that fits, by halves: each takes a second for a large photo on a phone)
            let (mut lo, mut hi) = (0, QUALITIES.len());
            while lo < hi {
                let mid = (lo + hi) / 2;
                let jpeg = encode(QUALITIES.get(mid).copied().unwrap_or(35))?;
                if jpeg.len().div_ceil(3) * 4 <= text {
                    (made, hi) = (Some(jpeg), mid);
                } else {
                    lo = mid + 1;
                }
            }
            if let Some(jpeg) = made.take() {
                return DeblurDetail::from_jpeg((w as u32, h as u32), step, range, marks, &jpeg).ok_or_else(|| "Deblur made no picture".into());
            }
        }
        Err(TOO_LARGE.into())
    }
}

fn finite(p: [f32; 3]) -> [f32; 3] {
    p.map(|v| if v.is_finite() { v.max(0.0) } else { 0.0 })
}

fn luma(p: [f32; 3]) -> f32 {
    LUMA_2020[0] * p[0] + LUMA_2020[1] * p[1] + LUMA_2020[2] * p[2]
}

/// The stops that all but one change in a thousand stay under: what the largest code stands for.
fn range_of(stops: &[i16]) -> f32 {
    let mut n = vec![0usize; 1025];
    for s in stops.iter().step_by((stops.len() / 4_000_000).max(1)) {
        if let Some(n) = n.get_mut(usize::from(s.unsigned_abs()) / 32) {
            *n += 1;
        }
    }
    let (all, mut above) = (n.iter().sum::<usize>(), 0);
    let top = n.iter().enumerate().rev().find(|(_, n)| {
        above += **n;
        above * 1000 > all
    });
    ((top.map_or(0, |(i, _)| i) + 1) as f32 * 32.0 / FINE).clamp(0.25, MAX_STOPS)
}

/// The picture `shape` describes: the changes, with the squares of the photo under them.
fn picture(shape: &DeblurDetail, stops: &[i16], squares: &[Vec<u8>]) -> Vec<u8> {
    let (w, h, step) = (shape.w as usize, shape.h as usize, shape.step as usize);
    let ((mw, mh), (pw, ph)) = (shape.map_size(), shape.picture_size());
    let mut out = vec![NONE as u8; pw * ph];
    let k = CODES / shape.range / FINE;
    par_rows(&mut out, pw, |y, row| {
        if y >= mh {
            return;
        }
        for (x, out) in row.iter_mut().enumerate().take(mw) {
            let (mut s, mut n) = (0f32, 0f32);
            for y in (y * step..((y + 1) * step).min(h)).map(|y| y * w) {
                for v in stops.get(y + x * step..y + ((x + 1) * step).min(w)).unwrap_or_default() {
                    (s, n) = (s + f32::from(*v), n + 1.0);
                }
            }
            *out = (NONE + k * s / n.max(1.0)).round().clamp(1.0, 255.0) as u8;
        }
    });
    for (i, square) in squares.iter().enumerate() {
        for (y, from) in square.chunks(MARK_SIDE).enumerate() {
            let at = (shape.marks_row() + y) * pw + i * MARK_SIDE;
            if let Some(to) = out.get_mut(at..at + from.len()) {
                to.copy_from_slice(from);
            }
        }
    }
    out
}

/// Pixels to a cell of the grid the marks are chosen on.
const CELL: usize = 4;

/// Up to [`MAX_MARKS`] places spread over the photo with detail in every direction, and the photo's luminance there, encoded and
/// spread over the codes.
fn marks(src: PixelView<'_>, scale: f32) -> (Vec<[u32; 2]>, Vec<Vec<u8>>) {
    let (w, h) = (src.width(), src.height());
    let light = |x: usize, y: usize| (luma(finite(src.get(x, y).unwrap_or_default())) / scale).powf(1.0 / GAMMA);
    // (never at the photo's rim, which another decoder may not have)
    let (across, down) = (w / MARK_SIDE, h / MARK_SIDE);
    if across < 3 || down < 3 {
        return Default::default();
    }
    let mut found = vec![(0f32, [0usize; 2]); (across - 2) * (down - 2)];
    let n = MARK_SIDE / CELL;
    par_rows(&mut found, across - 2, |by, row| {
        for (bx, found) in row.iter_mut().enumerate() {
            let at = [(bx + 1) * MARK_SIDE, (by + 1) * MARK_SIDE];
            let mut cells = vec![0f32; n * n];
            let mut bright = 0;
            for (i, c) in cells.iter_mut().enumerate() {
                let (x, y) = (at[0] + i % n * CELL, at[1] + i / n * CELL);
                for q in 0..CELL * CELL {
                    let v = light(x + q % CELL, y + q / CELL);
                    bright += usize::from(v > 0.98);
                    *c += v / (CELL * CELL) as f32;
                }
            }
            // the smaller eigenvalue of the slopes: a line's is 0, a corner's is not
            let (mut xx, mut xy, mut yy) = (0f32, 0f32, 0f32);
            for y in 0..n - 1 {
                for x in 0..n - 1 {
                    let c = |x: usize, y: usize| cells.get(y * n + x).copied().unwrap_or_default();
                    let (dx, dy) = (c(x + 1, y) - c(x, y), c(x, y + 1) - c(x, y));
                    (xx, xy, yy) = (xx + dx * dx, xy + dx * dy, yy + dy * dy);
                }
            }
            let least = (xx + yy) / 2.0 - (((xx - yy) / 2.0).powi(2) + xy * xy).sqrt();
            *found = (if bright > MARK_SIDE * MARK_SIDE / 20 || !least.is_finite() { 0.0 } else { least }, at);
        }
    });
    // the best of each ninth of the photo
    let mut best: Vec<(f32, [usize; 2])> = vec![Default::default(); MAX_MARKS];
    for f in found {
        let ninth = (f.1[1] * 3 / h).min(2) * 3 + (f.1[0] * 3 / w).min(2);
        if let Some(b) = best.get_mut(ninth).filter(|b| f.0 > b.0) {
            *b = f;
        }
    }
    // (a slope of one code in 255 a cell: less is noise)
    best.retain(|b| b.0 > (n * n) as f32 * (1.0f32 / 255.0).powi(2));
    best.into_iter()
        .map(|(_, [x0, y0])| {
            let px: Vec<f32> = (0..MARK_SIDE * MARK_SIDE).map(|i| light(x0 + i % MARK_SIDE, y0 + i / MARK_SIDE)).collect();
            let (lo, hi) = px.iter().fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(*v), hi.max(*v)));
            let square = px.iter().map(|v| ((v - lo) / (hi - lo).max(1e-6) * 255.0).round() as u8).collect();
            ([x0 as u32, y0 as u32], square)
        })
        .unzip()
}

/// What a [`DeblurDetail`] does to a picture of the photo.
pub struct WholeGain {
    codes: Vec<u8>,
    /// The codes' row length, and the size of the changes.
    row: usize,
    size: (usize, usize),
    /// Codes of the changes to a pixel of the picture, across and down.
    per: (f64, f64),
    /// Reads across a pixel.
    taps: usize,
    /// The gain of each code.
    gain: [f32; 256],
    stops: f32,
    opacity: f32,
}

impl WholeGain {
    /// `detail` at `opacity` (0..=1) for a `w × h` picture of the whole original. `None` when it can't be read, or when the
    /// picture is so small that nothing of it shows.
    pub fn new(detail: &DeblurDetail, opacity: f32, w: usize, h: usize) -> Option<WholeGain> {
        if !detail.is_readable() || w == 0 || h == 0 || opacity.is_nan() || opacity <= 0.0 {
            return None;
        }
        if (f64::from(detail.w) / w as f64).max(f64::from(detail.h) / h as f64) >= TOO_SMALL {
            return None;
        }
        let (row, rows) = detail.picture_size();
        let codes = lightcraft_codecs::decode_jpeg_grey(&detail.jpeg()?, u32::try_from(row).ok()?, u32::try_from(rows).ok()?).ok()?;
        let size = detail.map_size();
        // (by the original's size, not the changes': at a step their last column can stand for less than a step)
        let step = f64::from(detail.step);
        let per = (f64::from(detail.w) / step / w as f64, f64::from(detail.h) / step / h as f64);
        let taps = (per.0.max(per.1) - 0.01).ceil().clamp(1.0, 64.0) as usize;
        let (stops, opacity) = (detail.range / CODES, opacity.min(1.0));
        let gain = std::array::from_fn(|c| 1.0 + opacity * ((stops * (c as f32 - NONE)).exp2() - 1.0));
        Some(WholeGain { codes, row, size, per, taps, gain, stops, opacity })
    }

    /// Put it on `strip`, the picture's rows from `y0` on. Every channel of a pixel gets the same gain: its colour stays.
    pub fn apply(&self, strip: &mut Rgb32f, y0: usize) {
        let w = strip.width;
        par_rows(&mut strip.data, w, |y, row| {
            for (x, p) in row.iter_mut().enumerate() {
                let g = self.at(x, y0 + y);
                *p = p.map(|v| v * g);
            }
        });
    }

    fn at(&self, x: usize, y: usize) -> f32 {
        if self.per == (1.0, 1.0) {
            let code = self.codes.get(y * self.row + x).copied().unwrap_or(NONE as u8);
            return self.gain.get(usize::from(code)).copied().unwrap_or(1.0);
        }
        let mut sum = 0.0;
        for j in 0..self.taps {
            for i in 0..self.taps {
                let at = |v: usize, i: usize, per: f64| ((v as f64 + (i as f64 + 0.5) / self.taps as f64) * per) as f32;
                sum += (self.stops * (self.read(at(x, i, self.per.0), at(y, j, self.per.1)) - NONE)).exp2();
            }
        }
        1.0 + self.opacity * (sum / (self.taps * self.taps) as f32 - 1.0)
    }

    /// The code at a point of the changes, smooth between their centres.
    fn read(&self, x: f32, y: f32) -> f32 {
        let place = |v: f32, n: usize| {
            let q = v.clamp(0.0, n as f32) - 0.5;
            let i = q.floor().max(0.0);
            ((i as usize).min(n - 1), (i as usize + 1).min(n - 1), (q - i).max(0.0))
        };
        let ((x0, x1, tx), (y0, y1, ty)) = (place(x, self.size.0), place(y, self.size.1));
        let code = |x: usize, y: usize| self.codes.get(y * self.row + x).copied().map_or(NONE, f32::from);
        let mix = |a: f32, b: f32, t: f32| a + (b - a) * t;
        mix(mix(code(x0, y0), code(x1, y0), tx), mix(code(x0, y1), code(x1, y1), tx), ty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Answer = Result<Option<Vec<f32>>, String>;

    /// Sharp detail with corners all over, in linear light: blocks of many tones, in colour.
    fn sharp(w: usize, h: usize) -> Rgb32f {
        Rgb32f::from_fn(w, h, |x, y| {
            let n = ((x / 11) * 7919 + (y / 13) * 104_729 + (x / 11) * (y / 13) * 31) % 97;
            let v = 0.05 + 0.6 * n as f32 / 97.0;
            [v, v * (0.5 + 0.4 * x as f32 / w as f32), v * (0.9 - 0.5 * y as f32 / h as f32)]
        })
    }

    /// `img` blurred along a short slanted path, as by a shaken camera.
    fn shaken(img: &Rgb32f) -> Rgb32f {
        let (w, h) = (img.width as i64, img.height as i64);
        Rgb32f::from_fn(img.width, img.height, |x, y| {
            let mut s = [0f32; 3];
            for i in -3i64..=3 {
                let p = img.get((x as i64 + i).clamp(0, w - 1) as usize, (y as i64 + i / 2).clamp(0, h - 1) as usize);
                s = std::array::from_fn(|c| s[c] + p[c] / 7.0);
            }
            s
        })
    }

    fn restored(src: &Rgb32f, mut run: impl FnMut(Vec<f32>, usize, usize) -> Answer) -> DeblurDetail {
        WholeInput::new(&src.clone().into()).unwrap().restore(&mut run).unwrap().unwrap()
    }

    /// A network that knows the picture `is` that `src` was before it was blurred.
    fn knowing(src: &Rgb32f, is: &Rgb32f) -> impl FnMut(Vec<f32>, usize, usize) -> Answer {
        let input = WholeInput::new(&src.clone().into()).unwrap();
        let is = is.clone();
        let (xs, ys) = (starts(is.width), starts(is.height));
        move |_, k, _| {
            let (x0, y0) = (xs[k % xs.len()], ys[k / xs.len()]);
            let at = |x: usize, y: usize| is.get(mirrored(x0 + x, is.width), mirrored(y0 + y, is.height));
            Ok(Some((0..3).flat_map(|c| (0..TILE * TILE).map(move |i| (c, i))).map(|(c, i)| input.encoded(at(i % TILE, i / TILE)[c])).collect()))
        }
    }

    fn drawn(img: &Rgb32f, d: &DeblurDetail, opacity: f32) -> Rgb32f {
        let mut out = img.clone();
        WholeGain::new(d, opacity, img.width, img.height).unwrap().apply(&mut out, 0);
        out
    }

    /// How far the luminances are apart on average.
    fn off(a: &Rgb32f, b: &Rgb32f) -> f32 {
        assert_eq!((a.width, a.height), (b.width, b.height));
        a.data.iter().zip(&b.data).map(|(a, b)| (luma(*a) - luma(*b)).abs()).sum::<f32>() / a.data.len() as f32
    }

    #[test]
    fn what_a_network_restored_comes_back_out_of_the_blurred_photo_in_its_colours() {
        // (several rows of tiles, the last ones moved back to fit)
        let is = sharp(1300, 1100);
        let photo = shaken(&is);
        let d = restored(&photo, knowing(&photo, &is));
        assert_eq!((d.w, d.h, d.step), (1300, 1100, 1));
        let out = drawn(&photo, &d, 1.0);
        let (before, after) = (off(&photo, &is), off(&out, &is));
        // (what is left is the JPEG's, on edges as hard as these)
        assert!(after < before * 0.3, "{before} became {after}");
        // half of it is half way there
        let half = drawn(&photo, &d, 0.5);
        for ((p, h), o) in photo.data.iter().zip(&half.data).zip(&out.data).step_by(97) {
            assert!((h[1] - (p[1] + o[1]) / 2.0).abs() < 1e-5);
            // the pixel's own colour
            assert!((o[0] * p[1] - o[1] * p[0]).abs() < 1e-5 && (o[2] * p[1] - o[1] * p[2]).abs() < 1e-5);
        }
        // the same in half floats, a strip at a time
        let compact = SourcePixels::from(photo.clone()).compact();
        let again = WholeInput::new(&compact).unwrap().restore(&mut knowing(&photo, &is)).unwrap().unwrap();
        let mut strip = photo.view_rows(500, 700);
        WholeGain::new(&again, 1.0, 1300, 1100).unwrap().apply(&mut strip, 500);
        assert!(off(&strip, &out.view_rows(500, 700)) < 0.002);
    }

    trait Rows {
        fn view_rows(&self, y0: usize, y1: usize) -> Rgb32f;
    }

    impl Rows for Rgb32f {
        fn view_rows(&self, y0: usize, y1: usize) -> Rgb32f {
            PixelView::from(self).region(0, y0, self.width, y1)
        }
    }

    #[test]
    fn a_network_that_changes_nothing_or_only_a_tiles_brightness_leaves_the_photo() {
        // (one side smaller than a tile)
        for (w, h) in [(1200, 300), (400, 700)] {
            let photo = shaken(&sharp(w, h));
            let mut tiles = Vec::new();
            let d = restored(&photo, |t, k, n| {
                tiles.push((k, n));
                Ok(Some(t))
            });
            let n = starts(w).len() * starts(h).len();
            assert_eq!(tiles, (0..n).map(|k| (k, n)).collect::<Vec<_>>());
            assert_eq!(drawn(&photo, &d, 1.0).data, photo.data);
            let shifted = restored(&photo, |t, k, _| Ok(Some(t.iter().map(|v| v + [0.04, -0.03, 0.02][k % 3]).collect())));
            let off = off(&drawn(&photo, &shifted, 1.0), &photo);
            assert!(off < 0.004, "{off}");
        }
    }

    #[test]
    fn a_smaller_picture_gets_what_the_full_one_does_shrunk() {
        let is = sharp(1200, 900);
        let photo = shaken(&is);
        let d = restored(&photo, knowing(&photo, &is));
        let shrink = |img: &Rgb32f, k: usize| {
            Rgb32f::from_fn(img.width / k, img.height / k, |x, y| {
                let mut s = [0f32; 3];
                for i in 0..k * k {
                    let p = img.get(x * k + i % k, y * k + i / k);
                    s = std::array::from_fn(|c| s[c] + p[c] / (k * k) as f32);
                }
                s
            })
        };
        let full = drawn(&photo, &d, 1.0);
        for k in [2, 3] {
            let small = shrink(&photo, k);
            let (made, want) = (drawn(&small, &d, 1.0), shrink(&full, k));
            let (before, after) = (off(&small, &want), off(&made, &want));
            assert!(after < before * 0.35, "1:{k}: {before} became {after}");
        }
        assert!(WholeGain::new(&d, 1.0, 160, 120).is_some() && WholeGain::new(&d, 1.0, 150, 112).is_none(), "a thumbnail shows none of it");
    }

    #[test]
    fn a_clipped_highlight_and_black_stay_the_photos() {
        let mut photo = sharp(700, 600);
        for (x, y) in (290..330).flat_map(|x| (290..330).map(move |y| (x, y))) {
            photo.set(x, y, [6.0, 5.5, 5.0]);
            photo.set(x + 100, y, [f32::NAN, -1.0, 0.0]);
        }
        let d = restored(&photo, |t, _, _| Ok(Some(t.iter().enumerate().map(|(i, v)| v * if i % 2 == 0 { 0.9 } else { 1.05 }).collect())));
        let out = drawn(&photo, &d, 1.0);
        assert!((out.get(310, 310)[0] - 6.0).abs() < 0.1, "{:?}", out.get(310, 310));
        assert_eq!(out.get(410, 310)[2], 0.0);
        // (the network's answer damaged, or of another size)
        let input = WholeInput::new(&photo.clone().into()).unwrap();
        assert!(input.restore(&mut |_, _, _| Ok(Some(vec![0.0; 5]))).is_err());
        assert!(input.restore(&mut |t, _, _| Ok(Some(vec![f32::NAN; t.len()]))).is_ok());
        assert!(input.restore(&mut |t, k, _| Ok((k == 0).then_some(t))).unwrap().is_none(), "stopped");
        assert!(WholeInput::new(&Rgb32f::new(0, 0).into()).is_err());
    }

    #[test]
    fn its_text_keeps_to_the_limit_whatever_the_photo_holds() {
        let photo = sharp(1024, 768);
        let input = WholeInput::new(&photo.clone().into()).unwrap();
        // (noise: the worst there is to pack)
        let mut seed = 1u32;
        let noise: Vec<i16> = (0..1024 * 768)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 16) as i16 / 4
            })
            .collect();
        let mut sizes = Vec::new();
        for limit in [4_000_000, 700_000, 200_000, 100_000] {
            let d = input.packed(&noise, limit).unwrap();
            assert!(d.data.len() <= limit, "{} of {limit}", d.data.len());
            sizes.push((d.step, d.data.len()));
            assert!(WholeGain::new(&d, 1.0, 1024, 768).is_some(), "it reads at step {}", d.step);
        }
        assert!(sizes[0].0 == 1 && sizes[3].0 > 1 && sizes.is_sorted_by(|a, b| a.0 <= b.0 && a.1 >= b.1), "{sizes:?}");
        assert!(input.packed(&noise, 100).is_err());
        assert!((range_of(&[0; 100]), range_of(&[i16::MIN; 100])) == (0.25, MAX_STOPS));
    }

    /// At half size each code stands for two pixels of the original from its left edge on, also when its width is odd.
    #[test]
    fn changes_kept_at_half_size_lie_where_they_were_made() {
        let (w, h) = (1025, 65);
        let photo = Rgb32f::from_fn(w, h, |_, _| [0.2; 3]);
        let input = WholeInput::new(&photo.clone().into()).unwrap();
        // (a line of 4 pixels near the right edge)
        let stops: Vec<i16> = (0..w * h).map(|i| if (1000..1004).contains(&(i % w)) { FINE as i16 } else { 0 }).collect();
        let text = input.packed(&stops, MAX_TEXT).unwrap().data.len();
        let d = (100..text).step_by(20).filter_map(|limit| input.packed(&stops, limit).ok()).find(|d| d.step == 2).unwrap();
        let out = drawn(&photo, &d, 1.0);
        let (mut sum, mut at) = (0.0, 0.0);
        for x in 960..w {
            let more = f64::from(out.get(x, 32)[1] - 0.2).max(0.0);
            (sum, at) = (sum + more, at + more * (x as f64 + 0.5));
        }
        assert!((at / sum - 1002.0).abs() < 0.15, "{}", at / sum);
    }

    #[test]
    fn the_marks_are_spread_over_the_photo_and_hold_what_is_there() {
        let photo = sharp(1500, 1000);
        let d = restored(&photo, |t, _, _| Ok(Some(t)));
        assert_eq!(d.marks.len(), MAX_MARKS);
        let (row, rows) = d.picture_size();
        let codes = lightcraft_codecs::decode_jpeg_grey(&d.jpeg().unwrap(), row as u32, rows as u32).unwrap();
        for (i, m) in d.marks.iter().enumerate() {
            let (x0, y0) = (m[0] as usize, m[1] as usize);
            assert!(x0 >= 64 && y0 >= 64 && x0 + 128 <= 1500 && y0 + 128 <= 1000);
            assert_eq!((x0 * 3 / 1500, y0 * 3 / 1000), (i % 3, i / 3));
            // the square correlates with the photo at its place, and not a pixel beside it as well
            let like = |dx: usize| {
                let (mut n, mut a, mut b, mut aa, mut bb, mut ab) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
                for (x, y) in (0..MARK_SIDE).flat_map(|y| (0..MARK_SIDE).map(move |x| (x, y))) {
                    let p = f64::from(luma(photo.get(x0 + x + dx, y0 + y))).powf(1.0 / 2.2);
                    let q = f64::from(codes[(d.marks_row() + y) * row + i * MARK_SIDE + x]);
                    (n, a, b, aa, bb, ab) = (n + 1.0, a + p, b + q, aa + p * p, bb + q * q, ab + p * q);
                }
                (ab - a * b / n) / ((aa - a * a / n) * (bb - b * b / n)).sqrt()
            };
            assert!(like(0) > 0.99 && like(1) < like(0) - 0.01, "{} {}", like(0), like(1));
        }
        // nothing to find on a wall
        assert!(restored(&photo.map(|_| [0.4; 3]), |t, _, _| Ok(Some(t))).marks.is_empty());
    }

    #[test]
    fn damaged_changes_draw_nothing() {
        let photo = sharp(600, 500);
        let good = restored(&photo, |t, _, _| Ok(Some(t)));
        let text = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut b = good.jpeg().unwrap();
            f(&mut b);
            DeblurDetail::from_jpeg((good.w, good.h), 1, good.range, good.marks.clone(), &b).unwrap()
        };
        let bad = [
            text(&|b| b.truncate(b.len() / 2)),
            text(&|b| b.clear()),
            DeblurDetail { data: "%%%".into(), ..good.clone() },
            DeblurDetail { w: 601, ..good.clone() },
            DeblurDetail { h: 65_000, ..good.clone() },
            DeblurDetail { marks: Vec::new(), ..good.clone() },
        ];
        for d in bad {
            assert!(WholeGain::new(&d, 1.0, 600, 500).is_none());
        }
        assert!(WholeGain::new(&good, f32::NAN, 600, 500).is_none() && WholeGain::new(&good, 1.0, 0, 0).is_none());
    }
}
