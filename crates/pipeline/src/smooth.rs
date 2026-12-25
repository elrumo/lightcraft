//! Smooth (frequency separation): what a mask selects is split into its tone (light and colour, a blur of it) and its
//! fine detail (what the blur takes away: pores, grain, the weave of a cloth), and the two are changed apart. Smooth Tone
//! ([`LocalAdjustments::smooth`]) evens out the tone over areas a few times larger than the detail, so blotches, redness
//! and uneven light go while the detail stays on top of them; Fine Detail ([`LocalAdjustments::smooth_detail`]) softens
//! or brings out the detail without touching the tone under it; Detail Size ([`LocalAdjustments::smooth_size`]) says
//! where one ends and the other starts, as a fraction of the long edge, so a preview and an export look alike.
//!
//! Both layers are taken from what the mask selects alone: each blur is a blur of the picture weighted by the mask's
//! strength, divided by the blur of that strength (a normalised convolution), so the hair, brows or background beside a
//! skin mask never bleed into its tone. The split is a ratio, the detail being the picture over its tone (a difference
//! of logarithms), so it holds in the scene-linear light it runs in whatever the exposure. With `T` the tone at Detail
//! Size, `S` the tone at [`TONE_SPAN`] times that size, `s` Smooth Tone (0..1) and `d` Fine Detail (-1..1), each colour
//! plane becomes `x · (S / T)^s · (x / T)^d`, mixed in by the mask's strength: at Smooth Tone 100 and Fine Detail -100
//! it is `S`, the evened tone alone.
//!
//! The photo has a Smooth of its own too ([`DevelopSettings::smooth`], the `smooth.*` controls): the same steps over the
//! whole picture, before the masks' own, but with an evened tone that keeps the picture's edges ([`even_gain`]): `S` a blur
//! of `T` everywhere smeared every edge and drew a halo along it (a head of hair on a white wall), which a skin mask hides
//! and the whole photo can't. The Smooth eye (section `smooth`) switches it off.
//!
//! It runs on the scene-linear image after Blur ([`crate::after_denoise`]), on the CPU, for both renderers; the Apple
//! renderer of the native frontend draws the same steps (`SmoothStage`).

use lightcraft_develop::{DevelopSettings, LocalAdjustments, Mask, Smooth};
use lightcraft_raster::resample::Pixel;
use lightcraft_raster::{Image, Plane, Rgb32f, blur};

use crate::geometry::Frame;
use crate::masks::{self, Mattes};

/// Detail Size at 0, as a fraction of the long edge (the sigma of the blur that takes the tone); it doubles every
/// [`SIZE_DOUBLING`] of the slider, so 50 is about 0.11 % (7 px of a 6000 px photo) and 100 is 0.64 %.
pub const SIZE_MIN: f64 = 0.0002;
/// Detail Size steps that double the size.
pub const SIZE_DOUBLING: f64 = 20.0;
/// The tone Smooth Tone evens out to is a blur this many times wider than the detail's: blotches up to about that size go,
/// while the larger shading that gives a face its shape stays.
pub const TONE_SPAN: f64 = 5.0;
/// The ratios are kept within 1/`RATIO_MAX`..`RATIO_MAX`, so a near-black pixel can't blow up.
pub const RATIO_MAX: f32 = 16.0;
/// Added to both sides of a ratio (scene-linear), so black over black is 1.
pub const EPS: f32 = 1e-4;
/// How much change of tone the photo's Smooth carries its evening across ([`recursive`]): a step of tone (natural log,
/// summed over the colour planes) of this much counts as far as a pixel's width times the evened tone's sigma. A few times
/// less (freckles, blotches, uneven light) is evened out; a few times more (hair on a wall, an eye, a necklace) is an edge
/// the evening stops at.
pub const RANGE: f32 = 2.0;
/// Rounds of [`recursive`]'s sweeps.
pub const ITERATIONS: i32 = 3;
/// The largest step of [`even_gain`]'s reduced picture.
pub const STEP_MAX: usize = 64;
/// The longest edge of [`even_gain`]'s reduced picture, in pixels.
pub const LOW_MAX: usize = 2048;
/// Tones are held under this (scene-linear) before their logarithm, so an infinite one can't poison the sweeps.
pub const TONE_CAP: f32 = 1e6;

