use super::colour::{PROFILE_PROXY, PROXY, file_local_look};
use super::hue_sat::fit_hue_sat;
use super::look_fit::{
    FIT_PREVIEW_MAX_PIXELS, ProxyFrame, SENSOR_CLIP, apply_vignetting, clip_mask, correct_vignetting, database_vignetting,
    vignetting_amount_from_gains, without_clipped,
};
use super::mono::monochrome;
use super::pairs::{EDGE_CONTRAST, collect_pairs, fit_matrix, local_contrast, luma};
use super::tone::{fit_tone, median};
use super::{
    CameraLook, CameraMatch, CameraTone, CameraTransform, ColorData, Filter, HsvTable, Mat3, RawFormat, RawImage, Rgb32f, Xy, fit, luminance_2020,
    resize, starting_colour,
};

/// Long edge of the proxies the camera's vignetting correction is estimated on ([`jpeg_vignetting`]).
const VIGNETTE_PROXY: usize = 96;
/// The estimated correction must brighten the corners by at least this gain (0.07 EV): less is a camera that
/// corrected nothing (Peripheral Illumination Correction off), not worth a lens correction of its own.
const MIN_CORNER_GAIN: f64 = 1.05;
/// ...and by at most this (2 EV): more is a JPEG brightened by something other than a lens correction.
const MAX_CORNER_GAIN: f64 = 4.0;
/// ...and cut the held-out pixels' (outlier-limited) squared error below this share of the error without it.
const MAX_VIGNETTE_HOLDOUT: f64 = 0.9;

/// One proxy pixel the vignetting is estimated on: log2 luminance of the sensor and of the camera JPEG, squared
/// distance from the centre over the half diagonal, and whether it is held out of the fit.
#[derive(Clone, Copy)]
struct RadialSample {
    sensor: f64,
    jpeg: f64,
    r2: f64,
    held_out: bool,
}

/// The lens vignetting correction the camera applied to its JPEG, for a raw whose file carries no lens data of its
/// own (a Canon CR3 with an RF lens: the camera JPEG has Peripheral Illumination Correction applied, and there is no
/// lens database to look the lens up in): [`vignetting_from_proxies`] on the sensor and camera JPEG proxies. Only
/// for CR3s, the format it was measured on (19 EOS R6 photos against their camera JPEGs and Lightroom,
/// `docs/lens-profiles.md`); the caller asks only for a raw without lens data of its own.
pub(crate) fn jpeg_vignetting(raw: &RawImage, bytes: &[u8], transform: &CameraTransform) -> Option<lightcraft_develop::EmbeddedLens> {
    // ponytail: CR3 only; other formats' cameras correct too (Sony shading, Nikon vignette control) once measured.
    // A CR3 without measured matrices builds these proxies twice per decode (`fit_preview` too): pass the estimate
    // out of `starting_colour` if decode time matters.
    if raw.format != RawFormat::Cr3 {
        return None;
    }
    let t0 = web_time::Instant::now();
    let (sensor, reference, clipped, _) = proxies(raw, bytes, transform, VIGNETTE_PROXY, 0.0, None, None)?;
    let lens = vignetting_from_proxies(&sensor, &reference, &clipped);
    if lightcraft_pipeline::profiling() {
        eprintln!("[profile] JPEG vignetting {}: {:.1} ms", if lens.is_some() { "kept" } else { "none" }, t0.elapsed().as_secs_f64() * 1e3);
    }
    lens
}

/// The radial gain that takes the sensor proxy to the camera JPEG's: the JPEG is the sensor times a radial gain put
/// through the camera's tone curve, so the gain `1 + k0 ρ² + k1 ρ⁴ + k2 ρ⁸` (ρ: distance from the centre over the
/// half diagonal; all terms ≥ 0, so it rises from 1 at the centre) is fitted alongside a monotone tone curve
/// ([`fit_radial_gain`]) on the proxy pixels away from clipping and edges. Returned as the same
/// [`lightcraft_develop::EmbeddedLens`] vignette a file's own correction is, in the oriented, default-cropped frame
/// (centred, so the orientation doesn't matter). `None` with too few usable pixels near the corners, or a gain that
/// brightens the corners by less than [`MIN_CORNER_GAIN`] or more than [`MAX_CORNER_GAIN`], or doesn't explain
/// held-out pixels clearly better than no gain ([`MAX_VIGNETTE_HOLDOUT`]).
pub(super) fn vignetting_from_proxies(sensor: &Rgb32f, reference: &Rgb32f, clipped: &[bool]) -> Option<lightcraft_develop::EmbeddedLens> {
    let (w, h) = (sensor.width, sensor.height);
    if (reference.width, reference.height) != (w, h) || w < 16 || h < 16 || clipped.len() != w * h {
        return None;
    }
    let half_diagonal2 = (w * w + h * h) as f64 / 4.0;
    let samples: Vec<RadialSample> = (0..w * h)
        .filter_map(|i| {
            let (s, j) = (*sensor.data.get(i)?, *reference.data.get(i)?);
            let (ls, lj) = (luminance_2020(s), luminance_2020(j));
            let usable = s.iter().all(|v| v.is_finite() && *v > 0.0)
                && ls > 0.002
                && (0.01..0.9).contains(&lj)
                && !clipped.get(i).copied().unwrap_or(true)
                && local_contrast(sensor, i) <= EDGE_CONTRAST
                && local_contrast(reference, i) <= EDGE_CONTRAST;
            let (x, y) = (i % w, i / w);
            let (dx, dy) = (x as f64 + 0.5 - w as f64 / 2.0, y as f64 + 0.5 - h as f64 / 2.0);
            usable.then(|| RadialSample {
                sensor: f64::from(ls).log2(),
                jpeg: f64::from(lj).log2(),
                r2: (dx * dx + dy * dy) / half_diagonal2,
                held_out: (x * 17 + y * 11) % 3 == 0,
            })
        })
        .collect();
    let train: Vec<RadialSample> = samples.iter().filter(|s| !s.held_out).copied().collect();
    let held: Vec<RadialSample> = samples.iter().filter(|s| s.held_out).copied().collect();
    if train.len() < 400 || train.iter().filter(|s| s.r2 > 0.5).count() < 64 || held.len() < 150 {
        return None;
    }
    let (k, knots) = fit_radial_gain(&train)?;
    let corner = radial_gain(&k, 1.0);
    let flat = monotone_knots(train.iter().map(|s| (s.sensor, s.jpeg)).collect())?;
    let (with, without) = (radial_error(&held, &k, &knots), radial_error(&held, &[0.0; 3], &flat));
    if lightcraft_pipeline::profiling() {
        eprintln!(
            "[profile] JPEG vignetting: k {k:?}, corner gain {corner:.3}, held-out error {with:.5} vs {without:.5} uncorrected, {} pixels",
            samples.len()
        );
    }
    if !((MIN_CORNER_GAIN..=MAX_CORNER_GAIN).contains(&corner) && with < MAX_VIGNETTE_HOLDOUT * without) {
        return None;
    }
    let vignette = lightcraft_develop::EmbeddedVignette {
        k: [k[0], k[1], 0.0, k[2], 0.0].into(),
        center: lightcraft_geom::Point::new(0.5, 0.5),
        radius: half_diagonal2.sqrt() / w.max(h) as f64,
    };
    Some(lightcraft_develop::EmbeddedLens { vignette: Some(vignette), origin: lightcraft_develop::LensOrigin::Measured, ..Default::default() })
}

/// A CR3's sensor proxy with the vignetting correction its camera applied to the JPEG proxy it is paired with
/// ([`vignetting_from_proxies`]; the proxies are oriented alike): a look fitted to the uncorrected sensor learns some of
/// that correction as brightness, which the render's lens correction ([`jpeg_vignetting`]) would then add again.
pub(super) fn with_jpeg_vignetting(raw: &RawImage, mut sensor: Rgb32f, reference: &Rgb32f, clipped: &[bool]) -> Rgb32f {
    if raw.format == RawFormat::Cr3 {
        let lens = vignetting_from_proxies(&sensor, reference, clipped);
        correct_vignetting(&mut sensor, lens.as_ref(), lightcraft_geom::Orientation::Normal);
    }
    sensor
}

/// The radial gain `1 + k0 ρ² + k1 ρ⁴ + k2 ρ⁸` (all ≥ 0) at `r2` = ρ².
fn radial_gain(k: &[f64; 3], r2: f64) -> f64 {
    1.0 + r2 * (k[0] + r2 * (k[1] + r2 * r2 * k[2]))
}

/// The radial gain ([`radial_gain`]) and the monotone tone curve (log2 → log2) that together best map the sensor
/// samples onto the JPEG's: Gauss-Newton steps on the gain ([`nonnegative_step`]), the curve refitted to the gained
/// sensor before each ([`monotone_knots`]), samples beyond three robust deviations left out of the step. On the 19 EOS
/// R6 photos `1 + k0 ρ² + k1 ρ⁴` alone fell 0.1 EV short of the camera's gain in the outer corners (ρ² > 0.8), and
/// unconstrained it dipped to 0.92 just off the centre; the ρ⁸ term and non-negative terms fix both.
fn fit_radial_gain(samples: &[RadialSample]) -> Option<([f64; 3], Vec<(f64, f64)>)> {
    let mut k = [0.0f64; 3];
    let gained = |k: &[f64; 3], s: &RadialSample| s.sensor + radial_gain(k, s.r2).max(1e-3).log2();
    for _ in 0..24 {
        let knots = monotone_knots(samples.iter().map(|s| (gained(&k, s), s.jpeg)).collect())?;
        let residuals: Vec<f64> = samples.iter().map(|s| s.jpeg - knot_eval(&knots, gained(&k, s)).0).collect();
        let cut = 3.0 * 1.4826 * median(&mut residuals.iter().map(|e| e.abs()).collect::<Vec<_>>())?.max(0.01);
        let (mut a, mut b) = ([[0.0f64; 3]; 3], [0.0f64; 3]);
        for (s, e) in samples.iter().zip(&residuals) {
            if e.abs() > cut {
                continue;
            }
            let slope = knot_eval(&knots, gained(&k, s)).1 / (radial_gain(&k, s.r2).max(1e-3) * std::f64::consts::LN_2);
            let j = [slope * s.r2, slope * s.r2 * s.r2, slope * s.r2.powi(4)];
            for (row, ji) in a.iter_mut().zip(j) {
                for (v, jj) in row.iter_mut().zip(j) {
                    *v += ji * jj;
                }
            }
            for (v, ji) in b.iter_mut().zip(j) {
                *v += ji * e;
            }
        }
        let step = nonnegative_step(&a, &b, &k);
        let next: [f64; 3] = std::array::from_fn(|i| (k[i] + step[i]).max(0.0));
        if !next.iter().all(|v| v.is_finite() && *v < 16.0) {
            return None;
        }
        let moved = next.iter().zip(&k).map(|(n, o)| (n - o).abs()).fold(0.0, f64::max);
        k = next;
        if moved < 1e-4 {
            break;
        }
    }
    let knots = monotone_knots(samples.iter().map(|s| (gained(&k, s), s.jpeg)).collect())?;
    Some((k, knots))
}

