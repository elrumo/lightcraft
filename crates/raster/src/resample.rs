//! Separable resampling with precomputed filter weights.

use crate::{Image, PixelView, Rgb32f, par_rows};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Box,
    Bilinear,
    Mitchell,
    Lanczos3,
}

impl Filter {
    fn support(self) -> f32 {
        match self {
            Filter::Box => 0.5,
            Filter::Bilinear => 1.0,
            Filter::Mitchell => 2.0,
            Filter::Lanczos3 => 3.0,
        }
    }
    /// The filter's weight at distance `x` (pixels of the source).
    pub(crate) fn eval(self, x: f32) -> f32 {
        let x = x.abs();
        match self {
            Filter::Box => {
                if x <= 0.5 {
                    1.0
                } else {
                    0.0
                }
            }
            Filter::Bilinear => (1.0 - x).max(0.0),
            Filter::Mitchell => {
                let (b, c) = (1.0 / 3.0, 1.0 / 3.0);
                if x < 1.0 {
                    ((12.0 - 9.0 * b - 6.0 * c) * x * x * x + (-18.0 + 12.0 * b + 6.0 * c) * x * x + (6.0 - 2.0 * b)) / 6.0
                } else if x < 2.0 {
                    ((-b - 6.0 * c) * x * x * x + (6.0 * b + 30.0 * c) * x * x + (-12.0 * b - 48.0 * c) * x + (8.0 * b + 24.0 * c)) / 6.0
                } else {
                    0.0
                }
            }
            Filter::Lanczos3 => {
                if x == 1.0 || x == 2.0 {
                    0.0
                } else if x < 1e-6 {
                    1.0
                } else if x < 3.0 {
                    let px = std::f32::consts::PI * x;
                    3.0 * px.sin() * (px / 3.0).sin() / (px * px)
                } else {
                    0.0
                }
            }
        }
    }
}

/// Contributions for each output coordinate: (first source index, weights) — the exact taps
/// [`resize`] uses (GPU kernels upload these tables).
pub fn weights(src: usize, dst: usize, filter: Filter) -> Vec<(usize, Vec<f32>)> {
    let scale = src as f32 / dst as f32;
    let fscale = scale.max(1.0);
    let support = filter.support() * fscale;
    (0..dst)
        .map(|i| {
            let center = (i as f32 + 0.5) * scale;
            let lo = ((center - support).floor() as isize).max(0) as usize;
            let hi = ((center + support).ceil() as usize).min(src);
            let mut w: Vec<f32> = (lo..hi).map(|j| filter.eval((j as f32 + 0.5 - center) / fscale)).collect();
            let sum: f32 = w.iter().sum();
            if sum.abs() > 1e-8 {
                w.iter_mut().for_each(|v| *v /= sum);
            } else if !w.is_empty() {
                let n = w.len() as f32;
                w.iter_mut().for_each(|v| *v = 1.0 / n);
            }
            (lo, w)
        })
        .collect()
}

/// Pixel types that can be resampled (linear combination).
pub trait Pixel: Copy + Default + Send + Sync {
    fn zero() -> Self;
    fn madd(self, o: Self, w: f32) -> Self;
}

impl Pixel for f32 {
    fn zero() -> Self {
        0.0
    }
    #[inline]
    fn madd(self, o: Self, w: f32) -> Self {
        self + o * w
    }
}

impl Pixel for [f32; 3] {
    fn zero() -> Self {
        [0.0; 3]
    }
    #[inline]
    fn madd(self, o: Self, w: f32) -> Self {
        [self[0] + o[0] * w, self[1] + o[1] * w, self[2] + o[2] * w]
    }
}

impl Pixel for [f32; 4] {
    fn zero() -> Self {
        [0.0; 4]
    }
    #[inline]
    fn madd(self, o: Self, w: f32) -> Self {
        [self[0] + o[0] * w, self[1] + o[1] * w, self[2] + o[2] * w, self[3] + o[3] * w]
    }
}