/// The size of Detail Size `v` (0..100) as a fraction of the long edge.
pub fn size_of(v: f64) -> f64 {
    let v = if v.is_finite() { v.clamp(0.0, 100.0) } else { 50.0 };
    SIZE_MIN * (v / SIZE_DOUBLING).exp2()
}

/// One smoothing (the photo's or a mask's), resolved.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    /// Smooth Tone, 0..1.
    pub tone: f32,
    /// Fine Detail, -1..1.
    pub detail: f32,
    /// Detail Size as a fraction of the long edge.
    pub size: f64,
}

impl Params {
    /// `None` when the mask's sliders change nothing.
    pub fn of(a: &LocalAdjustments) -> Option<Params> {
        Params::new(a.smooth, a.smooth_detail, a.smooth_size)
    }

    /// The photo's own Smooth; `None` when its sliders change nothing.
    pub fn whole(s: &Smooth) -> Option<Params> {
        Params::new(s.tone, s.detail, s.size)
    }

    /// Smooth Tone (0..100), Fine Detail (-100..100) and Detail Size (0..100); `None` when they change nothing.
    fn new(tone: f64, detail: f64, size: f64) -> Option<Params> {
        let tone = if tone.is_finite() { (tone / 100.0).clamp(0.0, 1.0) as f32 } else { 0.0 };
        let detail = if detail.is_finite() { (detail / 100.0).clamp(-1.0, 1.0) as f32 } else { 0.0 };
        (tone > 0.0 || detail != 0.0).then(|| Params { tone, detail, size: size_of(size) })
    }

    /// The two sigmas in pixels at `px_per_long`: the detail's and the evened tone's.
    pub fn sigmas(&self, px_per_long: f64) -> (f32, f32) {
        let d = self.size * px_per_long;
        (d as f32, (d * TONE_SPAN) as f32)
    }
}

/// What a render's smoothing does: the photo's own (no mask), then each smoothing mask's, in mask order.
#[derive(Clone, Debug)]
pub struct Setup {
    masks: Vec<(Option<Mask>, Params)>,
    px_per_long: f64,
    /// Stage-cache key of all of the above.
    pub key: u64,
}

impl Setup {
    /// The smoothing of `s` at `px_per_long` output pixels per long edge; `None` when neither the photo (with its Smooth eye on)
    /// nor a visible mask smooths.
    pub fn new(s: &DevelopSettings, px_per_long: f64) -> Option<Setup> {
        if !(px_per_long.is_finite() && px_per_long > 0.0) {
            return None;
        }
        let whole = s.section_enabled("smooth").then(|| Params::whole(&s.smooth)).flatten().map(|p| (None, p));
        let masks: Vec<(Option<Mask>, Params)> = whole
            .into_iter()
            .chain(
                s.masks.iter().filter(|m| m.visible && !m.components.is_empty()).filter_map(|m| Params::of(&m.adjust).map(|p| (Some(m.clone()), p))),
            )
            .collect();
        if masks.is_empty() {
            return None;
        }
        let key = crate::hash_of((format!("{masks:?}"), px_per_long.to_bits(), s.light.exposure.to_bits()));
        Some(Setup { masks, px_per_long, key })
    }

    /// Pixels the smoothing reads beyond a pixel (for windowed renders): three sigmas of the widest blur.
    pub fn reach(&self) -> usize {
        let widest = self.masks.iter().map(|(_, p)| f64::from(p.sigmas(self.px_per_long).1)).fold(0.0, f64::max);
        // (a sigma is at most the long edge times a few percent; the cap only keeps a hostile one finite)
        (widest * 3.0).ceil().clamp(0.0, 1e6) as usize
    }
}