/// The Gauss-Newton step `d` of normal equations `A d = b` that keeps `k + d ≥ 0`: the least `dᵀAd/2 − bᵀd` over
/// every choice of which terms move freely (the others go to 0). Leaving all at 0 is always allowed.
fn nonnegative_step(a: &[[f64; 3]; 3], b: &[f64; 3], k: &[f64; 3]) -> [f64; 3] {
    let mut best = (0.0, k.map(|v| -v));
    best.0 = quadratic(a, b, &best.1);
    for free in 1u8..8 {
        let is_free = |i: usize| free & (1 << i) != 0;
        let mut d = k.map(|v| -v);
        let idx: Vec<usize> = (0..3).filter(|&i| is_free(i)).collect();
        // the free terms' rows, with the fixed terms' moves taken to the right-hand side
        let mut m: Vec<Vec<f64>> = idx
            .iter()
            .map(|&i| {
                let rhs = b[i] - (0..3).filter(|&j| !is_free(j)).map(|j| a[i][j] * d[j]).sum::<f64>();
                idx.iter().map(|&j| a[i][j]).chain([rhs]).collect()
            })
            .collect();
        let Some(x) = solve_small(&mut m) else { continue };
        for (&i, v) in idx.iter().zip(x) {
            d[i] = v;
        }
        if d.iter().zip(k).all(|(d, k)| k + d >= -1e-12) {
            let q = quadratic(a, b, &d);
            if q < best.0 {
                best = (q, d);
            }
        }
    }
    best.1
}

/// `dᵀAd/2 − bᵀd`.
fn quadratic(a: &[[f64; 3]; 3], b: &[f64; 3], d: &[f64; 3]) -> f64 {
    let ad: [f64; 3] = std::array::from_fn(|i| (0..3).map(|j| a[i][j] * d[j]).sum());
    (0..3).map(|i| d[i] * (ad[i] / 2.0 - b[i])).sum()
}

/// The solution of a small linear system given as rows `[a…, rhs]`, by elimination with partial pivoting; `None` when
/// singular.
pub(super) fn solve_small(m: &mut [Vec<f64>]) -> Option<Vec<f64>> {
    let n = m.len();
    for col in 0..n {
        let pivot = (col..n).max_by(|&p, &q| m[p][col].abs().total_cmp(&m[q][col].abs()))?;
        let p = m[pivot][col];
        if p.is_nan() || p.abs() <= 1e-12 {
            return None;
        }
        m.swap(col, pivot);
        let (top, rest) = m.split_at_mut(col + 1);
        let pivot_row = top.last()?;
        for target in rest {
            let f = target[col] / pivot_row[col];
            for (t, v) in target.iter_mut().zip(pivot_row).skip(col) {
                *t -= f * v;
            }
        }
    }
    let mut x = vec![0.0; n];
    for (row, r) in m.iter().enumerate().rev() {
        let known: f64 = r.iter().zip(&x).take(n).skip(row + 1).map(|(a, x)| a * x).sum();
        x[row] = (r[n] - known) / r[row];
    }
    x.iter().all(|v| v.is_finite()).then_some(x)
}

/// Mean squared error of `samples` under gain `k` and tone curve `knots`, each sample's error limited to 0.5 (EV²)
/// so a few mismatched pixels don't decide.
fn radial_error(samples: &[RadialSample], k: &[f64; 3], knots: &[(f64, f64)]) -> f64 {
    let sum: f64 = samples
        .iter()
        .map(|s| {
            let x = s.sensor + radial_gain(k, s.r2).max(1e-3).log2();
            (s.jpeg - knot_eval(knots, x).0).powi(2).min(0.5)
        })
        .sum();
    sum / samples.len().max(1) as f64
}

/// A monotone curve through `(x, y)` points: the medians of 24 equal-count bins along `x`, each `y` at least the one
/// before. `None` with fewer than 8 points a bin or fewer than 4 distinct knots.
fn monotone_knots(mut points: Vec<(f64, f64)>) -> Option<Vec<(f64, f64)>> {
    const BINS: usize = 24;
    points.retain(|(x, y)| x.is_finite() && y.is_finite());
    if points.len() < BINS * 8 {
        return None;
    }
    points.sort_by(|a, b| a.0.total_cmp(&b.0));
    let n = points.len();
    let mut knots: Vec<(f64, f64)> = Vec::with_capacity(BINS);
    for bin in 0..BINS {
        let chunk = points.get(bin * n / BINS..(bin + 1) * n / BINS)?;
        let x = median(&mut chunk.iter().map(|p| p.0).collect::<Vec<_>>())?;
        let y = median(&mut chunk.iter().map(|p| p.1).collect::<Vec<_>>())?;
        match knots.last() {
            Some(&(px, _)) if x <= px => {}
            Some(&(_, py)) => knots.push((x, y.max(py))),
            None => knots.push((x, y)),
        }
    }
    (knots.len() >= 4).then_some(knots)
}

/// The curve through `knots` (increasing `x`) at `x`, and its slope there: linear between knots, the end segments
/// continued beyond them.
fn knot_eval(knots: &[(f64, f64)], x: f64) -> (f64, f64) {
    let i = knots.partition_point(|k| k.0 < x).max(1).min(knots.len().saturating_sub(1));
    let (Some(&(x0, y0)), Some(&(x1, y1))) = (knots.get(i.wrapping_sub(1)), knots.get(i)) else { return (x, 1.0) };
    let slope = if x1 > x0 { (y1 - y0) / (x1 - x0) } else { 0.0 };
    (y0 + slope * (x - x0), slope)
}

/// The embedded preview's long edge must be at least this share of the raw's (and 384 px): a DNG whose preview is a
/// small thumbnail is not fitted. The fit itself runs on a proxy of at most 384 px, so the 1024 px preview
/// Lightroom writes into its DNGs (15% of a 33 MP raw's long edge) is plenty.
pub(super) const MIN_PREVIEW_FRACTION: f64 = 0.1;

/// Lowest preview luminance and channel value a tone-only fit trains on (the other fits use 0.015 and 0.004): a dark
/// night scene has most of its pixels below 0.015, and a curve fitted without them overshoots its shadows.
pub(super) const DARK_FLOOR: (f32, f32) = (0.004, 0.001);

/// Share of the proxy by which the fitted curve may clip more highlights than the plain render and the camera's
/// preview (chosen on the CC0 and user DNGs from the clipped share of their 1440 px renders: it refuses the fits
/// that clip about 1% more than the camera does and passes the ones that clip like the camera).
pub(super) const CLIP_TOLERANCE: f64 = 0.001;

/// Log-luminance correlation (5 × 5 box blurred) the unshifted proxies must reach.
const MIN_STRUCTURE: f64 = 0.85;

/// Whether the sensor proxy and the camera JPEG proxy show the same picture in the same place: their log luminance
/// correlates by at least [`MIN_STRUCTURE`] unshifted, and no shift of more than one proxy pixel (within ±3)
/// correlates better.
pub(super) fn structure_agrees(sensor: &Rgb32f, reference: &Rgb32f) -> bool {
    let (w, h) = (sensor.width, sensor.height);
    if (w, h) != (reference.width, reference.height) || w < 16 || h < 16 || sensor.data.len() != w * h || reference.data.len() != w * h {
        return false;
    }
    let log = |img: &Rgb32f| -> Vec<f64> {
        let l: Vec<f64> =
            img.data.iter().map(|p| f64::from(luminance_2020(p.map(|v| if v.is_finite() { v.max(0.0) } else { 0.0 }))).max(1e-4).ln()).collect();
        (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let (mut sum, mut n) = (0.0, 0.0);
                for yy in y.saturating_sub(2)..(y + 3).min(h) {
                    for xx in x.saturating_sub(2)..(x + 3).min(w) {
                        if let Some(v) = l.get(yy * w + xx) {
                            sum += v;
                            n += 1.0;
                        }
                    }
                }
                sum / f64::max(n, 1.0)
            })
            .collect()
    };
    let (a, b) = (log(sensor), log(reference));
    const M: usize = 3;
    let corr = |dx: isize, dy: isize| -> f64 {
        let (mut n, mut sa, mut sb, mut saa, mut sbb, mut sab) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for y in M..h - M {
            for x in M..w - M {
                let (xx, yy) = (x.saturating_add_signed(dx), y.saturating_add_signed(dy));
                let (Some(&u), Some(&v)) = (a.get(y * w + x), b.get(yy * w + xx)) else { continue };
                n += 1.0;
                sa += u;
                sb += v;
                saa += u * u;
                sbb += v * v;
                sab += u * v;
            }
        }
        let var = (saa - sa * sa / n) * (sbb - sb * sb / n);
        if n < 2.0 || var <= 1e-12 { 0.0 } else { (sab - sa * sb / n) / var.sqrt() }
    };
    let at_zero = corr(0, 0);
    let (mut best, mut shift) = (at_zero, (0isize, 0isize));
    for dy in -(M as isize)..=M as isize {
        for dx in -(M as isize)..=M as isize {
            let c = corr(dx, dy);
            if c > best + 1e-9 {
                (best, shift) = (c, (dx, dy));
            }
        }
    }
    at_zero >= MIN_STRUCTURE && shift.0.abs() <= 1 && shift.1.abs() <= 1
}