/// Resize to `w × h` (separable; horizontal pass then vertical pass, or the other way round when
/// that intermediate would be far larger: widening a tall, narrow strip kept every source row at
/// the new width, gigabytes from a small source).
pub fn resize<T: Pixel>(img: &Image<T>, w: usize, h: usize, filter: Filter) -> Image<T> {
    let (w, h) = (w.max(1), h.max(1));
    if img.width == w && img.height == h {
        return img.clone();
    }
    if columns_first(img.width, img.height, w, h) {
        // the columns first (taps that keep each column as it is across), then the rows
        let tall = resize_with(img, 0..img.height, &identity_taps(img.width), &weights(img.height, h, filter));
        return resize_with(&tall, 0..tall.height, &weights(img.width, w, filter), &identity_taps(h));
    }
    resize_with(img, 0..img.height, &weights(img.width, w, filter), &weights(img.height, h, filter))
}

/// Whether resizing `sw × sh` to `w × h` resamples the columns first: when the horizontal pass's intermediate (`w`
/// wide, every source row) would be far larger than the vertical pass's (`h` tall, every source column).
fn columns_first(sw: usize, sh: usize, w: usize, h: usize) -> bool {
    w.saturating_mul(sh) > sw.saturating_mul(h).saturating_mul(4)
}

/// Taps that copy each of `n` columns (or rows) as they are.
fn identity_taps(n: usize) -> Vec<(usize, Vec<f32>)> {
    (0..n).map(|i| (i, vec![1.0])).collect()
}

/// Like the horizontal-first path of [`resize`], but ask for each source row as it is needed: a decoder can
/// linearize a row at a time instead of allocating the full floating-point image just to make a small preview.
pub fn downsample_rows<T: Pixel>(
    source: (usize, usize),
    target: (usize, usize),
    filter: Filter,
    fill: impl Fn(usize, &mut [T]) + Sync + Send,
) -> Image<T> {
    let (width, height) = source;
    if width == 0 || height == 0 {
        return Image::new(0, 0);
    }
    let w = target.0.clamp(1, width);
    let h = target.1.clamp(1, height);
    let wx = weights(width, w, filter);
    let mut tmp = Image::<T>::new(w, height);
    // Amortize the scratch allocation across a few rows per worker.
    const ROWS: usize = 16;
    par_rows(&mut tmp.data, w.saturating_mul(ROWS), |batch, rows| {
        let mut src = vec![T::zero(); width];
        for (i, row) in rows.chunks_mut(w).enumerate() {
            fill(batch * ROWS + i, &mut src);
            horizontal(&src, &wx, row);
        }
    });
    vertical(&tmp, &weights(height, h, filter))
}

/// [`resize`] with the taps given, reading the image's `rows` only: one output column per entry of `wx` and one
/// row per entry of `wy`, each a first source index (a column of the image; a row counted from `rows.start`) and
/// its weights. A part of a larger resize is that resize's taps for the part. Taps past the image read nothing.
pub fn resize_with<T: Pixel>(img: &Image<T>, rows: std::ops::Range<usize>, wx: &[(usize, Vec<f32>)], wy: &[(usize, Vec<f32>)]) -> Image<T> {
    let w = wx.len().max(1);
    let rows = rows.start.min(img.height)..rows.end.min(img.height);
    let mut tmp = Image::<T>::new(w, rows.len());
    par_rows(&mut tmp.data, w, |y, row| {
        let at = (rows.start + y) * img.width;
        horizontal(img.data.get(at..at + img.width).unwrap_or_default(), wx, row);
    });
    vertical(&tmp, wy)
}

/// [`resize_with`] of a picture held in floats or half floats: a row of half floats is widened as it is read, so
/// the floats it gives are those [`resize_with`] gives for the picture widened whole.
pub fn resize_view_with(img: PixelView<'_>, rows: std::ops::Range<usize>, wx: &[(usize, Vec<f32>)], wy: &[(usize, Vec<f32>)]) -> Rgb32f {
    let half = match img {
        PixelView::F32(i) => return resize_with(i, rows, wx, wy),
        PixelView::F16(h) => h,
    };
    let w = wx.len().max(1);
    let rows = rows.start.min(half.height)..rows.end.min(half.height);
    // (the columns the taps read: a window's taps reach a part of each row)
    let x0 = wx.iter().map(|t| t.0).min().unwrap_or(0).min(half.width);
    let x1 = wx.iter().map(|t| t.0.saturating_add(t.1.len())).max().unwrap_or(0).clamp(x0, half.width);
    let shifted: Vec<(usize, Vec<f32>)> = wx.iter().map(|(lo, ws)| (lo.saturating_sub(x0), ws.clone())).collect();
    let mut tmp = Rgb32f::new(w, rows.len());
    par_rows(&mut tmp.data, w, |y, row| {
        let at = (rows.start + y) * half.width;
        let mut wide = vec![[0f32; 3]; x1 - x0];
        crate::compact::widen_into(half.data.get(at + x0..at + x1).unwrap_or_default(), &mut wide);
        horizontal(&wide, &shifted, row);
    });
    vertical(&tmp, wy)
}