/// Smooth `img` (scene-linear, at output resolution through `frame`) as `setup` says; `ev` and `mattes` are what the
/// masks are evaluated with, and `spread` the photo's Blur their alphas are spread by ([`crate::blur::Spread`]).
pub fn apply(img: &mut Rgb32f, setup: &Setup, frame: &Frame, ev: f32, mattes: Option<&Mattes>, spread: Option<&crate::blur::Spread>) {
    let (w, h) = (img.width, img.height);
    if w == 0 || h == 0 || img.data.len() != w.saturating_mul(h) {
        return;
    }
    crate::timed("smooth", || {
        for (m, p) in &setup.masks {
            let alpha = match m {
                Some(m) => {
                    let log_l = img.map(crate::local::log_lum);
                    masks::evaluate_one(m, frame, w, h, img, &log_l, ev, mattes)
                }
                // (the photo's own: everywhere, keeping its edges)
                None => {
                    smooth_whole(img, *p, setup.px_per_long);
                    continue;
                }
            };
            if alpha.data.len() != img.data.len() {
                continue;
            }
            let alpha = match spread {
                Some(s) => s.apply(&alpha),
                None => alpha,
            };
            smooth(img, &alpha, *p, setup.px_per_long);
        }
    });
}

/// `img` smoothed by `p` where `alpha` (0..1, `img`'s size) selects (see the module's note).
pub fn smooth(img: &mut Rgb32f, alpha: &Plane, p: Params, px_per_long: f64) {
    let (w, h) = (img.width, img.height);
    if alpha.width != w || alpha.height != h || alpha.data.len() != img.data.len() {
        return;
    }
    let alpha = alpha.map(|a| if a.is_finite() { a.clamp(0.0, 1.0) } else { 0.0 });
    if alpha.data.iter().all(|&a| a == 0.0) {
        return;
    }
    let (s1, s2) = p.sigmas(px_per_long);
    // the picture weighted by the mask, and the mask, blurred at both sizes
    let mut weighted = img.clone();
    for (q, a) in weighted.data.iter_mut().zip(&alpha.data) {
        *q = q.map(|v| v * a);
    }
    let (p1, w1) = (gauss(&weighted, s1), gauss(&alpha, s1));
    let (p2, w2) = (gauss(&weighted, s2), gauss(&alpha, s2));
    let src = img.clone();
    crate::for_rows(&mut img.data, w, |y, row| {
        for (x, px) in row.iter_mut().enumerate() {
            let i = y * w + x;
            let (Some(&a), Some(x0), Some(t), Some(&wt), Some(s), Some(&ws)) =
                (alpha.data.get(i), src.data.get(i), p1.data.get(i), w1.data.get(i), p2.data.get(i), w2.data.get(i))
            else {
                continue;
            };
            *px = mixed(*x0, *t, wt, *s, ws, a, p.tone, p.detail);
        }
    });
}

/// The photo's own Smooth: [`smooth`] over everything, but with an evened tone that keeps the picture's edges ([`even_gain`]).
pub fn smooth_whole(img: &mut Rgb32f, p: Params, px_per_long: f64) {
    let w = img.width;
    if w == 0 || img.data.len() != w.saturating_mul(img.height) {
        return;
    }
    let (s1, s2) = p.sigmas(px_per_long);
    let tone = gauss(img, s1);
    let gain = even_gain(&tone, s2, step_of(s1, w.max(img.height)));
    crate::for_rows(&mut img.data, w, |y, row| {
        for (x, px) in row.iter_mut().enumerate() {
            let i = y * w + x;
            let (Some(t), Some(g)) = (tone.data.get(i), gain.data.get(i)) else {
                continue;
            };
            let even = std::array::from_fn(|c| t[c] * g[c]);
            *px = mixed(*px, *t, 1.0, even, 1.0, 1.0, p.tone, p.detail);
        }
    });
}

/// The step of the reduced picture [`even_gain`] works on, for a detail sigma of `s1` px in a picture `long` px on its
/// long edge: about that sigma, so the reduced picture still holds every change of tone Smooth Tone evens out (the tone is
/// a blur at that sigma already), and no less than keeps its long edge within [`LOW_MAX`] (an export at Detail Size 0).
pub fn step_of(s1: f32, long: usize) -> usize {
    (s1 as usize).max(long.div_ceil(LOW_MAX)).clamp(1, STEP_MAX)
}