/// Per-file fits measure database shading against the camera JPEG. A pooled CR3
/// fit applies shading only to its warp proposal and retains its unshaded fallback.
pub(super) enum ProxyLens<'a> {
    PerFile(Option<&'a lightcraft_develop::EmbeddedLens>),
    Pooled(Option<&'a lightcraft_develop::EmbeddedLens>),
}

/// Same-size proxies of the sensor (white-balanced, baseline exposure, through `transform`'s
/// matrix: the generic camera ≈ sRGB model) and of the file's embedded camera JPEG (linear Rec.2020),
/// and per proxy pixel whether any sensor sample it covers is clipped. `embedded`'s vignetting correction is applied to
/// the sensor ([`correct_vignetting`]) before any `lens` warp, at the source position, as the render applies it.
pub(super) fn proxies(
    raw: &RawImage,
    bytes: &[u8],
    transform: &CameraTransform,
    size: usize,
    min_fraction: f64,
    lens: Option<&LensGeometry>,
    embedded: Option<&lightcraft_develop::EmbeddedLens>,
) -> Option<(Rgb32f, Rgb32f, Vec<bool>, Option<lightcraft_codecs::NamedSpace>)> {
    framed_proxies(raw, bytes, transform, size, min_fraction, lens, ProxyLens::PerFile(embedded))
        .map(|(sensor, reference, clipped, _, jpeg_space)| (sensor, reference, clipped, jpeg_space))
}

/// [`proxies`], and the mapping from the selected proxy to its oriented sensor, used for database vignetting.
pub(super) fn framed_proxies<'a>(
    raw: &RawImage,
    bytes: &[u8],
    transform: &CameraTransform,
    size: usize,
    min_fraction: f64,
    lens: Option<&LensGeometry>,
    profile: ProxyLens<'a>,
) -> Option<(Rgb32f, Rgb32f, Vec<bool>, ProxyFrame<'a>, Option<lightcraft_codecs::NamedSpace>)> {
    let edge = (2 * size).max(384) as u32;
    let base = proxy_base(raw, bytes, edge)?;
    let crop = raw.crop.clipped(raw.active_area.width, raw.active_area.height);
    // a preview below `min_fraction` of the crop's long edge (or under 384 px) is refused; 0 = any
    if min_fraction > 0.0 && (base.source_long as f64) < (min_fraction * crop.width.max(crop.height) as f64).max(384.0) {
        return None;
    }
    let sensor = base.sensor.as_ref().map(|(k, s, c)| (*k, s.clone(), c.clone()));
    let (sensor, reference, clipped, frame) = proxies_with(raw, base.reference.clone(), sensor, transform, size, lens, profile)?;
    Some((sensor, reference, clipped, frame, base.jpeg_space))
}

/// What [`proxies`] pairs before any colour transform: the camera JPEG decoded to fit `edge` (working space), its
/// long edge as stored and the colour space it was encoded in (when it states one), and the sensor's binned proxy at
/// `edge` with its clip mask (and the binning factor).
pub(super) struct ProxyBase {
    key: (usize, usize, u32, usize, usize),
    reference: Rgb32f,
    jpeg_space: Option<lightcraft_codecs::NamedSpace>,
    source_long: usize,
    sensor: Option<(usize, Rgb32f, Rgb32f)>,
}

thread_local! {
    /// The [`ProxyBase`] of the decode in a [`sharing_proxies`] scope on this thread.
    pub(super) static PROXY_BASE: std::cell::RefCell<Option<std::rc::Rc<ProxyBase>>> = const { std::cell::RefCell::new(None) };
    static SHARING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run one decode's colour fits (`f`: the starting colour, the JPEG vignetting) with the part of [`proxies`] that no
/// colour transform touches built once among them: they decode the same camera JPEG and bin the same sensor, each
/// then through its own transform, and building it twice was a quarter of a CR3's preview decode (~250 ms of 1.1 s on
/// an M1 Max). The fits come out as they did; outside a scope nothing is kept.
pub(crate) fn sharing_proxies<T>(f: impl FnOnce() -> T) -> T {
    struct End(bool);
    impl Drop for End {
        fn drop(&mut self) {
            SHARING.with(|s| s.set(self.0));
            if !self.0 {
                PROXY_BASE.with(|b| b.borrow_mut().take());
            }
        }
    }
    let _end = End(SHARING.with(|s| s.replace(true)));
    f()
}

/// What a raw's colour fits gave at its decode ([`decode_fits`]).
pub(super) struct Fits {
    pub(super) xy: Xy,
    pub(super) t: CameraTransform,
    pub(super) look: Option<CameraLook>,
    pub(super) matched: Option<CameraMatch>,
    pub(super) lens: Option<lightcraft_develop::EmbeddedLens>,
    /// `raw.color` after [`starting_colour`] filled in the model's measured matrices (`None`: it did not).
    pub(super) color: Option<ColorData>,
}

/// Raws' [`Fits`] by file ([`fingerprint`]) and decoded size (a linear raw binned while it is decoded is smaller and
/// fits on other samples), at most this many.
const FITS_KEPT: usize = 64;

/// Keyed by the file, the decoded size, the camera and lens profiles in use ([`crate::camera_profiles::cache_key`]: they
/// feed the fits) and the lens inputs of the decode ([`lens_key`]).
type FitsCache = lightcraft_preview::Lru<(lightcraft_preview::Hash128, usize, usize, u64, u64, u64), std::sync::Arc<Fits>>;

/// The lens inputs [`decode_fits`] depends on beyond the file: the warp its camera applied to the JPEG and the lens
/// correction it is given. Without them a decode given a database profile kept fits a decode without one then read
/// back, the profile's lens in place of the vignetting it would have measured (#385).
pub(super) fn lens_key(geometry: Option<&LensGeometry>, lens: Option<&lightcraft_develop::EmbeddedLens>) -> u64 {
    let mut h = lightcraft_preview::Hasher128::new();
    h.u64(u64::from(geometry.is_some()));
    for v in geometry.iter().flat_map(|g| g.k.iter().chain(&g.center)) {
        h.u64(v.to_bits());
    }
    h.u64(u64::from(lens.is_some()));
    if let Some(l) = lens {
        h.update(&serde_json::to_vec(l).unwrap_or_default());
    }
    h.finish().0 as u64
}

/// The [`decode_fits`] key of an imported camera profile's colour model (never 0, the file's own colour).
pub(crate) fn colour_key(color: &lightcraft_raw::ColorData) -> u64 {
    let mut h = lightcraft_preview::Hasher128::new();
    h.update(&serde_json::to_vec(color).unwrap_or_default());
    (h.finish().0 as u64).max(1)
}

pub(super) fn fits_cache() -> &'static std::sync::Mutex<FitsCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<FitsCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(lightcraft_preview::Lru::new(FITS_KEPT)))
}

/// Forget the kept [`Fits`] (`Session::release_memory`).
pub(crate) fn forget_fits() {
    fits_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
}

/// A file told apart from others cheaply: its length, first 64 KiB (the tags) and 64 blocks of 4 KiB spread evenly
/// to its end (0.1 ms for a 23 MB CR3 on an M1 Max, where hashing it all takes 8 ms).
pub(super) fn fingerprint(bytes: &[u8]) -> lightcraft_preview::Hash128 {
    const BLOCK: usize = 4096;
    const BLOCKS: usize = 64;
    let mut h = lightcraft_preview::Hasher128::new();
    h.u64(bytes.len() as u64).update(bytes.get(..65536).unwrap_or(bytes));
    let span = bytes.len().saturating_sub(BLOCK) as u128;
    for i in 0..=BLOCKS as u128 {
        let at = usize::try_from(span * i / BLOCKS as u128).unwrap_or(0);
        h.update(bytes.get(at..at.saturating_add(BLOCK).min(bytes.len())).unwrap_or_default());
    }
    h.finish()
}

/// A raw decode's colour fits: [`starting_colour`] (which may fill the model's measured matrices into `raw.color`)
/// and, for a raw without lens data of its own (`lens`, the file's or the lens database's), [`jpeg_vignetting`], with
/// their proxies built once ([`sharing_proxies`]). Kept per file: a photo is decoded again at each level (thumbnail,
/// preview, full size for zoom and export, and after its decoded source is evicted), and these fits were ~45 % of a
/// CR3's preview decode. They depend only on the file, the decoded raw, the camera and lens profiles (read again when
/// one is saved or the profile database changes) and the lens inputs given here, all of which the key follows,
/// so a kept result is what fitting again gives. `colour` tells an imported camera profile that replaced the file's
/// colour model in `raw` apart ([`colour_key`]; 0: the file's own). Returns the as-shot white, the camera transform, the
/// look, the Camera Matching profile and the lens correction.
pub(crate) fn decode_fits(
    raw: &mut RawImage,
    bytes: &[u8],
    lens_geometry: Option<&LensGeometry>,
    lens: Option<lightcraft_develop::EmbeddedLens>,
    colour: u64,
) -> (Xy, CameraTransform, Option<CameraLook>, Option<CameraMatch>, Option<lightcraft_develop::EmbeddedLens>) {
    let lens_inputs = lens_key(lens_geometry, lens.as_ref());
    let key = (fingerprint(bytes), raw.width, raw.height, crate::camera_profiles::cache_key(), lens_inputs, colour);
    let kept = fits_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&key).cloned();
    let fits = match kept {
        Some(fits) => {
            if let Some(color) = &fits.color {
                raw.color = color.clone();
            }
            fits
        }
        None => {
            let had_matrix = lightcraft_raw::color::has_matrix(&raw.color);
            // (a DNG an import made of a camera's raw brings the raw's own)
            let kept = if colour == 0 { super::kept::kept_fits(raw, bytes, lens_inputs) } else { None };
            let fits = kept.unwrap_or_else(|| {
                sharing_proxies(|| {
                    let (xy, t, look, matched) = starting_colour(raw, bytes, lens_geometry, lens.as_ref());
                    // (a ProRAW's Camera Matching: the colour of its own processed preview)
                    let matched = matched.or_else(|| super::look_fit::preview_colour_match(raw, bytes, &t));
                    let lens = lens.or_else(|| jpeg_vignetting(raw, bytes, &t));
                    let filled = !had_matrix && lightcraft_raw::color::has_matrix(&raw.color);
                    Fits { xy, t, look, matched, lens, color: filled.then(|| raw.color.clone()) }
                })
            });
            let fits = std::sync::Arc::new(fits);
            fits_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key, fits.clone(), 1);
            fits
        }
    };
    (fits.xy, fits.t, fits.look.clone(), fits.matched.clone(), fits.lens)
}