/// [`resize`] of a picture held in floats or half floats ([`resize_view_with`]).
pub fn resize_view(img: PixelView<'_>, w: usize, h: usize, filter: Filter) -> Rgb32f {
    let (w, h) = (w.max(1), h.max(1));
    if img.width() == w && img.height() == h {
        return img.to_f32().into_owned();
    }
    if columns_first(img.width(), img.height(), w, h) {
        return resize(&*img.to_f32(), w, h, filter);
    }
    resize_view_with(img, 0..img.height(), &weights(img.width(), w, filter), &weights(img.height(), h, filter))
}

/// One row of a separable resize: each output column the weighted sum of `src` from its first tap on.
#[inline]
fn horizontal<T: Pixel>(src: &[T], wx: &[(usize, Vec<f32>)], row: &mut [T]) {
    for ((lo, ws), o) in wx.iter().zip(row.iter_mut()) {
        let mut acc = T::zero();
        for (s, wt) in src.get(*lo..).unwrap_or_default().iter().zip(ws) {
            acc = acc.madd(*s, *wt);
        }
        *o = acc;
    }
}

/// The vertical pass of a separable resize over the horizontal pass's rows.
fn vertical<T: Pixel>(tmp: &Image<T>, wy: &[(usize, Vec<f32>)]) -> Image<T> {
    let (w, h) = (tmp.width.max(1), wy.len().max(1));
    let mut out = Image::<T>::new(w, h);
    par_rows(&mut out.data, w, |y, row| {
        let Some((lo, ws)) = wy.get(y) else { return };
        row.fill(T::zero());
        for (k, wt) in ws.iter().enumerate() {
            let Some(src) = tmp.data.get((lo + k) * w..(lo + k + 1) * w) else { break };
            for (o, s) in row.iter_mut().zip(src) {
                *o = o.madd(*s, *wt);
            }
        }
    });
    out
}

/// Fit within `max_w × max_h` preserving aspect (never upscales).
pub fn fit<T: Pixel>(img: &Image<T>, max_w: usize, max_h: usize, filter: Filter) -> Image<T> {
    let (w, h) = fit_size(img.width, img.height, max_w, max_h);
    resize(img, w, h, filter)
}

/// Dimensions [`fit`] would produce, even when a decoder works at reduced
/// resolution and rounds partial blocks up.
pub fn fit_size(width: usize, height: usize, max_w: usize, max_h: usize) -> (usize, usize) {
    let s = (max_w as f64 / width as f64).min(max_h as f64 / height as f64).min(1.0);
    let w = ((width as f64 * s).round() as usize).max(1);
    let h = ((height as f64 * s).round() as usize).max(1);
    (w, h)
}