/// The evened tone of the photo's Smooth over the tone, per pixel and colour plane: `tone` evened out over `sigma` px
/// where it changes little and kept where it changes much, so Smooth Tone evens out blotches and uneven light without
/// smearing an edge (a dark head of hair on a white wall) or drawing a halo along it. The tone's logarithm, at a 1/`step`
/// of the size (a bilinear sample at the centre of each reduced pixel, the grid laid from the bottom-left corner as Core
/// Image lays it), goes through [`recursive`]; the ratio of the result to it comes back to full size bilinearly. Near
/// an edge that ratio is 1, so bringing it back up can't move the edge.
pub fn even_gain(tone: &Rgb32f, sigma: f32, step: usize) -> Rgb32f {
    let (w, h) = (tone.width, tone.height);
    if w == 0 || h == 0 {
        return Rgb32f::new(w, h);
    }
    let k = step.clamp(1, STEP_MAX);
    let (lw, lh, kf) = (w.div_ceil(k), h.div_ceil(k), k as f32);
    let mut log = Rgb32f::new(lw, lh);
    crate::for_rows(&mut log.data, lw, |r, row| {
        let y = h as f32 - ((lh - r) as f32 - 0.5) * kf;
        for (i, px) in row.iter_mut().enumerate() {
            let t = tone.sample_bilinear((i as f32 + 0.5) * kf, y);
            *px = t.map(|v| {
                let v = if v.is_finite() {
                    v.clamp(0.0, TONE_CAP)
                } else if v > 0.0 {
                    TONE_CAP
                } else {
                    0.0
                };
                (v + EPS).ln()
            });
        }
    });
    let mut low = recursive(&log, sigma / kf);
    let limit = RATIO_MAX.ln();
    for (g, l) in low.data.iter_mut().zip(&log.data) {
        *g = std::array::from_fn(|c| {
            let d = g[c] - l[c];
            if d.is_finite() { d.clamp(-limit, limit).exp() } else { 1.0 }
        });
    }
    let mut gain = Rgb32f::new(w, h);
    crate::for_rows(&mut gain.data, w, |y, row| {
        let v = lh as f32 - (h as f32 - y as f32 - 0.5) / kf;
        for (x, px) in row.iter_mut().enumerate() {
            *px = low.sample_bilinear((x as f32 + 0.5) / kf, v);
        }
    });
    gain
}

/// The domain transform's recursive filter (Gastal and Oliveira, "Domain Transform for Edge-Aware Image and Video
/// Processing", 2011) of `img` guided by itself: [`ITERATIONS`] rounds of a sweep each way along the rows, then along the
/// columns, each step carrying the value on by `a^d`, where `d = 1 + sigma / RANGE · (the step's change, summed over the
/// colour planes)`: along a gentle stretch it spreads over `sigma` px, at an edge it stops, so nothing crosses it.
pub fn recursive(img: &Rgb32f, sigma: f32) -> Rgb32f {
    let (w, h) = (img.width, img.height);
    if !(sigma.is_finite() && sigma >= 0.5) || w == 0 || h == 0 || img.data.len() != w.saturating_mul(h) {
        return img.clone();
    }
    let sigma = sigma.min(1e5);
    let scale = sigma / RANGE;
    let dist = |a: &[f32; 3], b: &[f32; 3]| {
        let d = 1.0 + scale * ((a[0] - b[0]).abs() + (a[1] - b[1]).abs() + (a[2] - b[2]).abs());
        if d.is_finite() { d } else { 1e9 }
    };
    // (each pixel's distance from the one before it along its row, and down its column, kept transposed)
    let mut along = Plane::new(w, h);
    crate::for_rows(&mut along.data, w, |y, row| {
        let line = img.row(y);
        for (x, d) in row.iter_mut().enumerate().skip(1) {
            if let (Some(a), Some(b)) = (line.get(x - 1), line.get(x)) {
                *d = dist(a, b);
            }
        }
    });
    let cols = img.transpose();
    let mut down = Plane::new(h, w);
    crate::for_rows(&mut down.data, h, |x, col| {
        let line = cols.row(x);
        for (y, d) in col.iter_mut().enumerate().skip(1) {
            if let (Some(a), Some(b)) = (line.get(y - 1), line.get(y)) {
                *d = dist(a, b);
            }
        }
    });
    let mut out = img.clone();
    for n in 0..ITERATIONS {
        let sigma_n = sigma * 3f32.sqrt() * 2f32.powi(ITERATIONS - n - 1) / (4f32.powi(ITERATIONS) - 1.0).sqrt();
        let a = (-(2f32.sqrt()) / sigma_n).exp();
        crate::for_rows(&mut out.data, w, |y, line| sweep(line, along.row(y), a));
        let mut t = out.transpose();
        crate::for_rows(&mut t.data, h, |x, line| sweep(line, down.row(x), a));
        out = t.transpose();
    }
    out
}