/// [`proxies`]' transform-free part for `raw` and its file `bytes` (see [`ProxyBase`]); shared within a
/// [`sharing_proxies`] scope.
fn proxy_base(raw: &RawImage, bytes: &[u8], edge: u32) -> Option<std::rc::Rc<ProxyBase>> {
    // (one decode's raw and bytes: the scope ends with the decode, so an address can't stand for another file)
    let key = (bytes.as_ptr() as usize, bytes.len(), edge, raw.width, raw.height);
    let sharing = SHARING.with(std::cell::Cell::get);
    if sharing && let Some(b) = PROXY_BASE.with(|b| b.borrow().clone()).filter(|b| b.key == key) {
        return Some(b);
    }
    let decoded = crate::files::decode_raw_preview(
        bytes,
        lightcraft_codecs::DecodeOptions { max_size: Some((edge, edge)), max_pixels: FIT_PREVIEW_MAX_PIXELS, half: false },
        None,
    );
    if decoded.is_none() && lightcraft_pipeline::profiling() {
        eprintln!("[profile] camera look: the embedded preview does not decode");
    }
    let decoded = decoded?;
    let source_long = decoded.source_width.max(decoded.source_height) as usize;
    let crop = raw.crop.clipped(raw.active_area.width, raw.active_area.height);
    let k = proxy_bin(&crop, edge);
    let sensor = sensor_proxy(raw, k, edge as usize).map(|s| {
        let clipped = clip_mask(&s);
        (k, s, clipped)
    });
    let jpeg_space = match decoded.space.origin {
        lightcraft_codecs::SpaceOrigin::Container | lightcraft_codecs::SpaceOrigin::IccMatrixTrc => decoded.space.named,
        _ => None,
    };
    let base = std::rc::Rc::new(ProxyBase { key, reference: decoded.into_working(), jpeg_space, source_long, sensor });
    if sharing {
        PROXY_BASE.with(|b| *b.borrow_mut() = Some(base.clone()));
    }
    Some(base)
}

/// The binning factor of the sensor proxy for a crop of `crop` at `edge` px: fixed and bounded, so the selected
/// look cannot depend on thumbnail/export resolution.
fn proxy_bin(crop: &lightcraft_raw::Rect, edge: u32) -> usize {
    (crop.width.max(crop.height).div_ceil(edge as usize).max(2)).div_ceil(2) * 2
}

/// [`proxies`] against `reference`, the camera JPEG or another render of the photo in the sensor's orientation (linear
/// Rec.2020).
pub(super) fn proxies_from(
    raw: &RawImage,
    reference: Rgb32f,
    transform: &CameraTransform,
    size: usize,
    lens: Option<&LensGeometry>,
) -> Option<(Rgb32f, Rgb32f, Vec<bool>)> {
    proxies_with(raw, reference, None, transform, size, lens, ProxyLens::PerFile(None))
        .map(|(sensor, reference, clipped, _)| (sensor, reference, clipped))
}

/// [`proxies_from`], with the sensor proxy, its clip mask and binning factor already made when `sensor` has them, and
/// `profile`'s vignetting correction applied to the sensor ([`proxies`]), and the mapping from the selected proxy to its
/// oriented sensor ([`framed_proxies`]).
fn proxies_with<'a>(
    raw: &RawImage,
    mut reference: Rgb32f,
    sensor: Option<(usize, Rgb32f, Rgb32f)>,
    transform: &CameraTransform,
    size: usize,
    lens: Option<&LensGeometry>,
    profile: ProxyLens<'a>,
) -> Option<(Rgb32f, Rgb32f, Vec<bool>, ProxyFrame<'a>)> {
    let edge = (2 * size).max(384) as u32;
    let (a, crop) = (raw.active_area, raw.crop.clipped(raw.active_area.width, raw.active_area.height));
    if crop.width == 0 || crop.height == 0 || reference.width == 0 || reference.height == 0 {
        return None;
    }
    let matches = |w: usize, h: usize, rw: usize, rh: usize| (rw as f64 / rh as f64 / (w as f64 / h as f64) - 1.0).abs() <= 0.02;
    if !matches(crop.width, crop.height, reference.width, reference.height) {
        // Panasonic previews show the whole active area while the default crop is the in-camera aspect ratio
        if !matches(a.width, a.height, reference.width, reference.height) {
            if lightcraft_pipeline::profiling() {
                eprintln!(
                    "[profile] camera look: preview {}×{} and sensor crop {}×{} (active area {}×{}) differ in shape",
                    reference.width, reference.height, crop.width, crop.height, a.width, a.height
                );
            }
            return None;
        }
        let (sx, sy) = (reference.width as f64 / a.width as f64, reference.height as f64 / a.height as f64);
        let (x, y) = ((crop.x as f64 * sx).round() as usize, (crop.y as f64 * sy).round() as usize);
        let (w, h) = ((crop.width as f64 * sx).round() as usize, (crop.height as f64 * sy).round() as usize);
        if w < 16 || h < 16 || x + w > reference.width || y + h > reference.height {
            return None;
        }
        reference = reference.into_crop(x, y, w, h);
    }
    // Fixed, bounded proxy: the selected look cannot depend on thumbnail/export resolution.
    let (k, mut sensor, mut clipped) = match sensor {
        Some(made) => made,
        None => {
            let k = proxy_bin(&crop, edge);
            let Some(s) = sensor_proxy(raw, k, edge as usize) else {
                if lightcraft_pipeline::profiling() {
                    eprintln!("[profile] camera look: no binned sensor proxy");
                }
                return None;
            };
            let c = clip_mask(&s);
            (k, s, c)
        }
    };
    let mut frame = ProxyFrame::new(raw.orientation);
    let embedded = match profile {
        ProxyLens::PerFile(lens) | ProxyLens::Pooled(lens) => lens,
    };
    let cr3_pool = raw.format == RawFormat::Cr3 && matches!(profile, ProxyLens::Pooled(_));
    // A database describes the lens; only the share of its shading correction visible in the JPEG
    // belongs in the fit. File-owned corrections describe what the camera applied to this image.
    let database_vignette = embedded.filter(|e| e.source.from_database() && lens.is_none()).and_then(|e| e.vignette);
    if !cr3_pool && database_vignette.is_none() {
        correct_vignetting(&mut sensor, embedded, raw.orientation);
    }
    // The camera may have corrected its JPEG with the lens warp the file carries (Nikon Z lenses always, at up to 9 %
    // zoom; other cameras when their correction setting is on): the sensor moved into that geometry is a candidate,
    // kept below when it lines up with the JPEG better than the uncorrected one.
    // (a DNG's proxy has its `OpcodeList3` applied already)
    let warped = lens
        .filter(|_| raw.format != RawFormat::Cr3 && raw.opcodes.list3.is_empty())
        .and_then(|l| Some((into_lens_geometry(&sensor, raw, k, l)?, into_lens_geometry(&clipped, raw, k, l)?)));
    let gain = 2f32.powf(transform.baseline_exposure as f32);
    let to_working = |p: [f32; 3]| transform.matrix.apply_f32(std::array::from_fn(|i| p[i] * transform.wb[i] * gain));
    // External profiles describe the developed default crop, unlike OpcodeList3's active-area warp.
    // For non-CR3 files a database warp may compete with the uncorrected sensor only in the absence
    // of an in-file warp. CR3 also compares its proposal against the framing-only fallback below.
    let aligned_external = embedded
        .filter(|correction| {
            raw.format != RawFormat::Cr3
                && file_local_look(raw.format)
                && transform.matrix_is_fallback
                && lens.is_none()
                && correction.source.from_database()
                && correction.warp.is_some()
        })
        .and_then(|correction| {
            let mut working = sensor.clone();
            working.map_in_place(to_working);
            align_profile_geometry(&working, &clipped, &reference, correction, raw.orientation)
        });
    let external_applied = aligned_external.is_some();
    if let Some((aligned, mask)) = aligned_external {
        sensor = aligned;
        clipped = mask;
    }
    if raw.format == RawFormat::Cr3 {
        // Orient the camera JPEG and the sensor identically before collecting pixel correspondences.
        let correction = embedded.filter(|correction| transform.matrix_is_fallback && lens.is_none() && correction.warp.is_some());
        // A pooled fit historically used an unshaded framing fallback. Apply database shading
        // only to the proposed sensor, at the source position before orientation and the warp.
        let pooled_candidate = correction.filter(|c| cr3_pool && c.vignette.is_some()).map(|correction| {
            let mut candidate = sensor.clone();
            correct_vignetting(&mut candidate, Some(correction), raw.orientation);
            let mut candidate = candidate.into_oriented(raw.orientation);
            candidate.map_in_place(to_working);
            candidate
        });
        sensor = sensor.into_oriented(raw.orientation);
        clipped = clipped.into_oriented(raw.orientation);
        reference = reference.into_oriented(raw.orientation);
        sensor.map_in_place(to_working);
        (sensor, clipped, frame) = align_cr3_geometry(sensor, clipped, &reference, correction, pooled_candidate.as_ref());
    }
    let mut sensor = fit(&sensor, size, size, Filter::Box);
    let mut reference_small = reference_at(&reference, &sensor);
    if let Some((warped, warped_clipped)) = warped {
        let candidate = fit(&warped, size, size, Filter::Box);
        let candidate_reference = reference_at(&reference, &candidate);
        if alignment(&candidate, &candidate_reference) > alignment(&sensor, &reference_small) {
            (sensor, reference_small, clipped) = (candidate, candidate_reference, warped_clipped);
        }
    }
    let reference = reference_small;
    // A proxy pixel is clipped when any sample it averages is (outside the CR3 framing the mask is
    // NaN: those pixels are left out of the pairs anyway). Resized to exactly the proxy's size, like
    // the reference, so the mask pairs pixel for pixel.
    let clipped = clipped_pixels(&clipped, &sensor);
    if raw.format != RawFormat::Cr3 && !external_applied {
        sensor.map_in_place(to_working);
    }
    if let Some(vignette) = database_vignette.filter(|_| !external_applied && !cr3_pool) {
        database_vignetting(&mut sensor, &reference, &clipped, &vignette, frame);
    }
    Some((sensor, reference, clipped, frame))
}