/// 2× box downsample (pyramid level).
pub fn half<T: Pixel>(img: &Image<T>) -> Image<T> {
    let w = img.width.div_ceil(2).max(1);
    let h = img.height.div_ceil(2).max(1);
    let mut out = Image::<T>::new(w, h);
    par_rows(&mut out.data, w, |y, row| {
        for (x, o) in row.iter_mut().enumerate() {
            let (sx, sy) = (2 * x as isize, 2 * y as isize);
            *o = T::zero()
                .madd(img.get_clamped(sx, sy), 0.25)
                .madd(img.get_clamped(sx + 1, sy), 0.25)
                .madd(img.get_clamped(sx, sy + 1), 0.25)
                .madd(img.get_clamped(sx + 1, sy + 1), 0.25);
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widening_a_tall_strip_resamples_its_columns_first() {
        // 1 × 400 000 to 4000 × 8: horizontal-first kept 400 000 rows of 4000 (25 GB of RGBA f32)
        let mut strip = Image::<[f32; 4]>::new(1, 400_000);
        strip.data.iter_mut().for_each(|p| *p = [0.25, 0.5, 0.75, 1.0]);
        let out = resize(&strip, 4000, 8, Filter::Mitchell);
        assert_eq!((out.width, out.height), (4000, 8));
        assert!(out.data.iter().all(|p| (p[1] - 0.5).abs() < 1e-3), "a flat strip stays flat");
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct OffsetPixel(f32);

    impl Default for OffsetPixel {
        fn default() -> Self {
            Self(1.0)
        }
    }

    impl Pixel for OffsetPixel {
        fn zero() -> Self {
            Self(0.0)
        }
        fn madd(self, o: Self, w: f32) -> Self {
            Self(self.0 + o.0 * w)
        }
    }

    #[test]
    fn vertical_accumulator_uses_pixel_zero_not_default() {
        let img = Image { width: 1, height: 2, data: vec![OffsetPixel(3.0), OffsetPixel(7.0)] };
        let out = vertical(&img, &weights(2, 1, Filter::Box));
        assert_eq!(out.data, vec![OffsetPixel(5.0)]);
    }

    #[test]
    fn lanczos_is_zero_at_integer_distances_one_and_two() {
        assert_eq!(Filter::Lanczos3.eval(1.0), 0.0);
        assert_eq!(Filter::Lanczos3.eval(2.0), 0.0);
        let weights = weights(5, 5, Filter::Lanczos3);
        assert!(weights.iter().all(|(_, ws)| ws.iter().filter(|w| **w != 0.0).count() == 1));
    }

    #[test]
    fn constant_image_stays_constant() {
        let img = Image::<f32>::filled(37, 21, 0.42);
        for f in [Filter::Box, Filter::Bilinear, Filter::Mitchell, Filter::Lanczos3] {
            for (w, h) in [(10, 7), (80, 40), (37, 21), (1, 1)] {
                let r = resize(&img, w, h, f);
                assert!(r.data.iter().all(|v| (v - 0.42).abs() < 1e-5), "{f:?} {w}x{h}");
            }
        }
    }

    #[test]
    fn downscale_preserves_mean() {
        let img = Image::<f32>::from_fn(64, 64, |x, y| ((x * 7 + y * 3) % 11) as f32 / 10.0);
        let mean = img.data.iter().sum::<f32>() / img.len() as f32;
        let r = resize(&img, 16, 16, Filter::Lanczos3);
        let m2 = r.data.iter().sum::<f32>() / r.len() as f32;
        assert!((mean - m2).abs() < 0.01);
        let hh = half(&img);
        assert_eq!((hh.width, hh.height), (32, 32));
        let m3 = hh.data.iter().sum::<f32>() / hh.len() as f32;
        assert!((mean - m3).abs() < 1e-5);
    }

    /// A picture in half floats resizes, whole or in part, to what its floats widened whole resize to.
    #[test]
    fn half_floats_resize_like_their_widened_floats() {
        let img = Image::from_fn(61, 47, |x, y| [((x * 7 + y * 3) % 13) as f32 / 5.0, (x as f32).sin(), y as f32 * 0.01]);
        let half = crate::Rgb16f::from_f32(&img);
        let wide = half.widen();
        for filter in [Filter::Mitchell, Filter::Lanczos3, Filter::Box] {
            assert_eq!(resize_view(PixelView::from(&half), 19, 23, filter).data, resize(&wide, 19, 23, filter).data, "{filter:?}");
            // a part: the taps of columns 4..11 and rows 6..15 of the whole resize, reading rows 9..40
            let (wx, wy) = (weights(61, 19, filter), weights(47, 23, filter));
            let (px, py) = (wx[4..11].to_vec(), wy[6..15].iter().map(|(lo, w)| (lo.saturating_sub(9), w.clone())).collect::<Vec<_>>());
            let a = resize_view_with(PixelView::from(&half), 9..40, &px, &py);
            assert_eq!(a.data, resize_with(&wide, 9..40, &px, &py).data, "{filter:?} part");
        }
        assert_eq!(resize_view(PixelView::from(&half), 61, 47, Filter::Mitchell).data, wide.data);
    }

    #[test]
    fn fit_keeps_aspect() {
        let img = Image::<f32>::new(4000, 3000);
        let r = fit(&img, 400, 400, Filter::Box);
        assert_eq!((r.width, r.height), (400, 300));
        let small = fit(&Image::<f32>::new(10, 5), 400, 400, Filter::Box);
        assert_eq!((small.width, small.height), (10, 5));
    }
}