/// One line of [`recursive`]: forward then back, `d[x]` the distance from pixel `x - 1` to `x`.
fn sweep(line: &mut [[f32; 3]], d: &[f32], a: f32) {
    for x in 1..line.len() {
        if let (Some(&prev), Some(&dx)) = (line.get(x - 1), d.get(x))
            && let Some(p) = line.get_mut(x)
        {
            let v = a.powf(dx);
            *p = std::array::from_fn(|c| p[c] + v * (prev[c] - p[c]));
        }
    }
    for x in (0..line.len().saturating_sub(1)).rev() {
        if let (Some(&next), Some(&dx)) = (line.get(x + 1), d.get(x + 1))
            && let Some(p) = line.get_mut(x)
        {
            let v = a.powf(dx);
            *p = std::array::from_fn(|c| p[c] + v * (next[c] - p[c]));
        }
    }
}

/// Under this sigma (px) the blurs take exact taps: the three-box [`blur::gaussian`] collapses to the identity under
/// about a pixel, which is where the detail of a small render (a draft, a thumbnail) lives.
const EXACT_BELOW: f32 = 2.0;

/// A Gaussian blur that is right at every size, see [`EXACT_BELOW`].
fn gauss<T: Pixel>(img: &Image<T>, sigma: f32) -> Image<T> {
    if sigma < EXACT_BELOW { blur::gaussian_taps(img, &blur::gauss_taps(sigma)) } else { blur::gaussian(img, sigma) }
}

/// One pixel: `x` with its tone `t / wt` and evened tone `s / ws` (weighted sums over weights), mixed in by `a`.
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn mixed(x: [f32; 3], t: [f32; 3], wt: f32, s: [f32; 3], ws: f32, a: f32, tone: f32, detail: f32) -> [f32; 3] {
    if a <= 0.0 {
        return x;
    }
    let (wt, ws) = (wt.max(1e-6), ws.max(1e-6));
    std::array::from_fn(|c| {
        let tone_at = t[c] / wt;
        let even = s[c] / ws;
        let f = x[c] * ratio(even, tone_at).powf(tone) * ratio(x[c], tone_at).powf(detail);
        let v = x[c] + (f - x[c]) * a;
        if v.is_finite() { v } else { x[c] }
    })
}