fn clipped_pixels(mask: &Rgb32f, sensor: &Rgb32f) -> Vec<bool> {
    resize(mask, sensor.width, sensor.height, Filter::Box).data.iter().map(|p| p[0] > 0.0).collect()
}

/// The camera JPEG at exactly the sensor proxy's size, so the two pair pixel for pixel. Fitting it
/// into the proxy's box instead keeps its own aspect, which can round a pixel short: an ILCE-7RM4's
/// 1616×1080 preview, decoded at 384×257, fits a 192×128 proxy as 191×128, and `collect_pairs`
/// then rejected every file `lightcraft-cli calibrate` was given. `proxies` has already checked
/// that the aspects agree within 2 %.
pub(super) fn reference_at(reference: &Rgb32f, sensor: &Rgb32f) -> Rgb32f {
    resize(reference, sensor.width, sensor.height, Filter::Box)
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Cr3Framing {
    pub(super) scale: f32,
    /// Translation as a fraction of the oriented frame's width and height.
    pub(super) offset: [f32; 2],
}

impl Cr3Framing {
    pub(super) const IDENTITY: Self = Self { scale: 1.0, offset: [0.0; 2] };

    pub(super) fn source(self, x: f32, y: f32, w: usize, h: usize) -> (f32, f32) {
        let (w, h) = (w as f32, h as f32);
        ((x - w * 0.5) * self.scale + w * (0.5 + self.offset[0]), (y - h * 0.5) * self.scale + h * (0.5 + self.offset[1]))
    }
}

/// Register the JPEG's remaining framing on a fixed proxy. Edge directions survive different
/// white balance and monotone camera tone; no target RGB values train this three-parameter fit.
/// A separate third of the edges must confirm a substantial improvement and a close match.
/// A weak, flat or unrelated preview leaves the sensor framing unchanged.
pub(super) fn estimate_cr3_framing(sensor: &Rgb32f, reference: &Rgb32f) -> Option<Cr3Framing> {
    estimate_framing_against(sensor, reference, None, None)
}

#[cfg(test)]
thread_local! {
    static FRAMING_SEARCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LAST_GEOMETRY_SCORES: std::cell::Cell<Option<[f64; 4]>> = const { std::cell::Cell::new(None) };
    static LAST_FRAMED_SCORES: std::cell::Cell<Option<[f64; 4]>> = const { std::cell::Cell::new(None) };
}

/// Read and reset this thread's framing-search budget, independent of elapsed time.
#[cfg(test)]
pub(super) fn take_framing_search_count() -> usize {
    FRAMING_SEARCHES.replace(0)
}

/// Return this test thread's last `[train_before, train_after, held_before, held_after]`
/// scores against the original sensor geometry.
#[cfg(test)]
pub(super) fn geometry_gate_scores() -> Option<[f64; 4]> {
    LAST_GEOMETRY_SCORES.get()
}

/// Return this test thread's last `[train_before, train_after, held_before, held_after]`
/// scores comparing the CR3 proposal with the established framing fallback.
#[cfg(test)]
pub(super) fn geometry_framed_scores() -> Option<[f64; 4]> {
    LAST_FRAMED_SCORES.get()
}

/// Judge a proposed lens warp and bounded framing against the original sensor on fixed
/// training and independent held-out edges. Lens-only correction may be sufficient.
fn estimate_framing_against(sensor: &Rgb32f, reference: &Rgb32f, original: Option<&Rgb32f>, framed: Option<&Rgb32f>) -> Option<Cr3Framing> {
    #[cfg(test)]
    {
        FRAMING_SEARCHES.set(FRAMING_SEARCHES.get() + 1);
        LAST_GEOMETRY_SCORES.set(None);
        LAST_FRAMED_SCORES.set(None);
    }
    if sensor.width.checked_mul(sensor.height)? != sensor.data.len() || reference.width.checked_mul(reference.height)? != reference.data.len() {
        return None;
    }
    let proposal = original.is_some();
    let original = original.unwrap_or(sensor);
    let sensor = fit(sensor, PROXY, PROXY, Filter::Box);
    let (w, h) = (sensor.width, sensor.height);
    if w < 16 || h < 16 {
        return None;
    }
    let reference = fit(reference, w, h, Filter::Box);
    if (reference.width, reference.height) != (w, h) {
        return None;
    }
    let original = fit(original, PROXY, PROXY, Filter::Box);
    if (original.width, original.height) != (w, h) || original.data.len() != sensor.data.len() {
        return None;
    }
    let framed = framed.map(|image| fit(image, PROXY, PROXY, Filter::Box));
    if framed.as_ref().is_some_and(|image| (image.width, image.height) != (w, h) || image.data.len() != sensor.data.len()) {
        return None;
    }
    let mut framed_gradients = framed.as_ref().map(|_| Rgb32f::new(w, h));
    let mut gradients = Rgb32f::new(w, h);
    let mut original_gradients = Rgb32f::new(w, h);
    let mut edges = Vec::new();
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let derivative = |image: &Rgb32f| {
                [
                    luminance_2020(image.data[y * w + x + 1]) - luminance_2020(image.data[y * w + x - 1]),
                    luminance_2020(image.data[(y + 1) * w + x]) - luminance_2020(image.data[(y - 1) * w + x]),
                ]
            };
            let d = derivative(&sensor);
            gradients.data[y * w + x] = [d[0], d[1], 0.0];
            let d = derivative(&original);
            original_gradients.data[y * w + x] = [d[0], d[1], 0.0];
            if let (Some(image), Some(gradients)) = (&framed, &mut framed_gradients) {
                let d = derivative(image);
                gradients.data[y * w + x] = [d[0], d[1], 0.0];
            }
            let d = derivative(&reference);
            let magnitude = d[0].hypot(d[1]);
            let value = luminance_2020(reference.data[y * w + x]);
            if (0.02..0.9).contains(&value) && magnitude.is_finite() && magnitude > 0.03 {
                edges.push((x as f32 + 0.5, y as f32 + 0.5, d, magnitude, (x * 17 + y * 11) % 3 == 0));
            }
        }
    }
    if edges.len() < 192 {
        return None;
    }
    let score = |gradients: &Rgb32f, framing: Cr3Framing, held_out: bool, support: Option<(&Rgb32f, Cr3Framing)>| -> Option<f64> {
        let (mut agreement, mut weight, mut valid, mut total) = (0.0, 0.0, 0usize, 0usize);
        for &(x, y, target, magnitude, holdout) in &edges {
            if holdout != held_out {
                continue;
            }
            total += 1;
            let (sx, sy) = framing.source(x, y, w, h);
            if sx < 1.5 || sy < 1.5 || sx > w as f32 - 1.5 || sy > h as f32 - 1.5 {
                continue;
            }
            let sample = gradients.sample_bilinear(sx, sy);
            let length = sample[0].hypot(sample[1]);
            if !length.is_finite() || length <= 0.01 {
                continue;
            }
            // Pairwise comparisons use exactly the same valid edges on both sides,
            // including the same reference weights.
            if let Some((other, map)) = support {
                let (ox, oy) = map.source(x, y, w, h);
                if ox < 1.5 || oy < 1.5 || ox > w as f32 - 1.5 || oy > h as f32 - 1.5 {
                    continue;
                }
                let p = other.sample_bilinear(ox, oy);
                let length = p[0].hypot(p[1]);
                if !length.is_finite() || length <= 0.01 {
                    continue;
                }
            }
            let k = f64::from(magnitude.min(0.25));
            agreement += k * f64::from((sample[0] * target[0] + sample[1] * target[1]) / (length * magnitude));
            weight += k;
            valid += 1;
        }
        (valid >= 64 && valid * 5 >= total * 4 && weight > 0.0).then_some(agreement / weight)
    };
    // Only profile proposals use common-support improvement during candidate selection.
    // The public CR3 framing fallback retains its original independent-support search.
    let before = score(&original_gradients, Cr3Framing::IDENTITY, false, None)?;
    let training = |framing| -> Option<(f64, f64)> {
        let after = score(&gradients, framing, false, proposal.then_some((&original_gradients, Cr3Framing::IDENTITY)))?;
        if proposal && after < 0.9 {
            return None;
        }
        let before = if proposal { score(&original_gradients, Cr3Framing::IDENTITY, false, Some((&gradients, framing)))? } else { before };
        (!proposal || after >= before + 0.04).then_some((before, after))
    };
    let initial = training(Cr3Framing::IDENTITY);
    let mut best = (initial.map_or(-1.0, |v| v.1), Cr3Framing::IDENTITY, initial.map_or(before, |v| v.0));
    // At most 10% zoom and two proxy pixels of translation; a coarse search followed by one
    // local refinement prevents unbounded optimisation on the photograph's contents.
    for s in -10..=10 {
        for tx in -4..=4 {
            for ty in -4..=4 {
                let framing = Cr3Framing { scale: 1.0 + s as f32 * 0.01, offset: [tx as f32 * 0.5 / w as f32, ty as f32 * 0.5 / h as f32] };
                if let Some((before, value)) = training(framing)
                    && value > best.0
                {
                    best = (value, framing, before);
                }
            }
        }
    }
    let coarse = best.1;
    for s in -5..=5 {
        for tx in -4..=4 {
            for ty in -4..=4 {
                let framing = Cr3Framing {
                    scale: coarse.scale + s as f32 * 0.002,
                    offset: [coarse.offset[0] + tx as f32 * 0.125 / w as f32, coarse.offset[1] + ty as f32 * 0.125 / h as f32],
                };
                if !(0.9..=1.1).contains(&framing.scale) || framing.offset[0].abs() > 2.0 / w as f32 || framing.offset[1].abs() > 2.0 / h as f32 {
                    continue;
                }
                if let Some((before, value)) = training(framing)
                    && value > best.0
                {
                    best = (value, framing, before);
                }
            }
        }
    }
    if proposal && best.0 < 0.9 {
        return None;
    }
    let (held_before, held_after) = (
        score(&original_gradients, Cr3Framing::IDENTITY, true, proposal.then_some((&gradients, best.1)))?,
        score(&gradients, best.1, true, proposal.then_some((&original_gradients, Cr3Framing::IDENTITY)))?,
    );
    #[cfg(test)]
    if proposal {
        LAST_GEOMETRY_SCORES.set(Some([best.2, best.0, held_before, held_after]));
    }
    if best.0 < 0.9 || best.0 < best.2 + 0.04 || held_after < 0.9 || held_after < held_before + 0.04 {
        return None;
    }
    if let Some(framed) = &framed_gradients {
        let before = score(framed, Cr3Framing::IDENTITY, false, Some((&gradients, best.1)))?;
        let after = score(&gradients, best.1, false, Some((framed, Cr3Framing::IDENTITY)))?;
        let held_before = score(framed, Cr3Framing::IDENTITY, true, Some((&gradients, best.1)))?;
        let held_after = score(&gradients, best.1, true, Some((framed, Cr3Framing::IDENTITY)))?;
        #[cfg(test)]
        LAST_FRAMED_SCORES.set(Some([before, after, held_before, held_after]));
        if after < before || held_after < held_before {
            return None;
        }
    }
    if lightcraft_pipeline::profiling() {
        eprintln!("[profile] camera JPEG framing {:?}, held-out edge agreement {held_before:.4} -> {held_after:.4}", best.1);
    }
    Some(best.1)
}

/// Exercise the proposal gate independently of lens-map construction in regressions.
#[cfg(test)]
pub(super) fn estimate_profile_framing(candidate: &Rgb32f, reference: &Rgb32f, original: &Rgb32f) -> Option<Cr3Framing> {
    estimate_framing_against(candidate, reference, Some(original), None)
}

/// Choose CR3 correspondence without copying the unregistered sensor or mask. The
/// unwarped fallback and warped proposal need separate searches: their pixels and
/// support rules differ, and the proposal must preserve the accepted fallback.
pub(super) fn align_cr3_geometry<'a>(
    sensor: Rgb32f,
    clipped: Rgb32f,
    reference: &Rgb32f,
    correction: Option<&'a lightcraft_develop::EmbeddedLens>,
    candidate_sensor: Option<&Rgb32f>,
) -> (Rgb32f, Rgb32f, ProxyFrame<'a>) {
    // The pooled proposal may include database shading. Its framing-only competitor
    // must use the original sensor, exactly as it will be returned if the warp loses.
    let framing = estimate_cr3_framing(&sensor, reference);
    let fallback = framing.map(|framing| apply_cr3_framing(&sensor, framing));
    let source = candidate_sensor.unwrap_or(&sensor);
    let orientation = lightcraft_geom::Orientation::Normal;
    if let Some(lens) = correction
        && let Some((aligned, mask, framing)) =
            align_profile_geometry_against(source, &clipped, reference, lens, orientation, Some(fallback.as_ref().unwrap_or(&sensor)))
    {
        return (aligned, mask, ProxyFrame { orientation, framing: Some(framing), lens: Some(lens) });
    }
    // The mask is needed only if the fallback wins; when no framing is accepted,
    // return both original allocations unchanged.
    let clipped = if let Some(framing) = framing { apply_cr3_framing(&clipped, framing) } else { clipped };
    (fallback.unwrap_or(sensor), clipped, ProxyFrame { orientation, framing, lens: None })
}

/// Move one image to the accepted camera framing, preserving invalid border samples.
fn apply_cr3_framing(image: &Rgb32f, framing: Cr3Framing) -> Rgb32f {
    let (w, h) = (image.width, image.height);
    let mut aligned = Rgb32f::new(w, h);
    for (i, pixel) in aligned.data.iter_mut().enumerate() {
        let (x, y) = framing.source((i % w) as f32 + 0.5, (i / w) as f32 + 0.5, w, h);
        *pixel = if x >= 0.5 && y >= 0.5 && x <= w as f32 - 0.5 && y <= h as f32 - 0.5 { image.sample_bilinear(x, y) } else { [f32::NAN; 3] };
    }
    aligned
}

/// Resample a correspondence image with a common source map. Nonfinite/outside coordinates
/// become NaN so they cannot contribute colour or tone training pairs. A nonnegative clip mask
/// uses the same bilinear map: any clipped contributing sample remains strictly positive.
pub(super) fn resample_correspondence(
    image: &Rgb32f,
    source: impl Fn(f64, f64) -> lightcraft_geom::Point,
    sample: fn(&Rgb32f, f64, f64) -> [f32; 3],
) -> Rgb32f {
    let (w, h) = (image.width, image.height);
    let mut out = Rgb32f::new(w, h);
    if w == 0 || h == 0 {
        return out;
    }
    for (i, pixel) in out.data.iter_mut().enumerate() {
        let p = source((i % w) as f64 + 0.5, (i / w) as f64 + 0.5);
        *pixel = if p.x.is_finite() && p.y.is_finite() && p.x >= 0.5 && p.y >= 0.5 && p.x <= w as f64 - 0.5 && p.y <= h as f64 - 0.5 {
            sample(image, p.x, p.y)
        } else {
            [f32::NAN; 3]
        };
    }
    out
}

/// Bilinear interpolation at the established non-CR3 proxy's f32 precision.
/// At an exact coordinate the two bounds coincide. An invalid neighbour with zero weight
/// must not turn a usable training pixel or its clip mask into NaN.
pub(super) fn sample_correspondence(image: &Rgb32f, x: f64, y: f64) -> [f32; 3] {
    let (x, y) = (x as f32 - 0.5, y as f32 - 0.5);
    let row = |y| -> [f32; 3] {
        let left = image.get(x.floor() as usize, y);
        let right = image.get(x.ceil() as usize, y);
        std::array::from_fn(|i| left[i] + (right[i] - left[i]) * x.fract())
    };
    let top = row(y.floor() as usize);
    let bottom = row(y.ceil() as usize);
    std::array::from_fn(|i| top[i] + (bottom[i] - top[i]) * y.fract())
}

/// Two-stage CR3 registration keeps f64 source coordinates so a positive neighbour weight survives near pixel centres.
pub(super) fn sample_cr3_correspondence(image: &Rgb32f, x: f64, y: f64) -> [f32; 3] {
    let (x, y) = (x - 0.5, y - 0.5);
    let blend = |a: [f32; 3], b: [f32; 3], t: f64| std::array::from_fn(|i| (f64::from(a[i]) * (1.0 - t) + f64::from(b[i]) * t) as f32);
    // The first warp can leave a NaN border. Read a neighbour only when it contributes.
    let (x0, y0) = (x.floor() as usize, y.floor() as usize);
    let row = |y| {
        let left = image.get(x0, y);
        if x.fract() == 0.0 { left } else { blend(left, image.get(x0 + 1, y), x.fract()) }
    };
    let top = row(y0);
    if y.fract() == 0.0 { top } else { blend(top, row(y0 + 1), y.fract()) }
}

/// A resolved profile is a proposal for camera-JPEG geometry, never an instruction to change
/// the rendered RAW's optics. The lens is already relative to the oriented default crop;
/// re-express it in this un-oriented sensor proxy's frame before using its green-plane warp.
/// Candidate and original are judged on the same fixed edges, with independent held-out edges.
pub(super) fn align_profile_geometry(
    sensor: &Rgb32f,
    clipped: &Rgb32f,
    reference: &Rgb32f,
    correction: &lightcraft_develop::EmbeddedLens,
    orientation: lightcraft_geom::Orientation,
) -> Option<(Rgb32f, Rgb32f)> {
    align_profile_geometry_against(sensor, clipped, reference, correction, orientation, None).map(|(sensor, mask, _)| (sensor, mask))
}