/// `a / b` of two scene-linear values, kept finite and within [`RATIO_MAX`].
#[inline]
fn ratio(a: f32, b: f32) -> f32 {
    let r = (a.max(0.0) + EPS) / (b.max(0.0) + EPS);
    if r.is_finite() { r.clamp(1.0 / RATIO_MAX, RATIO_MAX) } else { 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_develop::{MaskComponent, MaskOp, MaskShape};
    use lightcraft_geom::Point;

    const N: usize = 192;

    /// Skin, as far as the test goes: a mid tone with wide blotches (period 48 px) and fine pores (a 2 px checker).
    fn skin() -> Rgb32f {
        let mut img = Rgb32f::new(N, N);
        for y in 0..N {
            for x in 0..N {
                let blotch = 1.0 + 0.4 * ((x as f32 / 48.0 * std::f32::consts::TAU).sin() * (y as f32 / 48.0 * std::f32::consts::TAU).cos());
                let pore = if (x / 2 + y / 2) % 2 == 0 { 1.1 } else { 0.9 };
                let v = 0.25 * blotch * pore;
                img.data[y * N + x] = [v * 1.2, v, v * 0.85];
            }
        }
        img
    }

    /// A mask over the whole picture, as the slider tests make one, with `adjust`.
    fn settings(adjust: LocalAdjustments) -> DevelopSettings {
        let mut s = DevelopSettings::default();
        let mut m = Mask::default();
        m.components.push(MaskComponent {
            name: None,
            op: MaskOp::Add,
            invert: false,
            shape: MaskShape::Linear { start: Point::new(1.01, 0.5), end: Point::new(1.02, 0.5) },
            depth: None,
        });
        m.adjust = adjust;
        s.masks.push(m);
        s
    }

    /// `img` smoothed by `s`; Detail Size 50 makes the detail's sigma 0.11 % of `ppl`.
    fn run(s: &DevelopSettings, img: &Rgb32f, ppl: f64) -> Rgb32f {
        let mut out = img.clone();
        let setup = Setup::new(s, ppl).expect("a smoothing mask");
        apply(&mut out, &setup, &Frame::new(N, N, s, true), 0.0, None, None);
        out
    }

    /// The green plane's spread of 8×8 block means (the blotches) and its mean step to the next pixel (the pores), in the middle.
    fn measure(img: &Rgb32f) -> (f64, f64) {
        let g = |x: usize, y: usize| f64::from(img.data[y * N + x][1]);
        let (lo, hi) = (32, N - 32);
        let blocks: Vec<f64> = (lo / 8..hi / 8)
            .flat_map(|by| (lo / 8..hi / 8).map(move |bx| (bx, by)))
            .map(|(bx, by)| (0..8).flat_map(|j| (0..8).map(move |i| (i, j))).map(|(i, j)| g(bx * 8 + i, by * 8 + j)).sum::<f64>() / 64.0)
            .collect();
        let mean = blocks.iter().sum::<f64>() / blocks.len() as f64;
        let spread = (blocks.iter().map(|b| (b - mean).powi(2)).sum::<f64>() / blocks.len() as f64).sqrt() / mean;
        let mut step = 0.0;
        for y in lo..hi {
            for x in lo..hi {
                step += (g(x + 1, y) - g(x, y)).abs() / g(x, y);
            }
        }
        (spread, step / ((hi - lo) * (hi - lo)) as f64)
    }

    // (at 1800 px a long edge, Detail Size 50 is a 2-px sigma: the 2-px pores are detail, the 48-px blotches tone)
    const PPL: f64 = 1800.0;

    /// The photo's own Smooth, over the whole picture.
    fn whole(smooth: Smooth) -> DevelopSettings {
        DevelopSettings { smooth, ..Default::default() }
    }

    #[test]
    fn the_whole_photo_smooths_without_a_mask() {
        let img = skin();
        let (spread0, pores0) = measure(&img);
        let out = run(&whole(Smooth { tone: 100.0, ..Default::default() }), &img, PPL);
        let (spread, pores) = measure(&out);
        // (less than a mask over skin evens them: these blotches are strong, ±40 %, and the photo's own stops at strong changes)
        assert!(spread < spread0 * 0.6, "the blotches are evened ({spread0:.4} -> {spread:.4})");
        assert!((pores / pores0 - 1.0).abs() < 0.15, "the pores stay ({pores0:.4} -> {pores:.4})");
        let soft = run(&whole(Smooth { detail: -100.0, ..Default::default() }), &img, PPL);
        assert!(measure(&soft).1 < pores0 * 0.4, "Fine Detail -100 takes the pores away");
    }

    /// A dark head of hair on a white wall: the photo's Smooth leaves the edge and both sides of it as they were, where a
    /// mask over everything (a plain blur for the evened tone) smears the edge and draws a halo along it.
    #[test]
    fn the_whole_photo_keeps_its_edges() {
        let mut img = Rgb32f::new(N, N);
        for y in 0..N {
            for x in 0..N {
                img.data[y * N + x] = if x < N / 2 { [0.02, 0.018, 0.015] } else { [0.8, 0.78, 0.75] };
            }
        }
        let worst = |out: &Rgb32f| {
            let mut worst = 0.0f32;
            for y in N / 4..3 * N / 4 {
                for x in (N / 2 - 30..N / 2 - 2).chain(N / 2 + 2..N / 2 + 30) {
                    let (a, b) = (out.data[y * N + x][1], img.data[y * N + x][1]);
                    worst = worst.max((a / b - 1.0).abs());
                }
            }
            worst
        };
        let out = run(&whole(Smooth { tone: 100.0, ..Default::default() }), &img, PPL);
        // (a 40:1 edge; a few % within a few pixels of it, where the tone at Detail Size is a ramp)
        assert!(worst(&out) < 0.1, "the edge and both sides stay ({})", worst(&out));
        let masked = run(&settings(LocalAdjustments { smooth: 100.0, ..Default::default() }), &img, PPL);
        assert!(worst(&masked) > 1.0, "a plain blur would smear it ({})", worst(&masked));
    }

    #[test]
    fn the_photos_smooth_comes_before_the_masks_and_its_eye_switches_it_off() {
        let mut s = settings(LocalAdjustments { smooth_detail: -50.0, ..Default::default() });
        s.smooth.tone = 40.0;
        let setup = Setup::new(&s, PPL).expect("a smoothing");
        assert_eq!(setup.masks.len(), 2);
        assert!(setup.masks[0].0.is_none() && setup.masks[1].0.is_some(), "the photo's first");
        s.set_section_enabled("smooth", false);
        let setup = Setup::new(&s, PPL).expect("the mask's");
        assert_eq!(setup.masks.len(), 1);
        assert!(setup.masks[0].0.is_some());
        let mut off = whole(Smooth { tone: 40.0, ..Default::default() });
        off.set_section_enabled("smooth", false);
        assert!(Setup::new(&off, PPL).is_none());
        // (left out of the settings while it is the default, so their JSON and hash stay as they were)
        assert!(DevelopSettings::default().to_json().get("smooth").is_none());
        assert!(whole(Smooth { size: 70.0, ..Default::default() }).to_json().get("smooth").is_some());
    }

    #[test]
    fn nothing_smooths_at_the_defaults() {
        assert!(Setup::new(&DevelopSettings::default(), 100.0).is_none());
        assert!(Setup::new(&whole(Smooth { size: 90.0, ..Default::default() }), 100.0).is_none(), "Detail Size alone changes nothing");
        assert!(Setup::new(&settings(LocalAdjustments::default()), 100.0).is_none());
        assert!(Setup::new(&settings(LocalAdjustments { smooth_size: 80.0, ..Default::default() }), 100.0).is_none());
        assert!(Setup::new(&settings(LocalAdjustments { smooth: 50.0, ..Default::default() }), f64::NAN).is_none());
        let mut hidden = settings(LocalAdjustments { smooth: 50.0, ..Default::default() });
        hidden.masks[0].visible = false;
        assert!(Setup::new(&hidden, 100.0).is_none());
    }

    #[test]
    fn smooth_tone_evens_the_blotches_and_keeps_the_pores() {
        let img = skin();
        let (spread0, pores0) = measure(&img);
        let out = run(&settings(LocalAdjustments { smooth: 100.0, ..Default::default() }), &img, PPL);
        let (spread, pores) = measure(&out);
        assert!(spread < spread0 * 0.5, "the blotches are evened ({spread0:.4} -> {spread:.4})");
        assert!((pores / pores0 - 1.0).abs() < 0.15, "the pores stay ({pores0:.4} -> {pores:.4})");
        // (the light is kept: evening moves it about, it adds none)
        let mean = |i: &Rgb32f| i.data.iter().map(|p| f64::from(p[1])).sum::<f64>() / i.data.len() as f64;
        assert!((mean(&out) / mean(&img) - 1.0).abs() < 0.05);
        assert!(out.data.iter().all(|p| p.iter().all(|v| v.is_finite())));
    }

    #[test]
    fn fine_detail_softens_or_brings_out_the_pores_and_leaves_the_tone() {
        let img = skin();
        let (spread0, pores0) = measure(&img);
        let soft = run(&settings(LocalAdjustments { smooth_detail: -100.0, ..Default::default() }), &img, PPL);
        let (spread, pores) = measure(&soft);
        assert!(pores < pores0 * 0.4, "-100 takes the pores away ({pores0:.4} -> {pores:.4})");
        assert!((spread / spread0 - 1.0).abs() < 0.15, "and keeps the blotches ({spread0:.4} -> {spread:.4})");
        let crisp = run(&settings(LocalAdjustments { smooth_detail: 60.0, ..Default::default() }), &img, PPL);
        assert!(measure(&crisp).1 > pores0 * 1.2, "above 0 they show more");
    }

    /// On a small render (a draft, a thumbnail) the detail's sigma is under a pixel, where the three-box blur is the
    /// identity: Fine Detail still acts there.
    #[test]
    fn fine_detail_acts_on_a_small_render() {
        let img = skin();
        let pores0 = measure(&img).1;
        // (Detail Size 50 at 530 px a long edge: a 0.6-px sigma)
        let soft = run(&settings(LocalAdjustments { smooth_detail: -100.0, ..Default::default() }), &img, 530.0);
        assert!(measure(&soft).1 < pores0 * 0.9, "the pores soften ({pores0:.4} -> {:.4})", measure(&soft).1);
    }

    /// The tone is taken from what the mask selects alone: a dark band just outside a sharp-edged mask doesn't darken the
    /// smoothed tone inside it.
    #[test]
    fn what_lies_outside_the_mask_does_not_bleed_in() {
        let mut img = Rgb32f::new(N, N);
        for y in 0..N {
            for x in 0..N {
                img.data[y * N + x] = if x < N / 2 { [0.3; 3] } else { [0.01; 3] };
            }
        }
        let mut alpha = Plane::new(N, N);
        for y in 0..N {
            for x in 0..N / 2 {
                alpha.data[y * N + x] = 1.0;
            }
        }
        let mut out = img.clone();
        smooth(&mut out, &alpha, Params { tone: 1.0, detail: -1.0, size: size_of(100.0) }, 1000.0);
        // (an unweighted blur of 32 px sigma would pull the pixel next to the edge to about half way)
        let at = out.data[(N / 2) * N + N / 2 - 1][0];
        assert!((at - 0.3).abs() < 0.01, "the edge of the mask keeps its own tone ({at})");
        assert_eq!(out.data[(N / 2) * N + N / 2 + 4], img.data[(N / 2) * N + N / 2 + 4], "outside the mask nothing changes");
    }

    /// A preview and an export of the same photo are smoothed alike (the size follows the long edge).
    #[test]
    fn the_size_follows_the_long_edge() {
        let p = Params { tone: 1.0, detail: 0.0, size: size_of(50.0) };
        let (a, b) = (p.sigmas(1000.0), p.sigmas(4000.0));
        assert!((b.0 / a.0 - 4.0).abs() < 1e-4 && (b.1 / a.1 - 4.0).abs() < 1e-4);
        assert!((size_of(70.0) / size_of(50.0) - 2.0).abs() < 1e-9, "every 20 doubles it");
        assert_eq!(size_of(f64::NAN), size_of(50.0));
    }

    #[test]
    fn hostile_numbers_do_not_panic_or_poison_the_picture() {
        let mut img = skin();
        img.data[5] = [f32::NAN, f32::INFINITY, -1.0];
        img.data[6] = [0.0; 3];
        let out = run(&settings(LocalAdjustments { smooth: 100.0, smooth_detail: 100.0, smooth_size: 0.0, ..Default::default() }), &img, PPL);
        assert!(out.data.iter().skip(7).all(|p| p.iter().all(|v| v.is_finite())));
        let out = run(&whole(Smooth { tone: 100.0, detail: 100.0, size: 0.0 }), &img, PPL);
        assert!(out.data.iter().skip(7).all(|p| p.iter().all(|v| v.is_finite())), "the photo's own too");
        let mut empty = Rgb32f::new(0, 0);
        let setup = Setup::new(&settings(LocalAdjustments { smooth: 10.0, ..Default::default() }), 100.0).expect("a setup");
        apply(&mut empty, &setup, &Frame::new(1, 1, &DevelopSettings::default(), true), 0.0, None, None);
        let mut small = Rgb32f::new(4, 4);
        smooth(&mut small, &Plane::new(3, 3), Params { tone: 1.0, detail: 0.0, size: 0.01 }, 100.0);
    }
}