/// Propose lens geometry plus bounded framing and require the original training/held-out gates.
/// When supplied, the framed CR3 baseline must also be preserved or improved on both splits.
fn align_profile_geometry_against(
    sensor: &Rgb32f,
    clipped: &Rgb32f,
    reference: &Rgb32f,
    correction: &lightcraft_develop::EmbeddedLens,
    orientation: lightcraft_geom::Orientation,
    cr3_baseline: Option<&Rgb32f>,
) -> Option<(Rgb32f, Rgb32f, Cr3Framing)> {
    if correction.warp.is_none() || (sensor.width, sensor.height) != (clipped.width, clipped.height) {
        return None;
    }
    let (w, h) = (sensor.width as f64, sensor.height as f64);
    let (ow, oh) = if orientation.swaps_axes() { (h, w) } else { (w, h) };
    let correction = lightcraft_pipeline::optics::reorient_lens(correction, orientation.inverse(), ow, oh);
    let warp = profile_warp(&correction, w, h);
    let source = |x, y| warp.corrected_to_source(lightcraft_geom::Point::new(x, y), 1);
    let sample = if cr3_baseline.is_some() { sample_cr3_correspondence } else { sample_correspondence };
    let candidate = resample_correspondence(sensor, source, sample);
    let framing = estimate_framing_against(&candidate, reference, Some(sensor), cr3_baseline)?;
    let mask = resample_correspondence(clipped, source, sample);
    let frame = |x: f64, y: f64| {
        let (x, y) = framing.source(x as f32, y as f32, sensor.width, sensor.height);
        lightcraft_geom::Point::new(f64::from(x), f64::from(y))
    };
    let mask = resample_correspondence(&mask, frame, sample);
    let aligned = resample_correspondence(&candidate, frame, sample);
    // CR3 shading is handled by the caller on the selected geometry.
    if cr3_baseline.is_some() {
        return Some((aligned, mask, framing));
    }
    let Some(vignette) = correction.vignette.filter(|_| correction.source.from_database()) else {
        return Some((aligned, mask, framing));
    };

    // Estimate shading only after the edges agree. Each gain belongs to the source position reached
    // through both the JPEG framing and the lens warp, in the same sensor frame as the reoriented lens.
    let small = fit(&aligned, PROXY, PROXY, Filter::Box);
    let gains = (0..small.data.len()).map(|i| {
        let x = ((i % small.width) as f64 + 0.5) * w / small.width as f64;
        let y = ((i / small.width) as f64 + 0.5) * h / small.height as f64;
        let framed = frame(x, y);
        lightcraft_pipeline::optics::embedded_vignette_gain(&vignette, source(framed.x, framed.y), w, h)
    });
    let amount = vignetting_amount_from_gains(&small, &reference_at(reference, &small), &clipped_pixels(&mask, &small), gains);
    if amount == 0.0 {
        return Some((aligned, mask, framing));
    }
    // Apply the measured share before interpolation, exactly where the sensor samples came from.
    let mut shaded = sensor.clone();
    apply_vignetting(&mut shaded, &vignette, ProxyFrame::new(lightcraft_geom::Orientation::Normal), amount);
    Some((resample_correspondence(&resample_correspondence(&shaded, source, sample), frame, sample), mask, framing))
}

/// Green-plane mapping from corrected pixels to their sensor positions at this proxy size.
pub(super) fn profile_warp(lens: &lightcraft_develop::EmbeddedLens, w: f64, h: f64) -> lightcraft_pipeline::optics::Warp {
    let mut warp = lightcraft_pipeline::optics::Warp::identity(w, h);
    warp.lens = Some(*lens);
    warp.lens_dist = 1.0;
    warp
}

/// What one photo contributes to a camera profile ([`profile_samples`]), in white-balanced camera RGB.
pub(crate) struct ProfileSamples {
    /// Colour pairs: camera RGB → the camera JPEG's linear Rec.2020 (empty when the photo has too little colour).
    pub colour: Vec<([f64; 3], [f64; 3])>,
    /// Tone samples: camera RGB → the camera JPEG's luminance, dark pixels included (as the photo's own toe fit takes
    /// them, [`fit_tone_with_shadows`](super::pairs::fit_tone_with_shadows)).
    pub tone: Vec<([f64; 3], f64)>,
}

/// A raw's colour and tone samples for a pooled camera profile (`lightcraft-cli calibrate`): white-balanced camera
/// RGB (with the baseline exposure) → its camera JPEG (linear Rec.2020). `None` for formats with their own colour
/// matrices, other files or unusable previews.
pub(crate) fn profile_samples(
    raw: &RawImage,
    bytes: &[u8],
    lens: Option<&LensGeometry>,
    correction: Option<&lightcraft_develop::EmbeddedLens>,
) -> Option<ProfileSamples> {
    if !file_local_look(raw.format) || lightcraft_raw::color::has_matrix(&raw.color) {
        return None;
    }
    let transform = lightcraft_raw::color::camera_transform(raw, lightcraft_raw::color::as_shot_white_xy(raw));
    let (sensor, reference, clipped, _, _) = framed_proxies(raw, bytes, &transform, PROFILE_PROXY, 0.0, lens, ProxyLens::Pooled(correction))?;
    let to_camera = transform.matrix.inverse()?;
    // clipped sensor pixels don't record the scene's colour (see `fit_look`)
    let sensor = without_clipped(&sensor, &clipped).unwrap_or(sensor);
    samples_from_proxies(&sensor, &reference, &to_camera)
}

/// [`profile_samples`] from a raw's sensor proxy (clipped pixels left out) and its camera JPEG's, `to_camera` taking the
/// sensor proxy back to white-balanced camera RGB.
pub(super) fn samples_from_proxies(sensor: &Rgb32f, reference: &Rgb32f, to_camera: &Mat3) -> Option<ProfileSamples> {
    // a black-and-white JPEG went through a monochrome picture style's own mix and curve: nothing for the profile
    if monochrome(reference) {
        return None;
    }
    // a dark or colourless photo has no colour pairs but still shows the shadows the pooled curve needs
    let colour = collect_pairs(sensor, reference, 0.05, None, false).map_or_else(Vec::new, |(pairs, _)| pairs);
    let tone: Vec<_> = sensor
        .data
        .iter()
        .zip(&reference.data)
        .filter(|(input, output)| tone_sample(**input, **output))
        .map(|(input, output)| (to_camera.apply(input.map(f64::from)), f64::from(luminance_2020(*output))))
        .collect();
    if colour.is_empty() && tone.is_empty() {
        return None;
    }
    Some(ProfileSamples { colour: colour.into_iter().map(|(x, y)| (to_camera.apply(x), y)).collect(), tone })
}

/// Whether a sensor/JPEG proxy pixel pair can teach the tone curve: every channel above the sensor floor, the JPEG
/// pixel about one 8-bit sRGB code above black (no flat black segment learnt from JPEG compression) and below the
/// highlights (clipped or rolled off).
fn tone_sample(input: [f32; 3], output: [f32; 3]) -> bool {
    input.iter().all(|v| v.is_finite() && *v > 0.0001 && *v < 1.5)
        && output.iter().all(|v| v.is_finite() && *v >= 0.0)
        && (0.0003..0.85).contains(&luminance_2020(output))
}

/// A camera profile's tone curve from the tone samples pooled over its photos, through the profile's `matrix`: one
/// curve for the camera, from shadows that only dark photos show to highlights that only bright ones show. Quantile
/// matching ([`fit_tone`]) pools correctly because every photo went through the same camera curve (picture styles and
/// Active D-Lighting aside, which it averages). Luminance is taken with negative channels kept, as the render feeds
/// the curve (raw decoding keeps them, `files::CameraColourModel`).
pub(crate) fn fit_profile_tone(samples: &[([f64; 3], f64)], matrix: &Mat3) -> Option<CameraTone> {
    fit_tone(samples.iter().map(|(x, y)| (luma(matrix.apply(*x)), *y)).filter(|(x, _)| *x > 0.0).collect())
}

/// `photo`'s tone curve where its JPEG taught it, `pooled`'s past that: from the photo's last knot it fades over
/// 1 EV (`EXTEND_FADE_EV`) from its own level onto the camera's pooled curve, instead of the bounded shoulder
/// ([`CameraTone::apply`]) whose rate comes from the photo's last two knots. A dark photo's curve ends in the shadows,
/// and that shoulder rendered it, pushed back up, 4-7 L* darker than a properly exposed photo of the same scene.
/// `photo` unchanged when the pooled curve doesn't reach on past it.
pub(super) fn extend_tone(photo: &CameraTone, pooled: &CameraTone) -> CameraTone {
    /// EV over which the extension moves from the photo's level onto the pooled curve.
    const EXTEND_FADE_EV: f32 = 1.0;
    /// Knots per EV of the extension.
    const EXTEND_KNOTS_PER_EV: f32 = 3.0;
    let (own, camera) = (photo.knots(), pooled.knots());
    let (end, last) = (own[31], camera[31][0]);
    let span = (last / end[0]).log2();
    if !(span.is_finite() && span > 0.2) {
        return *photo;
    }
    // the photo's own knots, the ones its curve needs least dropped to make room: as many extension knots as keep the
    // curve within `THIN_TOLERANCE` where the JPEG taught it, at least 2, else the photo keeps its curve as it is
    let Some((extra, own)) =
        (2..=((span * EXTEND_KNOTS_PER_EV).round() as usize).clamp(2, 16)).rev().find_map(|extra| thinned_knots(own, 32 - extra).map(|k| (extra, k)))
    else {
        if lightcraft_pipeline::profiling() {
            eprintln!("[profile] camera look: the photo's curve can't make room for the pooled one, kept as fitted");
        }
        return *photo;
    };
    if lightcraft_pipeline::profiling() {
        eprintln!("[profile] camera look: pooled tone curve joined with {extra} knots past the photo's");
    }
    let at_end = pooled.apply(end[0]);
    let ratio = if at_end > 0.0 && end[1] > 0.0 { end[1] / at_end } else { 1.0 };
    let mut knots = [[0.0f32; 2]; 32];
    let kept = 32 - extra;
    for (knot, own) in knots.iter_mut().zip(&own) {
        *knot = *own;
    }
    for k in 1..=extra {
        let ev = span * k as f32 / extra as f32;
        let x = end[0] * ev.exp2();
        let t = (ev / EXTEND_FADE_EV).clamp(0.0, 1.0);
        let w = t * t * (3.0 - 2.0 * t);
        knots[kept + k - 1] = [x, pooled.apply(x) * ratio.powf(1.0 - w)];
    }
    // monotone and below white whatever the two curves do
    let mut floor = 0.0f32;
    for knot in &mut knots {
        knot[1] = knot[1].max(floor).min(0.999);
        floor = knot[1];
    }
    CameraTone::new(knots).and_then(|tone| tone.with_chroma(*photo.chroma())).unwrap_or(*photo)
}

/// Largest change, in gamma-encoded display values (1/2.2), that thinning a photo's curve for [`extend_tone`] may make
/// where its JPEG taught it: one 8-bit code.
pub(super) const THIN_TOLERANCE: f32 = 1.0 / 255.0;

/// `knots` thinned to `keep` (first and last kept), dropping one at a time the knot whose removal changes the curve
/// least (`CameraTone::apply` interpolates linearly, so the change peaks at a dropped knot); `None` when that change
/// would exceed [`THIN_TOLERANCE`].
fn thinned_knots(knots: &[[f32; 2]; 32], keep: usize) -> Option<Vec<[f32; 2]>> {
    let encoded = |v: f32| v.max(0.0).powf(1.0 / 2.2);
    // the change from leaving out every knot strictly between kept indices `a` and `b`
    let gap = |a: usize, b: usize| {
        let ([x0, y0], [x1, y1]) = (knots[a], knots[b]);
        (a + 1..b)
            .map(|i| {
                let [x, y] = knots[i];
                let t = if x1 > x0 { (x - x0) / (x1 - x0) } else { 0.0 };
                (encoded(y0 + t * (y1 - y0)) - encoded(y)).abs()
            })
            .fold(0.0f32, f32::max)
    };
    let mut kept: Vec<usize> = (0..knots.len()).collect();
    while kept.len() > keep.max(2) {
        let (i, change) = (1..kept.len() - 1).map(|i| (i, gap(kept[i - 1], kept[i + 1]))).min_by(|a, b| a.1.total_cmp(&b.1))?;
        if change > THIN_TOLERANCE {
            return None;
        }
        kept.remove(i);
    }
    Some(kept.into_iter().map(|i| knots[i]).collect())
}

/// A camera profile's colour model (matrix from white-balanced camera RGB, hue/saturation table)
/// fitted to pairs pooled from many photos.
pub(crate) fn fit_profile(pairs: &[([f64; 3], [f64; 3])]) -> Option<(Mat3, Option<HsvTable>)> {
    let matrix = fit_matrix(pairs, false)?;
    Some((matrix, fit_hue_sat(pairs, &matrix)))
}

/// A raw's lens-correction warp, as its camera applied it to the embedded JPEG: the first `WarpRectilinear` of
/// `OpcodeList3` (its green plane; the in-file corrections LightCraft reads have no tangential terms). `None` without
/// one, or for a DNG 1.6 `WarpRectilinear2` chain (phone DNGs, which carry colour matrices and are not fitted).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LensGeometry {
    /// `kr0..kr3`: source radius = r * (kr0 + kr1 r^2 + kr2 r^4 + kr3 r^6), r over the farthest corner distance.
    pub(super) k: [f64; 4],
    /// The optical centre, relative to the active area (as the opcode has it).
    pub(super) center: [f64; 2],
}

pub(crate) fn lens_geometry(list3: &[lightcraft_raw::Opcode]) -> Option<LensGeometry> {
    use lightcraft_raw::Opcode;
    let ops: Vec<&Opcode> = lightcraft_raw::opcodes::applied_ops(list3).collect();
    if ops.iter().any(|op| matches!(op, Opcode::WarpRectilinear2 { .. })) {
        return None;
    }
    ops.into_iter().find_map(|op| match op {
        Opcode::WarpRectilinear { planes, center } => {
            let p = planes.get(1).or(planes.first())?;
            let k = [p[0], p[1], p[2], p[3]];
            (k.iter().chain(center).all(|v| v.is_finite()) && (0.0..=1.0).contains(&center[0]) && (0.0..=1.0).contains(&center[1]))
                .then_some(LensGeometry { k, center: *center })
        }
        _ => None,
    })
}

/// How well two same-size proxies line up: the correlation of their high-passed log luminance over the pixels both
/// have (a tone curve or colour change leaves it alone, a geometric offset lowers it). `-1` without enough pixels.
pub(super) fn alignment(a: &Rgb32f, b: &Rgb32f) -> f64 {
    let (w, h) = (a.width, a.height);
    if (b.width, b.height) != (w, h) || w < 3 || h < 3 {
        return -1.0;
    }
    // NaN (outside a lens-warped proxy) stays NaN: `max` would turn it into a black border and a false edge
    let lum = |img: &Rgb32f| {
        img.data.iter().map(|p| luminance_2020(*p)).map(|y| if y.is_nan() { f64::NAN } else { (y.max(1e-4) as f64).ln() }).collect::<Vec<f64>>()
    };
    let high = |l: &[f64]| -> Vec<f64> {
        (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                if x == 0 || y == 0 || x + 1 == w || y + 1 == h {
                    return f64::NAN;
                }
                let around = [i - w - 1, i - w, i - w + 1, i - 1, i + 1, i + w - 1, i + w, i + w + 1];
                l[i] - around.iter().map(|&j| l[j]).sum::<f64>() / 8.0
            })
            .collect()
    };
    let (ha, hb) = (high(&lum(a)), high(&lum(b)));
    let pairs: Vec<(f64, f64)> = ha.into_iter().zip(hb).filter(|(x, y)| x.is_finite() && y.is_finite()).collect();
    if pairs.len() < 64 {
        return -1.0;
    }
    let n = pairs.len() as f64;
    let (ma, mb) = (pairs.iter().map(|p| p.0).sum::<f64>() / n, pairs.iter().map(|p| p.1).sum::<f64>() / n);
    let cov: f64 = pairs.iter().map(|p| (p.0 - ma) * (p.1 - mb)).sum();
    let (va, vb): (f64, f64) = (pairs.iter().map(|p| (p.0 - ma).powi(2)).sum(), pairs.iter().map(|p| (p.1 - mb).powi(2)).sum());
    let r = cov / (va * vb).sqrt().max(1e-12);
    if r.is_finite() { r } else { -1.0 }
}

/// A `k`-binned sensor proxy of `raw` ([`sensor_proxy`]: the default crop, or the active area when the crop is
/// smaller than a block, at `1/k`) moved into the camera JPEG's geometry: each pixel samples the proxy where `lens`
/// maps it, and is NaN where that falls outside the proxy (the pairs leave it out). `None` for a proxy of another
/// size (the demosaiced fallback of linear raws).
pub(super) fn into_lens_geometry(img: &Rgb32f, raw: &RawImage, k: usize, lens: &LensGeometry) -> Option<Rgb32f> {
    let a = raw.active_area;
    let c = raw.crop.clipped(a.width, a.height);
    let c = if c.width < k || c.height < k { lightcraft_raw::Rect::new(0, 0, a.width, a.height) } else { c };
    let (w, h) = (img.width, img.height);
    if k == 0 || w != c.width / k || h != c.height / k || w == 0 || h == 0 || a.width < 2 || a.height < 2 {
        return None;
    }
    let (aw, ah) = (a.width as f64 - 1.0, a.height as f64 - 1.0);
    let (cx, cy) = (lens.center[0] * aw, lens.center[1] * ah);
    let m = [(0.0, 0.0), (aw, 0.0), (0.0, ah), (aw, ah)].iter().map(|&(x, y)| (x - cx).hypot(y - cy)).fold(0.0, f64::max).max(1e-9);
    let [k0, k1, k2, k3] = lens.k;
    let kf = k as f64;
    let (x0, y0) = (c.x as f64, c.y as f64);
    let mut out = Rgb32f::new(w, h);
    for (i, px) in out.data.iter_mut().enumerate() {
        // the proxy pixel's centre in active-area pixel-index coordinates, mapped to the sensor
        let (ox, oy) = (x0 + ((i % w) as f64 + 0.5) * kf - 0.5, y0 + ((i / w) as f64 + 0.5) * kf - 0.5);
        let (dx, dy) = ((ox - cx) / m, (oy - cy) / m);
        let r2 = dx * dx + dy * dy;
        let f = k0 + r2 * (k1 + r2 * (k2 + r2 * k3));
        let (sx, sy) = ((cx + m * dx * f + 0.5 - x0) / kf, (cy + m * dy * f + 0.5 - y0) / kf);
        *px = if sx >= 0.5 && sy >= 0.5 && sx <= w as f64 - 0.5 && sy <= h as f64 - 0.5 {
            img.sample_bilinear(sx as f32, sy as f32)
        } else {
            [f32::NAN; 3]
        };
    }
    Some(out)
}

pub(super) fn sensor_proxy(raw: &RawImage, k: usize, edge: usize) -> Option<Rgb32f> {
    let whole = || Some(fit(&raw.develop(lightcraft_raw::Method::Bilinear).ok()?, edge, edge, Filter::Box));
    // Linear (three-sample) data needs no demosaicing: developed and fitted to `edge`, not binned by `k`
    // (`develop_binned` bins it too, for previews, but a small image would then halve below `edge`).
    if raw.cpp == 3 && raw.cfa.is_none() {
        return whole();
    }
    // A DNG's lens opcodes: applied to plain block means at a quarter of the proxy's binning, then reduced to `edge` as
    // the full-size development they were applied to before was (which held 1.3 GB for a 50 MP mosaic, HB-418; the
    // fitted looks stay within about 0.03). Only an `OpcodeList3` that can't be applied there needs that development.
    if raw.format == RawFormat::Dng && !raw.opcodes.list3.is_empty() {
        let fine = (2..=(k / 4).max(2)).rev().find(|&f| raw.can_bin(f));
        return match fine.map(|f| raw.develop_binned(f, f32::INFINITY)).transpose().ok()?.flatten() {
            Some(img) => Some(fit(&img, edge, edge, Filter::Box)),
            None => whole(),
        };
    }
    raw.develop_binned(k, SENSOR_CLIP).ok()?
}
