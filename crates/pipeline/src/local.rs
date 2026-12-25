//! Scene-linear preparation: white balance + exposure, and the spatial planes the per-pixel stage
//! needs (edge-aware base layer for highlights/shadows, clarity/texture bands, dehaze veil).

use lightcraft_color::cct::{temp_tint_to_xy, wb_matrix, wb_matrix_checked, xy_to_temp_tint};
use lightcraft_color::{REC2020, luminance_2020};
use lightcraft_develop::{DevelopSettings, Process};
use lightcraft_raster::blur::gaussian;
use std::sync::Arc;

use lightcraft_raster::{PixelView, Plane, Rgb32f, par_join};

use crate::geometry::{Frame, ViewWindow};
use crate::{Plan, Prepared, Quality, SourceInfo, for_rows, masks, timed};

/// White balance (relative to the source's as-shot white) and exposure, in place.
pub fn scene_linear_pre(img: &mut Rgb32f, info: &SourceInfo, s: &DevelopSettings) {
    wb_gain(img, info, s, 2f32.powf(s.light.exposure as f32), false);
}

/// White balance only (exposure is applied by the per-pixel stage, see [`crate::Prepared`]).
pub fn white_balance(img: &mut Rgb32f, info: &SourceInfo, s: &DevelopSettings) {
    wb_gain(img, info, s, 1.0, false);
}

/// The white-balance matrix (linear Rec.2020) for the settings, or `None` when the as-shot white is kept
/// ([`balance_for`], which also says what happens to blown highlights).
pub fn wb_matrix_for(info: &SourceInfo, s: &DevelopSettings) -> Option<[[f32; 3]; 3]> {
    balance_for(info, s).map(|b| b.matrix)
}

/// A white balance as the per-pixel step applies it ([`balance_for`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Balance {
    /// On linear Rec.2020.
    pub matrix: [[f32; 3]; 3],
    /// Blown highlights stay white ([`Balance::BLOWN`]): a raw's white in Kelvin.
    pub keeps_white: bool,
}

impl Balance {
    /// Where a pixel is blown: its darkest channel before the white balance, from not at all to wholly (1 is where
    /// the sensor clipped, as the raw is developed). Such a pixel is the sensor's clip, not a colour: the camera
    /// recorded no more in any channel, so a white balance has nothing to tint, and Lightroom, which balances the
    /// sensor's values before it clips them, shows it white at every white (the D70's overcast sky of
    /// `docs/lightroom-preset-fit.md`: a* +0.4 there at 5500 K / +40, +13 here before this).
    pub const BLOWN: [f32; 2] = [0.9, 1.0];

    /// The white balance of one pixel (it may come out negative: the caller floors it).
    #[inline]
    pub fn apply(&self, p: [f32; 3]) -> [f32; 3] {
        let m = &self.matrix;
        let c = [
            m[0][0] * p[0] + m[0][1] * p[1] + m[0][2] * p[2],
            m[1][0] * p[0] + m[1][1] * p[1] + m[1][2] * p[2],
            m[2][0] * p[0] + m[2][1] * p[1] + m[2][2] * p[2],
        ];
        let t = (p[0].min(p[1]).min(p[2]) - Self::BLOWN[0]) / (Self::BLOWN[1] - Self::BLOWN[0]);
        if !(self.keeps_white && t > 0.0) {
            return c;
        }
        let (t, top) = (t.min(1.0), c[0].max(c[1]).max(c[2]));
        c.map(|v| v + (top - v) * t)
    }
}

/// The white balance for the settings, or `None` when the as-shot white is kept.
///
/// A raw source with its camera colour model ([`crate::CameraColor`]) is re-developed for the new white in camera
/// space, as Lightroom does (so a neutral under the chosen white renders neutral and saturated colours move as the
/// camera's matrices say). Any other source is adapted with Bradford from its as-shot white. How bright the result
/// is depends on the scale the white is on:
/// - a white on the relative scale (a rendered photo's, a raw's whose camera has no Kelvin scale, settings written
///   before a raw had one) keeps the luminance of a neutral, as a colour correction of a finished picture does;
/// - a raw's white in Kelvin keeps what the camera's green channel recorded of a grey ([`camera_green`]), as a raw developer
///   does, and blown highlights stay white ([`Balance::BLOWN`]).
pub fn balance_for(info: &SourceInfo, s: &DevelopSettings) -> Option<Balance> {
    let (t, tint) = effective_wb(info, s);
    if (t - info.as_shot_temp).abs() < 1e-6 && (tint - info.as_shot_tint).abs() < 1e-6 {
        return None;
    }
    if let Some(cc) = info.camera_color.as_deref().filter(|_| info.raw && !info.relative_wb)
        && let Some(m) = lightcraft_raw::color::rebalance(&cc.tags, cc.developed_for, temp_tint_to_xy(t, tint))
    {
        return Some(Balance { matrix: m.to_f32(), keeps_white: false });
    }
    let m = if smooth_wb_tint(s) {
        bounded_adaptation(info, s, (t, tint))?
    } else {
        // (from V11 the checked Bradford adaptation: no adaptation for a white with no blue cone response)
        let adapt = if checked_wb(s) { wb_matrix_checked } else { wb_matrix };
        let set = adapt(&REC2020, effective_white(info, s));
        let shot = adapt(&REC2020, temp_tint_to_xy(info.as_shot_temp, info.as_shot_tint));
        set.mul(&shot.inverse().unwrap_or(lightcraft_color::Mat3::IDENTITY))
    };
    let in_kelvin = info.raw && !info.relative_wb && !legacy_wb(info, s);
    let scale = in_kelvin.then(|| camera_green(&m)).flatten().unwrap_or_else(|| {
        // Normalize so neutral luminance is preserved (WB shouldn't change exposure).
        let g = m.apply([1.0, 1.0, 1.0]);
        1.0 / (g[0] * 0.2627 + g[1] * 0.6780 + g[2] * 0.0593)
    });
    // (a converted negative's whites are the film's densest parts, not the sensor's clip)
    let keeps_white = in_kelvin && !crate::negative::active(s);
    Some(Balance { matrix: m.mul(&lightcraft_color::Mat3::diag(scale, scale, scale)).to_f32(), keeps_white })
}

/// Whether `s` uses the checked Bradford white-balance adaptation (process V11 on, upstream's V10:
/// [`lightcraft_color::cct::wb_matrix_checked`]) instead of the legacy matrix (V1 to V9, which stay frozen).
pub fn checked_wb(s: &DevelopSettings) -> bool {
    s.process.process() >= Process::V11
}

/// Whether the Bradford white balance bounds the cone responses before it adapts the white point (process V27 on,
/// upstream's V26): both whites are held toward their untinted whites before a response reaches zero, so a raw at a low
/// Temperature and a high Tint neither turns near black nor jumps between two steps of the slider (#5615).
pub(crate) fn smooth_wb_tint(s: &DevelopSettings) -> bool {
    s.process.process() >= Process::V27
}

/// The bounded Bradford adaptation ([`smooth_wb_tint`]) of a source from its as-shot white to `(temp, tint)`
/// ([`effective_wb`]: presets and a white on the old relative scale are Kelvin values by then). It keeps the luminance
/// of a neutral; [`balance_for`] sets the scale. `None` when the as-shot white is kept.
fn bounded_adaptation(info: &SourceInfo, s: &DevelopSettings, (temp, tint): (f64, f64)) -> Option<lightcraft_color::Mat3> {
    use craft_develop_model::{ProcessVersion, WbMode, WbScale, WhiteBalance};
    let source = craft_develop::local::WbSource {
        raw: info.raw,
        as_shot_temp: info.as_shot_temp,
        as_shot_tint: info.as_shot_tint,
        relative_wb: info.relative_wb,
        legacy_relative_wb: false,
    };
    let settings = craft_develop_model::DevelopSettings {
        process: ProcessVersion(s.process.0),
        wb: WhiteBalance { mode: WbMode::Custom, temp, tint, scale: WbScale::Kelvin },
        ..Default::default()
    };
    let m = craft_develop::local::wb_matrix_for_with_smooth_tint(&source, &settings, None)?;
    Some(lightcraft_color::Mat3(m.map(|row| row.map(f64::from))))
}

/// The green channel of the typical camera (`lightcraft_raw::spectral::generic`: the mean of the measured ones, its
/// daylight matrix), as weights on linear Rec.2020 of a picture developed for its white: they add up to 1.
/// `None` if that camera's matrix cannot be inverted.
pub fn typical_green() -> Option<[f64; 3]> {
    static GREEN: std::sync::OnceLock<Option<[f64; 3]>> = std::sync::OnceLock::new();
    *GREEN.get_or_init(|| {
        let mut tags = lightcraft_raw::ColorData::default();
        lightcraft_raw::spectral::generic(None).fill(&mut tags);
        let to_camera = lightcraft_raw::color::camera_transform_of(&tags, lightcraft_color::D65).matrix.inverse()?;
        to_camera.0.get(1).copied()
    })
}

/// The scale of `adapted` (the Bradford adaptation of a raw from its as-shot white to the chosen one) that keeps what
/// the camera's green channel recorded of a grey.
///
/// A raw developer balances a new white by scaling the sensor's channels, and it holds the one with the smallest
/// gain, which is green under every light a camera meets, so nothing unclipped clips. A warmer white (more red, less
/// blue) then comes out lighter and a cooler one darker: Lightroom's 7500 K is 2 to 4 L* lighter than its As Shot on
/// the six raws of `docs/lightroom-preset-fit.md` and its 4000 K 1 to 2 darker, where keeping the luminance of a
/// neutral moved nothing. So a grey of the picture keeps its green in the typical camera ([`typical_green`]) where
/// the relative scale keeps its luminance: the same normalisation with the camera's weights. The picture's colours
/// stay Bradford's: scaling the typical camera's three channels instead was no closer to Lightroom (same section).
/// `None` when the numbers have nowhere to go; the caller keeps the luminance then.
fn camera_green(adapted: &lightcraft_color::Mat3) -> Option<f64> {
    let (grey, green) = (adapted.apply([1.0; 3]), typical_green()?);
    let kept = green[0] * grey[0] + green[1] * grey[1] + green[2] * grey[2];
    (kept.is_finite() && (0.05..20.0).contains(&kept)).then_some(1.0 / kept)
}

/// Keep the negative half of the sensor noise until the joint colour filter has averaged it.
pub(crate) fn white_balance_for_nr(img: &mut Rgb32f, info: &SourceInfo, s: &DevelopSettings, retain_signed: bool) {
    if retain_signed {
        wb_gain(img, info, s, 1.0, true);
    } else {
        white_balance(img, info, s);
    }
}

/// The colour filter operates on signed samples, but stages after it still take nonnegative RGB.
pub(crate) fn clamp_after_nr(img: &mut Rgb32f) {
    let w = img.width;
    crate::for_rows(&mut img.data, w, |_, row| {
        for p in row {
            *p = p.map(|v| v.max(0.0));
        }
    });
}

/// White balance and a plain gain. A film negative is not converted here: a caller that works on one makes it a positive
/// first ([`crate::negative::apply_in`]).
fn wb_gain(img: &mut Rgb32f, info: &SourceInfo, s: &DevelopSettings, gain: f32, retain_signed: bool) {
    let balance = balance_for(info, s);
    let w = img.width;
    for_rows(&mut img.data, w, |_, row| {
        for p in row.iter_mut() {
            let c = balance.map_or(*p, |b| b.apply(*p));
            *p = if retain_signed { c.map(|v| v * gain) } else { c.map(|v| (v * gain).max(0.0)) };
        }
    });
}

/// The white balance actually in effect (presets resolve to their Kelvin values for raw files; settings written on
/// the relative scale before a raw's camera matrices reached its white balance give the same colour change on the
/// Kelvin scale, see [`legacy_to_kelvin`]).
pub fn effective_wb(info: &SourceInfo, s: &DevelopSettings) -> (f64, f64) {
    use lightcraft_develop::WbMode;
    match s.wb.mode {
        WbMode::AsShot => (info.as_shot_temp, info.as_shot_tint),
        _ if legacy_wb(info, s) => legacy_to_kelvin(s.wb.temp, s.wb.tint, (info.as_shot_temp, info.as_shot_tint)),
        m if info.raw && !info.relative_wb => m.preset().unwrap_or((s.wb.temp, s.wb.tint)),
        _ => (s.wb.temp, s.wb.tint),
    }
}

/// The source white the render adapts from the as-shot white to: [`effective_wb`] as a chromaticity, except that a
/// white balance still on the relative scale is composed exactly ([`legacy_white`]) rather than read back through
/// its rounded Kelvin / tint.
fn effective_white(info: &SourceInfo, s: &DevelopSettings) -> lightcraft_color::Xy {
    if legacy_wb(info, s)
        && s.wb.mode != lightcraft_develop::WbMode::AsShot
        && let Some(xy) = legacy_white(s.wb.temp, s.wb.tint, (info.as_shot_temp, info.as_shot_tint))
    {
        return xy;
    }
    let (t, tint) = effective_wb(info, s);
    temp_tint_to_xy(t, tint)
}

/// Whether `s` holds a white balance written on the relative scale for a source that is edited in Kelvin today.
fn legacy_wb(info: &SourceInfo, s: &DevelopSettings) -> bool {
    info.raw && !info.relative_wb && info.legacy_relative_wb && s.wb.scale == lightcraft_develop::WbScale::Legacy
}

/// The white that renders exactly as `(temp, tint)` did on the relative scale, where 6500 K / 0 meant *as shot* and
/// the source's real as-shot white is `as_shot`.
///
/// The relative render adapted the picture from 6500 K / 0 to `(temp, tint)` (Bradford, [`wb_matrix_for`]); the
/// Kelvin render adapts it from `as_shot` to the result. Bradford adaptations are von Kries scalings in one cone
/// space, so they compose exactly: the new white's cone response is the old target's times the as-shot white's
/// over the old reference's, and the two renders give the same matrix (up to the scale the luminance
/// normalisation removes). `None` when the arithmetic has nowhere to go (a non-finite input, a white outside the
/// chromaticity plane).
pub fn legacy_white(temp: f64, tint: f64, as_shot: (f64, f64)) -> Option<lightcraft_color::Xy> {
    use lightcraft_color::{BRADFORD, Xy};
    if !(temp.is_finite() && tint.is_finite() && as_shot.0.is_finite() && as_shot.1.is_finite()) {
        return None;
    }
    let cones = |t: f64, tint: f64| BRADFORD.apply(temp_tint_to_xy(t, tint).to_xyz());
    let (old, reference, shot) = (cones(temp, tint), cones(6500.0, 0.0), cones(as_shot.0, as_shot.1));
    let inverse = BRADFORD.inverse()?;
    let mut new = [0.0; 3];
    for i in 0..3 {
        if reference[i].abs() < 1e-12 {
            return None;
        }
        new[i] = old[i] * shot[i] / reference[i];
    }
    let xy = Xy::from_xyz(inverse.apply(new));
    (xy.x.is_finite() && xy.y.is_finite() && xy.y > 0.0).then_some(xy)
}

/// The Kelvin / tint of [`legacy_white`]: what a white balance written on the relative scale reads as, and becomes
/// when it is next edited ([`normalize_wb`]). Exact wherever the white has a Kelvin value (1000–50000 K after the
/// composition; the relative slider reached 2000–13550 K around 6500 K, so only a far-blue as-shot white pushed
/// to the slider's blue end lands beyond, and clamps), to the precision of the Kelvin / tint parametrisation
/// (better than 0.01 % away from its 4000 K seam). Unchanged when the arithmetic has nowhere to go.
pub fn legacy_to_kelvin(temp: f64, tint: f64, as_shot: (f64, f64)) -> (f64, f64) {
    if temp == 6500.0 && tint == 0.0 && as_shot.0.is_finite() && as_shot.1.is_finite() {
        // the relative scale's as-shot reference, exactly (a Custom value left where As Shot was stays as shot)
        return as_shot;
    }
    match legacy_white(temp, tint, as_shot).map(xy_to_temp_tint) {
        Some((t, tint)) if t.is_finite() && tint.is_finite() => (t, tint),
        _ => (temp, tint),
    }
}

/// The relative-scale `(temp, tint)` that [`legacy_to_kelvin`] would read as the Kelvin `(temp, tint)` on a source
/// whose real as-shot white is `as_shot`: the inverse of [`legacy_white`]'s composition. It runs the Bradford step
/// backwards — the old target's cone response times the old reference's over the as-shot white's — and reads the
/// result back through [`xy_to_temp_tint`]. `(6500, 0)` is the relative scale's as-shot reference, so the Kelvin
/// white of the source itself maps exactly to it. `None` when the arithmetic has nowhere to go (a non-finite input,
/// a white outside the chromaticity plane, or an as-shot cone response of zero, where the forward step discarded it).
pub fn kelvin_to_legacy(temp: f64, tint: f64, as_shot: (f64, f64)) -> Option<(f64, f64)> {
    use lightcraft_color::{BRADFORD, Xy};
    if !(temp.is_finite() && tint.is_finite() && as_shot.0.is_finite() && as_shot.1.is_finite()) {
        return None;
    }
    if (temp - as_shot.0).abs() < 1e-9 && (tint - as_shot.1).abs() < 1e-9 {
        // the source's own white: the relative scale's as-shot reference, exactly
        return Some((6500.0, 0.0));
    }
    let cones = |t: f64, tint: f64| BRADFORD.apply(temp_tint_to_xy(t, tint).to_xyz());
    let (target, reference, shot) = (cones(temp, tint), cones(6500.0, 0.0), cones(as_shot.0, as_shot.1));
    let inverse = BRADFORD.inverse()?;
    let mut old = [0.0; 3];
    for i in 0..3 {
        if shot[i].abs() < 1e-12 {
            return None;
        }
        old[i] = target[i] * reference[i] / shot[i];
    }
    let xy = Xy::from_xyz(inverse.apply(old));
    if !(xy.x.is_finite() && xy.y.is_finite() && xy.y > 0.0) {
        return None;
    }
    let (t, tint) = xy_to_temp_tint(xy);
    (t.is_finite() && tint.is_finite()).then_some((t, tint))
}

/// Bring the white balance of `d` onto the scale `info` is edited on, before a new value is written into it: on a
/// raw with a Kelvin scale the values are marked Kelvin, and ones still on the relative scale become the Custom
/// Kelvin / tint that renders the same ([`legacy_to_kelvin`]; a preset mode's look is kept as that custom
/// value, since the preset's Kelvin value would be a different look). Elsewhere the scale is cleared, so values
/// edited on a rendered photo or a raw without matrices never pass for Kelvin when pasted onto one that has them.
pub fn normalize_wb(d: &mut DevelopSettings, info: &SourceInfo) {
    use lightcraft_develop::{WbMode, WbScale};
    if !info.raw || info.relative_wb {
        d.wb.scale = WbScale::Legacy;
        return;
    }
    if legacy_wb(info, d) && d.wb.mode != WbMode::AsShot {
        let (t, tint) = legacy_to_kelvin(d.wb.temp, d.wb.tint, (info.as_shot_temp, info.as_shot_tint));
        d.wb.temp = t;
        d.wb.tint = tint;
        d.wb.mode = WbMode::Custom;
    }
    d.wb.scale = WbScale::Kelvin;
}

/// Self-guided filter (He et al.) on a single plane with Gaussian windows of `sigma` px.
pub fn guided(p: &Plane, sigma: f32, eps: f32) -> Plane {
    let (ma, mb) = guided_coeffs(p, sigma, eps);
    guided_apply(p, &ma, &mb)
}

/// Blurred guided-filter coefficients (mean a, mean b) of `p`; every pass row-parallel, and the
/// two independent blurs of each step run side by side.
fn guided_coeffs(p: &Plane, sigma: f32, eps: f32) -> (Plane, Plane) {
    let (mean, corr) = par_join(|| gaussian(p, sigma), || gaussian(&p.map(|v| v * v), sigma));
    let a = corr.zip_map(&mean, |c, m| {
        let var = (c - m * m).max(0.0);
        var / (var + eps)
    });
    let b = mean.zip_map(&a, |m, a| m - a * m);
    par_join(|| gaussian(&a, sigma), || gaussian(&b, sigma))
}

/// `q = a·p + b` per pixel. Reduced coefficients are sampled with the same separable
/// weights and accumulation order as a bilinear resize, without full-size coefficient planes.
fn guided_apply(p: &Plane, a: &Plane, b: &Plane) -> Plane {
    let mut q = Plane::new(p.width, p.height);
    let w = p.width;
    if (a.width, a.height) != (p.width, p.height) {
        use lightcraft_raster::resample::{Filter, weights};
        let wx = weights(a.width, w, Filter::Bilinear);
        let wy = weights(a.height, p.height, Filter::Bilinear);
        // Bilinear upsampling has at most four taps (including zero-weight boundary taps).
        // Keep only those horizontally sampled rows per band, reusing them for neighbouring
        // output rows. Scratch scales with width and active bands, not image area.
        const BAND: usize = 32;
        for_rows(&mut q.data, w.saturating_mul(BAND), |band, rows| {
            let mut cache: [(usize, Vec<f32>, Vec<f32>); 4] = std::array::from_fn(|_| (usize::MAX, vec![0.0; w], vec![0.0; w]));
            let mut bias = vec![0.0; w];
            for (dy, row) in rows.chunks_mut(w).enumerate() {
                let y = band * BAND + dy;
                let (top, ys) = &wy[y];
                bias.fill(0.0);
                for (dy, yw) in ys.iter().enumerate() {
                    let cy = top + dy;
                    let (cached_y, aa, bb) = &mut cache[cy % 4];
                    if *cached_y != cy {
                        let (ar, br) = (a.row(cy), b.row(cy));
                        for ((av, bv), (left, xs)) in aa.iter_mut().zip(bb.iter_mut()).zip(&wx) {
                            *av = 0.0;
                            *bv = 0.0;
                            for (dx, xw) in xs.iter().enumerate() {
                                *av += ar[left + dx] * xw;
                                *bv += br[left + dx] * xw;
                            }
                        }
                        *cached_y = cy;
                    }
                    for (av, ax) in row.iter_mut().zip(aa) {
                        *av += *ax * yw;
                    }
                    for (bv, bx) in bias.iter_mut().zip(bb) {
                        *bv += *bx * yw;
                    }
                }
                for ((v, pv), bv) in row.iter_mut().zip(p.row(y)).zip(&bias) {
                    *v = *v * pv + bv;
                }
            }
        });
        return q;
    }
    for_rows(&mut q.data, w, |y, row| {
        for ((v, pv), (av, bv)) in row.iter_mut().zip(p.row(y)).zip(a.row(y).iter().zip(b.row(y))) {
            *v = av * pv + bv;
        }
    });
    q
}

/// Fast guided filter (He & Sun 2015): coefficients computed on a `s×` subsampled plane and
/// sampled bilinearly at full resolution; the output keeps full-resolution edges. Equivalent to [`guided`] for
/// large windows at a fraction of the cost.
pub fn guided_fast(p: &Plane, sigma: f32, eps: f32) -> Plane {
    use lightcraft_raster::resample::{Filter, resize};
    let s = guided_fast_step(sigma);
    if s <= 1 {
        return guided(p, sigma, eps);
    }
    let (lw, lh) = (p.width.div_ceil(s).max(1), p.height.div_ceil(s).max(1));
    let lo = resize(p, lw, lh, Filter::Box);
    let (ma, mb) = guided_coeffs(&lo, sigma / s as f32, eps);
    guided_apply(p, &ma, &mb)
}

/// Separable median (`2r+1` px along each row, then each column; clamped edges). It keeps the
/// steps between regions where they are and removes features thinner than about `r` px.
pub fn median_hv(p: &Plane, r: usize) -> Plane {
    if r == 0 || p.data.is_empty() {
        return p.clone();
    }
    let rows = |src: &Plane| {
        let mut out = Plane::new(src.width, src.height);
        for_rows(&mut out.data, src.width, |y, row| median_row(src.row(y), row, r));
        out
    };
    transpose(&rows(&transpose(&rows(p))))
}

/// Running median of `src` over `2r+1` taps (clamped edges) into `out`: a sorted window that
/// drops the leaving value and inserts the entering one.
fn median_row(src: &[f32], out: &mut [f32], r: usize) {
    let n = src.len();
    if n == 0 {
        return;
    }
    let at = |i: isize| total_key(src[i.clamp(0, n as isize - 1) as usize]);
    let r_ = r as isize;
    let mut win: Vec<i32> = (-r_..=r_).map(at).collect();
    win.sort_unstable();
    for (x, o) in out.iter_mut().enumerate() {
        *o = f32::from_bits(total_key_inv(win[r]));
        let (old, new) = (at(x as isize - r_), at(x as isize + r_ + 1));
        if old != new {
            // Ranks by counting the smaller keys in one branch-free pass the compiler vectorizes.
            // Binary searches here mispredicted on most steps and, with `remove` + `insert`, cost
            // 2.4 s per 24 MP at r = 9 on one core.
            let (mut i, mut j) = (0u32, 0u32);
            for &v in &win {
                i += u32::from(v < old);
                j += u32::from(v < new);
            }
            let (i, j) = (i as usize, j as usize);
            // `old` sits at `i`; shift the keys between the two ranks by one over it
            if j > i {
                win.copy_within(i + 1..j, i);
                win[j - 1] = new;
            } else {
                win.copy_within(j..i, j + 1);
                win[j] = new;
            }
        }
    }
}

/// Separable minimum (`2r+1` px along each row, then each column; clamped edges): a square
/// erosion. Dehaze's patch dark channel from process V4 (#1237; upstream's "V3", see
/// [`lightcraft_develop::Process::V4`]).
pub fn min_hv(p: &Plane, r: usize) -> Plane {
    if r == 0 || p.data.is_empty() {
        return p.clone();
    }
    let rows = |src: &Plane| {
        let mut out = Plane::new(src.width, src.height);
        for_rows(&mut out.data, src.width, |y, row| min_row(src.row(y), row, r));
        out
    };
    transpose(&rows(&transpose(&rows(p))))
}

/// Minimum of `src` over `2r+1` taps (clamped to the row) into `out`, in O(1) per pixel (van Herk /
/// Gil–Werman: block-wise running minima from both ends).
fn min_row(src: &[f32], out: &mut [f32], r: usize) {
    let n = src.len();
    let k = 2 * r + 1;
    // padded with +inf: r before, enough after to complete the last block
    let len = (n + 2 * r).div_ceil(k) * k;
    let at = |i: usize| if i >= r { src.get(i - r).copied().unwrap_or(f32::INFINITY) } else { f32::INFINITY };
    let mut fwd = vec![f32::INFINITY; len];
    let mut bwd = vec![f32::INFINITY; len];
    for i in 0..len {
        let v = at(i);
        fwd[i] = if i % k == 0 { v } else { v.min(fwd[i - 1]) };
    }
    for i in (0..len).rev() {
        let v = at(i);
        bwd[i] = if i % k == k - 1 || i + 1 == len { v } else { v.min(bwd[i + 1]) };
    }
    for (x, o) in out.iter_mut().enumerate().take(n) {
        // window [x, x + 2r] in padded coordinates
        *o = bwd.get(x).copied().unwrap_or(f32::INFINITY).min(fwd.get(x + 2 * r).copied().unwrap_or(f32::INFINITY));
    }
}

/// Patch radius of dehaze's dark channel from process V4, as a fraction of the long edge.
pub const DEHAZE_PATCH: f64 = 0.005;
/// Largest [`dehaze_patch_radius`] (px).
pub const DEHAZE_PATCH_MAX: usize = 64;

/// Patch (minimum) radius of the dehaze dark channel of `s`'s process at `px_per_long`: 0 (the
/// per-pixel minimum) before V4.
pub fn dehaze_patch_radius(s: &DevelopSettings, px_per_long: f64) -> usize {
    match s.process.process() {
        Process::V1 | Process::V2 | Process::V3 => 0,
        Process::V4
        | Process::V5
        | Process::V6
        | Process::V7
        | Process::V8
        | Process::V9
        | Process::V11
        | Process::V14
        | Process::V15
        | Process::V16
        | Process::V17
        | Process::V18
        | Process::V19
        | Process::V20
        | Process::V23
        | Process::V24
        | Process::V25
        | Process::V27
        | Process::V29 => ((DEHAZE_PATCH * px_per_long).round().max(1.0) as usize).min(DEHAZE_PATCH_MAX),
    }
}

/// Cache key of the dark-channel plane: its blur radius and patch radius.
pub fn dark_key(sigma: f32, patch: usize) -> u64 {
    u64::from(sigma.to_bits()) | ((patch as u64) << 32)
}

/// The dehaze dark channel: the Gaussian (`sigma`) of the `patch`-px minimum of each pixel's
/// darkest channel.
pub fn dark_plane(img: &Rgb32f, sigma: f32, patch: usize) -> Plane {
    gaussian(&min_hv(&img.map(dark_of), patch), sigma)
}

/// `v`'s bits as an `i32` that orders like [`f32::total_cmp`] (the same transform it applies), so
/// equal keys are equal bits.
fn total_key(v: f32) -> i32 {
    let b = v.to_bits() as i32;
    b ^ (((b >> 31) as u32) >> 1) as i32
}

/// The bits [`total_key`] came from (the transform is its own inverse: it keeps the sign bit).
fn total_key_inv(k: i32) -> u32 {
    (k ^ (((k >> 31) as u32) >> 1) as i32) as u32
}

fn transpose(p: &Plane) -> Plane {
    let (w, h) = (p.width, p.height);
    let mut t = Plane::new(h, w);
    for_rows(&mut t.data, h, |x, row| {
        for (y, v) in row.iter_mut().enumerate() {
            *v = p.data[y * w + x];
        }
    });
    t
}

/// Detail scale of the highlights/shadows base from process V2, as a fraction of the long edge:
/// the base is the edge-aware filter of the [`median_hv`] of log luminance at this radius, so
/// twigs, lines and fine texture brighter or darker than their surroundings take their
/// surroundings' shift (and keep their contrast, as with Exposure) while region boundaries stay
/// sharp (no halos). V1's base is the edge-aware filter of log luminance itself (issue #632).
pub const BASE_DETAIL: f64 = 0.0015;
/// Largest [`base_detail_radius`] (px).
pub const BASE_DETAIL_MAX: usize = 24;

/// Median radius (px) of the highlights/shadows base at `px_per_long` (see [`BASE_DETAIL`]).
pub fn base_detail_radius(px_per_long: f64) -> usize {
    ((BASE_DETAIL * px_per_long).round().max(0.0) as usize).min(BASE_DETAIL_MAX)
}

/// Median radius (px) of the highlights/shadows base of `s`'s rendering process at `px_per_long`:
/// 0 (no median) under V1, [`base_detail_radius`] from V2.
pub fn tone_base_detail(s: &DevelopSettings, px_per_long: f64) -> usize {
    match s.process.process() {
        Process::V1 => 0,
        Process::V2
        | Process::V3
        | Process::V4
        | Process::V5
        | Process::V6
        | Process::V7
        | Process::V8
        | Process::V9
        | Process::V11
        | Process::V14
        | Process::V15
        | Process::V16
        | Process::V17
        | Process::V18
        | Process::V19
        | Process::V20
        | Process::V23
        | Process::V24
        | Process::V25
        | Process::V27
        | Process::V29 => base_detail_radius(px_per_long),
    }
}

/// The highlights/shadows base layer of log luminance `l`: the fast guided filter ([`BASE_EPS`])
/// at `detail` px ([`tone_base_detail`]) of its [`detail_free`] plane when `keeps_gaps`
/// ([`base_keeps_gaps`], V9 on), else of its [`median_hv`] (V2 to V8); at 0, of `l` itself (V1).
pub fn tone_base(l: &Plane, sigma: f32, detail: usize, keeps_gaps: bool, origin: [usize; 2]) -> Plane {
    if detail == 0 {
        return guided_fast(l, sigma, BASE_EPS);
    }
    let m = if keeps_gaps { detail_free(l, detail, origin) } else { median_hv(l, detail) };
    guided_fast(&m, sigma, BASE_EPS)
}

/// Downscale factor of the coarse median in [`detail_free`]: its radius at full size is this many
/// times the fine one's.
pub const BASE_COARSE_STEP: usize = 3;

/// Log luminance `l` without detail finer than `r` px (the highlights/shadows base of process V9
/// on takes its edge-aware filter): each value moves toward its [`median_hv`] at `r` only as far as the
/// median of a [`BASE_COARSE_STEP`]× wider neighbourhood agrees (`l` clamped between the two).
/// A twig, line or speck in an even surround has both medians on the surround's side and takes
/// its tone, as #632 wants. The gap between two letter strokes, which a median at `r` fills with the
/// strokes' tone, sits in a wider neighbourhood mostly of the panel's tone: the two medians
/// disagree and the gap keeps its own. The coarse median is taken at `r` of a box-downscaled copy and
/// enlarged bilinearly, like [`guided_fast`]'s coefficients, on the whole frame's grid
/// ([`coarse_taps`]): `origin` is where `l` sits in the whole output (a window's or an export band's
/// top-left corner), so a window takes the same coarse cells as the whole render.
pub fn detail_free(l: &Plane, r: usize, origin: [usize; 2]) -> Plane {
    use lightcraft_raster::resample::resize_with;
    if r == 0 || l.data.is_empty() {
        return l.clone();
    }
    let (w, h) = (l.width, l.height);
    let ((dx, ux), (dy, uy)) = (coarse_taps(w, origin[0]), coarse_taps(h, origin[1]));
    let lo = median_hv(&resize_with(l, 0..h, &dx, &dy), r);
    // The bilinear enlargement of `lo` (its horizontal pass, then its vertical pass taken row by
    // row with the same sums) is clamped into `out` as it is made, not stored.
    let rows: Vec<(usize, Vec<f32>)> = (0..lo.height).map(|i| (i, vec![1.0])).collect();
    let wide = resize_with(&lo, 0..lo.height, &ux, &rows);
    let mut out = median_hv(l, r);
    for_rows(&mut out.data, w, |y, row| {
        let Some((y0, ws)) = uy.get(y) else { return };
        let mut coarse = vec![0.0f32; w];
        for (k, &wt) in ws.iter().enumerate() {
            let Some(t) = wide.data.get((y0 + k) * w..(y0 + k + 1) * w) else { continue };
            for (c, &v) in coarse.iter_mut().zip(t) {
                *c += v * wt;
            }
        }
        for ((o, &v), &c) in row.iter_mut().zip(l.row(y)).zip(&coarse) {
            *o = clamp_between(v, *o, c);
        }
    });
    out
}

/// The taps of [`detail_free`]'s coarse grid along an axis of `n` pixels that starts `origin`
/// pixels into the whole output: cell `J` of the whole frame is its pixels
/// `[J·BASE_COARSE_STEP, (J+1)·BASE_COARSE_STEP)`. The first list is the box average down (one
/// entry per cell the axis touches; a cell cut by the axis's ends averages the pixels it has), the
/// second the bilinear enlargement back (one entry per pixel, the cells' centres where the whole
/// frame has them; clamped at the ends). The GPU's copy uses the same taps.
pub fn coarse_taps(n: usize, origin: usize) -> (Vec<(usize, Vec<f32>)>, Vec<(usize, Vec<f32>)>) {
    let st = BASE_COARSE_STEP;
    let end = origin.saturating_add(n);
    let first = origin / st;
    let down: Vec<(usize, Vec<f32>)> = (first..end.div_ceil(st))
        .map(|j| {
            let (a, b) = ((j * st).max(origin) - origin, ((j + 1) * st).min(end) - origin);
            (a, vec![1.0 / (b - a).max(1) as f32; b - a])
        })
        .collect();
    let last = down.len().saturating_sub(1);
    let up = (0..n)
        .map(|i| {
            // the pixel's place on the whole frame's coarse grid (the same weights in every window),
            // then counted from this axis's first cell
            let u = ((origin + i) as f64 + 0.5) / st as f64 - 0.5;
            let f = (u - u.floor()) as f32;
            let j = u.floor() - first as f64;
            if j < 0.0 {
                (0, vec![1.0])
            } else if j as usize >= last {
                (last, vec![1.0])
            } else {
                (j as usize, vec![1.0 - f, f])
            }
        })
        .collect();
    (down, up)
}

/// `v` clamped between `a` and `b` (in either order); a NaN bound is ignored, not a panic.
fn clamp_between(v: f32, a: f32, b: f32) -> f32 {
    let (lo, hi) = (a.min(b), a.max(b));
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

/// Subsampling step of [`guided_fast`] for `sigma` (1 = no subsampling: the plain guided filter).
pub fn guided_fast_step(sigma: f32) -> usize {
    (sigma / 3.0).floor().clamp(1.0, 16.0) as usize
}

/// Luminance noise reduction: guided filter of log luminance (`sigma` px, `eps`), blended by `k`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NrLum {
    pub sigma: f32,
    pub eps: f32,
    pub k: f32,
}

/// Colour noise reduction: chromaticity blurred by `sigma` px, mixed in by `t`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NrColor {
    pub sigma: f32,
    pub t: f32,
}

/// Output pixels per pixel of the original photo for an output of `px_per_long` pixels per unit
/// of the long edge of an original `native_long` pixels long, at most 1 ([`crate::Plan::detail_scale`]).
pub fn detail_scale(px_per_long: f64, native_long: usize) -> f32 {
    let k = (px_per_long / native_long.max(1) as f64) as f32;
    if k.is_finite() { k.clamp(0.0, 1.0) } else { 1.0 }
}

/// Smallest radius (px) noise reduction filters a preview with: [`gaussian`] makes no blur below
/// about 0.58 px and one 3-px box from there ([`lightcraft_raster::blur::box_sigma`]).
const NR_MIN_SIGMA: f32 = 1.0;

/// Below this fade a preview's noise reduction is not drawn at all (less than 1 % of a 1-px blur).
const NR_MIN_BLEND: f32 = 0.01;

/// Radius and blend weight that stand in for a blur of `sigma` px: below [`NR_MIN_SIGMA`] the
/// smallest blur the filter makes, blended in by the ratio of their variances, which keeps the
/// smoothing's second moment (how much it softens the finest detail) that of `sigma`.
fn nr_radius(sigma: f32) -> (f32, f32) {
    if sigma >= NR_MIN_SIGMA {
        return (sigma, 1.0);
    }
    let made = lightcraft_raster::blur::box_sigma(NR_MIN_SIGMA);
    (NR_MIN_SIGMA, (sigma / made).powi(2).min(1.0))
}

/// Noise-reduction parameters at `scale` output pixels per pixel of the original
/// ([`crate::Plan::detail_scale`]; see [`denoise`]). Noise lives at the original's pixels, so the
/// radii are the full-size radii times `scale`, and the guided filter's `eps` (the variance it
/// treats as noise) follows the noise variance, which averaging `1/scale × 1/scale` pixels into one
/// multiplies by `scale²`. A radius below [`NR_MIN_SIGMA`] fades instead ([`nr_radius`]): previews look like
/// the full-size render scaled down (issue #960). At `scale` 1 these are the full-size parameters.
pub fn nr_params(s: &DevelopSettings, scale: f32) -> (Option<NrLum>, Option<NrColor>) {
    let lum = (s.detail.nr_luminance / 100.0) as f32;
    let col = (s.detail.nr_color / 100.0) as f32;
    let scale = if scale.is_finite() { scale.clamp(0.0, 1.0) } else { 1.0 };
    let l = (lum > 0.0).then(|| nr_radius((1.0 + 2.5 * lum) * scale)).filter(|&(_, w)| w >= NR_MIN_BLEND).map(|(sigma, w)| {
        let detail = (s.detail.nr_detail / 100.0) as f32;
        // Contrast keeps the contrast of what is not the finest noise: the lower the filter's edge threshold, the
        // fainter the edges it keeps, at the price of blotchier noise (Lightroom's Luminance Contrast)
        let contrast = (s.detail.nr_contrast / 100.0).clamp(0.0, 1.0) as f32;
        let eps = ((0.002 + lum * lum * 0.25 * (1.0 - 0.7 * detail)) * (1.0 - 0.9 * contrast) * scale * scale).max(1e-7);
        NrLum { sigma, eps, k: lum.sqrt() * w }
    });
    let smooth = 1.0 + (s.detail.nr_color_smoothness / 100.0) as f32;
    let c = (col > 0.0).then(|| nr_radius((1.5 + 6.0 * col) * scale * smooth)).filter(|&(_, w)| w >= NR_MIN_BLEND).map(|(sigma, w)| {
        let keep = (s.detail.nr_color_detail / 100.0) as f32 * 0.5;
        NrColor { sigma, t: col * (1.0 - keep) * w }
    });
    (l, c)
}

/// Capture sharpening (process V3, Lightroom's Detail ▸ Sharpening): an unsharp mask of log
/// luminance against its blur at the Radius slider's pixels of the original, so it sharpens the
/// finest detail and, like the full-size render scaled down, fades in previews (a radius below
/// [`NR_MIN_SIGMA`] takes that blur, weighted by the ratio of variances, as noise reduction does).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Capture {
    /// Radius (px) of the blur the detail is taken against.
    pub sigma: f32,
    /// Weight of that detail (1 at full size; less in a preview whose radius is below [`NR_MIN_SIGMA`]).
    pub w: f32,
    /// The Detail slider as 0..1: how much of the sharpening strong edges get (low holds back halos).
    pub detail: f32,
}

/// Whether `s`'s rendering process sharpens with [`Capture`] (from V3) rather than the texture band.
pub fn capture_process(s: &DevelopSettings) -> bool {
    match s.process.process() {
        Process::V1 | Process::V2 => false,
        Process::V3
        | Process::V4
        | Process::V5
        | Process::V6
        | Process::V7
        | Process::V8
        | Process::V9
        | Process::V11
        | Process::V14
        | Process::V15
        | Process::V16
        | Process::V17
        | Process::V18
        | Process::V19
        | Process::V20
        | Process::V23
        | Process::V24
        | Process::V25
        | Process::V27
        | Process::V29 => true,
    }
}

/// [`Capture`] sharpening of `s` at `scale` output pixels per pixel of the original
/// ([`crate::Plan::detail_scale`]): `None` before V3, with no sharpening (global or local) or when
/// a preview is too small to show any.
pub fn capture_sharpen(s: &DevelopSettings, scale: f32) -> Option<Capture> {
    if s.detail.sharpen_amount == 0.0 && !s.masks.iter().any(|m| m.adjust.sharpness != 0.0) {
        return None;
    }
    capture_view(s, scale)
}

/// [`capture_sharpen`] whether or not anything is sharpened: what the Radius and Detail sliders
/// would sharpen with, which the Alt-drag sharpening views show ([`crate::Overlay::SharpenDetail`]).
pub fn capture_view(s: &DevelopSettings, scale: f32) -> Option<Capture> {
    if !capture_process(s) {
        return None;
    }
    let scale = if scale.is_finite() { scale.clamp(0.0, 1.0) } else { 1.0 };
    // (`clamp` keeps a NaN: a damaged value takes the default)
    let finite_or = |v: f64, d: f64| if v.is_finite() { v } else { d };
    let radius = finite_or(s.detail.sharpen_radius, 1.0).clamp(0.5, 3.0) as f32;
    let (sigma, w) = nr_radius(radius * scale);
    let detail = (finite_or(s.detail.sharpen_detail, 25.0) / 100.0).clamp(0.0, 1.0) as f32;
    (w >= NR_MIN_BLEND).then_some(Capture { sigma, w, detail })
}

/// Noise reduction at output resolution: luminance via an edge-aware self-guided filter on
/// log-luminance, colour by blurring chromaticity (rgb / Y) and re-applying the original luminance.
/// `scale`: output pixels per pixel of the original ([`nr_params`]). `colour_noise`: the whole
/// frame's noise model for the joint colour NR ([`crate::colour_noise`]; `None`: measured on `img`).
pub fn denoise(img: &mut Rgb32f, s: &DevelopSettings, scale: f32, colour_noise: Option<&crate::nrc_joint::JointNoise>) {
    let (lum, col) = nr_params(s, scale);
    if col.is_some() && joint_colour_nr(s) {
        apply_nr(img, lum, None);
        if let Some(p) = nrc_params(s, scale) {
            crate::nrc_joint::denoise(img, &p, (s.detail.nr_color_detail / 100.0) as f32, (s.detail.nr_color / 100.0) as f32, colour_noise);
        }
        return;
    }
    apply_nr(img, lum, col);
}

/// Noise reduction with explicit parameters (see [`denoise`]).
///
/// The luminance step's guide is the log luminance of the pixel clamped to black, and a pixel whose luminance is at or
/// below zero keeps a gain of 1: both only matter for the signed samples process V20 keeps for joint colour noise
/// reduction ([`crate::Plan::signed_nr`]); on nonnegative pixels this is the filter of every process, bit for bit. With
/// the signed log luminance as the guide, a pixel at or below zero read as about 21 stops below black (a pixel just above
/// zero almost as far), the filter pulled it toward its neighbours, and a gain of many stops multiplied whatever channel
/// was positive into a bright speck (#2598).
pub fn apply_nr(img: &mut Rgb32f, lum: Option<NrLum>, col: Option<NrColor>) {
    let w = img.width;
    if let Some(nr) = lum {
        let _t = crate::profiling().then(web_time::Instant::now);
        let l = img.map(|p| log_lum(p.map(|v| v.max(0.0))));
        let f = guided(&l, nr.sigma, nr.eps);
        for_rows(&mut img.data, w, |y, row| {
            for (x, p) in row.iter_mut().enumerate() {
                let i = y * w + x;
                let d = (f.data[i] - l.data[i]) * nr.k;
                let g = d.exp2();
                // (no gain where the signed luminance is at or below zero: there is no level to move)
                if luminance_2020(*p) > 0.0 {
                    *p = p.map(|v| v * g);
                }
            }
        });
        if let Some(t) = _t {
            eprintln!("    nr luminance: {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
        }
    }
    if let Some(nr) = col {
        let _t = crate::profiling().then(web_time::Instant::now);
        let chroma = img.map(|c| {
            let y = luminance_2020(c).max(1e-6);
            [c[0] / y, c[1] / y, c[2] / y]
        });
        let b = gaussian(&chroma, nr.sigma);
        for_rows(&mut img.data, w, |y, row| {
            for (x, p) in row.iter_mut().enumerate() {
                let i = y * w + x;
                let yl = luminance_2020(*p);
                let c0 = chroma.data[i];
                let cb = b.data[i];
                *p = [0, 1, 2].map(|k| ((c0[k] + (cb[k] - c0[k]) * nr.t) * yl).max(0.0));
            }
        });
        if let Some(t) = _t {
            eprintln!("    nr colour: {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
        }
    }
}

/// Most samples the noise level of the new colour noise reduction is measured from. The CPU and
/// the GPU sample the same pixels (see `nrc_joint::noise_sample_stride`).
pub const NRC_SAMPLES: usize = 131_072;

/// One self-guided pass of the new colour noise reduction: Gaussian windows of `sigma` px, the
/// coefficients computed on a plane subsampled by `step`, `eps = k ×` the `pct`-quantile of the
/// local variance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NrcPass {
    pub sigma: f32,
    pub step: usize,
    pub k: f32,
    pub pct: f32,
}

/// Parameters of the new colour noise reduction: the offset of the square roots and the passes
/// (fine, then coarse).
#[derive(Clone, Debug, PartialEq)]
pub struct NrcParams {
    pub off: f32,
    pub passes: Vec<NrcPass>,
}

/// The new colour noise reduction's parameters at `scale` output pixels per pixel of the original
/// ([`crate::Plan::detail_scale`]), `None` when Color is 0.
pub fn nrc_params(s: &DevelopSettings, scale: f32) -> Option<NrcParams> {
    let amount = (s.detail.nr_color / 100.0) as f32;
    if amount <= 0.0 {
        return None;
    }
    let detail = (s.detail.nr_color_detail / 100.0) as f32;
    let smooth = 1.0 + (s.detail.nr_color_smoothness / 100.0) as f32;
    let scale = if scale.is_finite() { scale.clamp(0.05, 1.0) } else { 1.0 };
    let sigma = (2.0 + 10.0 * amount) * smooth * scale;
    let k = 64.0 * amount * (1.5 - detail);
    // the coefficients vary over about sigma: a grid of sigma / 2 holds them
    let pass = |sigma: f32| NrcPass { sigma, step: (sigma / 2.0).floor().clamp(1.0, 16.0) as usize, k, pct: 0.2 };
    // fine, then coarse (three times wider); the joint method takes the coarse one's reach
    Some(NrcParams { off: 0.003, passes: vec![pass(sigma), pass(sigma * 3.0)] })
}

/// Chroma noise variance per channel as a function of the local luminance: `α · Y + β` (shot plus read noise).
#[derive(Clone, Copy, Debug)]
pub struct NrcNoise {
    pub alpha: [f32; 3],
    pub beta: [f32; 3],
}

impl NrcNoise {
    #[inline]
    pub fn var(&self, i: usize, y: f32) -> f32 {
        (self.alpha[i] * y.max(0.0) + self.beta[i]).max(1e-14)
    }
}

/// Weighted least squares `v = a · l + b` over `(l, v, weight)` with `a, b ≥ 0`: the free fit if both come out
/// non-negative, else the better of the line through the origin (`b = 0`) and the constant (`a = 0`).
pub fn fit_nonneg_line(pts: &[(f64, f64, f64)]) -> (f64, f64) {
    let sw: f64 = pts.iter().map(|p| p.2).sum::<f64>().max(1e-300);
    let (ml, mv) = (pts.iter().map(|p| p.2 * p.0).sum::<f64>() / sw, pts.iter().map(|p| p.2 * p.1).sum::<f64>() / sw);
    let (cov, vl) = pts.iter().fold((0.0, 0.0), |(c, v), p| (c + p.2 * (p.0 - ml) * (p.1 - mv), v + p.2 * (p.0 - ml) * (p.0 - ml)));
    if vl > 0.0 {
        let a = cov / vl;
        let b = mv - a * ml;
        if a >= 0.0 && b >= 0.0 {
            return (a, b);
        }
    }
    let sse = |a: f64, b: f64| pts.iter().map(|p| p.2 * (p.1 - a * p.0 - b).powi(2)).sum::<f64>();
    let ll: f64 = pts.iter().map(|p| p.2 * p.0 * p.0).sum();
    let origin = if ll > 0.0 { (pts.iter().map(|p| p.2 * p.0 * p.1).sum::<f64>() / ll).max(0.0) } else { 0.0 };
    let constant = mv.max(0.0);
    if sse(origin, 0.0) < sse(0.0, constant) { (origin, 0.0) } else { (0.0, constant) }
}

/// Whether `s` gets the joint colour noise reduction (`nrc_joint`, process V7 on), else the
/// blurred chromaticity of V1 to V6.
pub fn joint_colour_nr(s: &DevelopSettings) -> bool {
    s.process.process() >= lightcraft_develop::Process::V7
}

pub fn log_lum(c: [f32; 3]) -> f32 {
    (luminance_2020(c).max(1e-7) / crate::tone::GREY).log2()
}

/// Spatial planes of one (pre-exposure) image, each tagged with the radius it was computed at.
/// `key` identifies the image; see [`crate::StageCache`].
#[derive(Clone, Default)]
pub(crate) struct Planes {
    pub key: u64,
    /// The image's key without its noise reduction (`Plan::pre_nr_key`).
    pub pre_nr: u64,
    pub log_l: Option<Arc<Plane>>,
    /// Keyed by its radius, process and median radius ([`BaseKey`]).
    pub base: Option<(BaseKey, Arc<Plane>)>,
    pub clarity: Option<(u32, Arc<Plane>)>,
    pub texture: Option<(u32, Arc<Plane>)>,
    /// Capture sharpening's blur of log luminance ([`Capture`]).
    pub sharpen: Option<(u32, Arc<Plane>)>,
    /// Dark channel and its airlight.
    pub dark: Option<(u64, Arc<Plane>, f32)>,
    /// Blurred chromaticity (local Moiré / Noise).
    pub chroma: Option<(u32, Arc<Rgb32f>)>,
}

impl Planes {
    /// The planes that still fit an image differing from this one only in noise reduction, close
    /// enough for a draft: the wide blurs (base, clarity, dehaze, chromaticity). Its `key` matches
    /// no image, so only another draft takes them.
    pub fn for_other_nr(self) -> Planes {
        Planes { key: 0, pre_nr: self.pre_nr, log_l: None, texture: None, sharpen: None, ..self }
    }
}

/// What the highlights/shadows base plane was computed with: its radius (`f32` bits), the
/// rendering process and the median radius ([`tone_base_detail`]). The base differs between
/// processes, so a photo moved to another one (Update to Current Process, undo) recomputes it.
pub type BaseKey = (u32, Process, usize);

/// Whether `s`'s highlights/shadows base takes [`detail_free`] (process V9 on) instead of V2's plain
/// [`median_hv`] (V2 to V8, which shipped with it and stay frozen).
pub fn base_keeps_gaps(s: &DevelopSettings) -> bool {
    s.process.process() >= Process::V9
}

/// The [`BaseKey`] of a base at `sigma` for `s` (`detail`: [`PlaneSigmas::base_detail`]).
pub fn base_key(s: &DevelopSettings, sigma: f32, detail: usize) -> BaseKey {
    (sigma.to_bits(), s.process.process(), detail)
}

/// Reuse `slot` if it was computed with `key` (a radius's `f32` bits, or a [`BaseKey`]), else
/// compute and store it.
pub fn plane_at<K: Copy + PartialEq, P>(slot: &mut Option<(K, Arc<P>)>, key: K, f: impl FnOnce() -> P) -> Arc<P> {
    match slot {
        Some((k, p)) if *k == key => p.clone(),
        _ => {
            let p = Arc::new(f());
            *slot = Some((key, p.clone()));
            p
        }
    }
}

/// Guided-filter epsilons (EV²) of the highlights/shadows base and the clarity band.
pub const BASE_EPS: f32 = 0.35;
pub const CLARITY_EPS: f32 = 0.8;

/// Dark channel of a pixel (dehaze).
#[inline]
pub fn dark_of(c: [f32; 3]) -> f32 {
    c[0].min(c[1]).min(c[2])
}

/// Radius of the local Moiré / colour-noise chromaticity blur, as a fraction of the long edge.
pub const CHROMA_SIGMA: f32 = 0.004;

/// Radii (px) of the spatial planes the settings need (`None` = not needed).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlaneSigmas {
    /// Edge-aware base for highlights/shadows ([`tone_base`]: fast guided filter, [`BASE_EPS`]; from
    /// process V2 of the [`BASE_DETAIL`] median, from V9 of a detail-free plane), or with `base_gaussian` the
    /// Gaussian neighbourhood Lightroom's Highlights / Shadows read on Apple ProRAW
    /// ([`crate::proraw::LR_CONTEXT_SIGMA`]).
    pub base: Option<f32>,
    pub base_gaussian: bool,
    /// Median radius (px) of that base ([`tone_base_detail`]: 0 under V1).
    pub base_detail: usize,
    /// Clarity band (fast guided filter, [`CLARITY_EPS`]).
    pub clarity: Option<f32>,
    /// Texture / sharpening band (Gaussian).
    pub texture: Option<f32>,
    /// Dehaze dark channel (Gaussian).
    pub dark: Option<f32>,
    /// Patch radius (px) of that dark channel ([`dehaze_patch_radius`]: 0 before V4).
    pub dark_patch: usize,
    /// Chromaticity blur for local Moiré / colour noise (Gaussian).
    pub chroma: Option<f32>,
}

impl PlaneSigmas {
    /// The [`BaseKey`] of the base plane of `s`: its σ, negated for the Gaussian kind.
    pub fn base_key(&self, s: &DevelopSettings) -> Option<BaseKey> {
        self.base.map(|sg| base_key(s, if self.base_gaussian { -sg } else { sg }, self.base_detail))
    }
}

/// Gaussian sigma (pixels) of the texture / sharpening band at `px_per_long`.
pub fn texture_sigma(px_per_long: f64) -> f32 {
    (0.0018 * px_per_long as f32).max(0.6)
}

/// The planes `s` needs at `px_per_long` output px per unit of the source long edge. `lr_tone`:
/// the tone sliders run as Lightroom applies them on Apple ProRAW ([`crate::proraw::active`]).
pub fn plane_sigmas(s: &DevelopSettings, px_per_long: f64, q: Quality, lr_tone: bool) -> PlaneSigmas {
    let ppl = px_per_long as f32;
    // A hidden mask, or one with no components, does not change the picture. Its sliders must
    // not pick the tone base Clarity reads (#1214).
    let live = |m: &&lightcraft_develop::Mask| m.visible && !m.components.is_empty();
    let local_any = |f: fn(&lightcraft_develop::LocalAdjustments) -> f64| s.masks.iter().filter(live).any(|m| f(&m.adjust) != 0.0);
    let tone_active = s.light.highlights != 0.0
        || s.light.shadows != 0.0
        || s.masks.iter().filter(live).any(|m| m.adjust.highlights != 0.0 || m.adjust.shadows != 0.0);
    // Edge-aware base at ~1.5% of the long edge (EV² epsilon: edges of > ~0.6 EV are preserved)
    // From V2 it is taken of the median at 0.15%: lines and texture finer than that are detail,
    // not tone (#632).
    let base = tone_active.then(|| {
        if lr_tone {
            return (crate::proraw::LR_CONTEXT_SIGMA * ppl).max(1.0);
        }
        let sigma = (0.015 * ppl).max(1.0);
        if q == Quality::Draft { sigma.min(24.0) } else { sigma }
    });
    let clarity = (s.effects.clarity != 0.0 || local_any(|a| a.clarity)).then(|| (0.012 * ppl).max(1.0));
    // local Noise and Defringe read the fine detail band too
    // (from V3 sharpening has a plane of its own, `capture_sharpen`)
    let band_sharpens = !capture_process(s);
    let texture = (s.effects.texture != 0.0
        || (band_sharpens && s.detail.sharpen_amount != 0.0)
        || local_any(|a| a.texture)
        || (band_sharpens && local_any(|a| a.sharpness))
        || local_any(|a| a.noise)
        || s.masks.iter().filter(live).any(|m| m.adjust.defringe > 0.0))
    .then(|| texture_sigma(px_per_long));
    let dark = (s.effects.dehaze != 0.0 || local_any(|a| a.dehaze)).then(|| (0.02 * ppl).max(1.0));
    let chroma = (local_any(|a| a.moire) || s.masks.iter().filter(live).any(|m| m.adjust.noise > 0.0)).then(|| (CHROMA_SIGMA * ppl).max(1.0));
    let base_detail = if base.is_some() && !lr_tone { tone_base_detail(s, px_per_long) } else { 0 };
    let dark_patch = if dark.is_some() { dehaze_patch_radius(s, px_per_long) } else { 0 };
    PlaneSigmas { base, base_gaussian: lr_tone, base_detail, clarity, texture, dark, dark_patch, chroma }
}

/// The spatial planes and mask alphas the per-pixel stage needs for `img` (white-balanced, before
/// exposure), reusing whatever `planes` and `alphas` already hold for it. Missing planes are computed side by side (each
/// one alone scales poorly: the guided filters work on small subsampled grids). The alphas are spread by `spread`, the
/// photo's Blur that `img` has had ([`crate::blur::Spread`]). On Apple ProRAW a windowed render reads Highlights /
/// Shadows' neighbourhood from the whole frame ([`Plan::frame_context`]).
pub(crate) fn prepare(
    img: Arc<Rgb32f>,
    plan: &Plan<'_>,
    q: Quality,
    capture: Option<Capture>,
    planes: &mut Planes,
    alphas: (&mut masks::AlphaCache, masks::AlphaKeys),
    spread: Option<&crate::blur::Spread>,
) -> Prepared {
    let (s, frame, px_per_long, mattes) = (&*plan.settings, &plan.frame, plan.px_per_long, plan.mattes.as_ref());
    let log_l = planes.log_l.get_or_insert_with(|| Arc::new(timed("log_l", || img.map(log_lum)))).clone();
    let sigmas = plane_sigmas(s, px_per_long, q, plan.lr_tone);
    let base_key = sigmas.base_key(s);
    let PlaneSigmas {
        base: base_sigma,
        base_gaussian,
        base_detail,
        clarity: clarity_sigma,
        texture: texture_sigma,
        dark: dark_sigma,
        dark_patch,
        chroma: chroma_sigma,
    } = sigmas;
    let whole = plan.frame_context.as_ref().zip(frame.view).filter(|_| base_gaussian);

    let Planes { base: sb, clarity: sc, texture: st, sharpen: ssh, dark: sd, chroma: sch, .. } = planes;
    let chroma_blur = chroma_sigma.map(|sg| match sch {
        Some((k, c)) if *k == sg.to_bits() => c.clone(),
        _ => {
            let c = timed("chroma", || Arc::new(gaussian(&img.map(masks::chromaticity), sg)));
            *sch = Some((sg.to_bits(), c.clone()));
            c
        }
    });
    let l = &log_l;
    // (where these pixels sit in the whole output: the base's coarse grid is the whole frame's)
    let origin = frame.view.map_or([0, 0], |v| [v.x as usize, v.y as usize]);
    let (base, (clarity_blur, ((texture_blur, sharpen), dark))) = par_join(
        || {
            base_sigma.zip(base_key).map(|(sg, key)| {
                plane_at(sb, key, || {
                    timed("base", || match whole {
                        Some((ctx, view)) => context_window(ctx, view, img.width, img.height),
                        None if base_gaussian => gaussian(l, sg),
                        None => tone_base(l, sg, base_detail, base_keeps_gaps(s), origin),
                    })
                })
            })
        },
        || {
            par_join(
                || clarity_sigma.map(|sg| plane_at(sc, sg.to_bits(), || timed("clarity", || guided_fast(l, sg, CLARITY_EPS)))),
                || {
                    par_join(
                        || {
                            let texture = texture_sigma.map(|sg| plane_at(st, sg.to_bits(), || timed("texture", || gaussian(l, sg))));
                            let sharpen = capture.map(|c| (c, plane_at(ssh, c.sigma.to_bits(), || timed("sharpen", || gaussian(l, c.sigma)))));
                            (texture, sharpen)
                        },
                        || {
                            dark_sigma.map(|sg| match sd {
                                Some((k, d, air)) if *k == dark_key(sg, dark_patch) => (d.clone(), *air),
                                _ => {
                                    let d = timed("dehaze", || Arc::new(dark_plane(&img, sg, dark_patch)));
                                    let air = airlight(&d);
                                    *sd = Some((dark_key(sg, dark_patch), d.clone(), air));
                                    (d, air)
                                }
                            })
                        },
                    )
                },
            )
        },
    );
    let base = base.unwrap_or_else(|| log_l.clone());
    let (dark, air) = match dark {
        Some((d, air)) => (Some(d), air),
        None => (None, 1.0),
    };
    let ev = s.light.exposure as f32;
    let (cache, keys) = alphas;
    let masks = timed("masks", || masks::evaluate_cached(&s.masks, frame, img.width, img.height, &img, &log_l, ev, mattes, keys, cache, spread));
    Prepared { img, log_l, base, clarity_blur, texture_blur, sharpen, dark, chroma_blur, air, key: None, hs_range: None, masks, px_per_long }
}

/// The airlight of the whole output frame, estimated on a small render of it (`proxy_w` px wide):
/// a windowed render must dehaze with the frame's airlight, not that of the pixels it holds.
pub(crate) fn frame_airlight<'a>(
    src: impl Into<PixelView<'a>>,
    info: &SourceInfo,
    s: &DevelopSettings,
    frame: &Frame,
    proxy_w: usize,
    proxy_h: usize,
) -> f32 {
    let mut img = Rgb32f::clone(&frame_proxy(src, frame, proxy_w, proxy_h));
    // (the positive of a negative, as the render it stands in for sees it)
    crate::negative::apply_in(&mut img, s, Some(frame));
    white_balance(&mut img, info, s);
    let ppl = frame.px_per_long(proxy_w);
    let sigma = (0.02 * ppl).max(1.0) as f32;
    airlight(&dark_plane(&img, sigma, dehaze_patch_radius(s, ppl)))
}

/// The whole frame's key for Shadows: the median log luminance (EV from middle grey, before exposure) of its white-balanced
/// airlight proxy ([`frame_proxy`]), so every window of a photo and its whole render read the same one.
pub(crate) fn frame_key<'a>(
    src: impl Into<PixelView<'a>>,
    info: &SourceInfo,
    s: &DevelopSettings,
    frame: &Frame,
    proxy_w: usize,
    proxy_h: usize,
) -> f32 {
    let mut img = Rgb32f::clone(&frame_proxy(src, frame, proxy_w, proxy_h));
    // (the positive of a negative, as the render it stands in for sees it)
    crate::negative::apply_in(&mut img, s, Some(frame));
    white_balance(&mut img, info, s);
    let mut v: Vec<f32> = img.data.iter().map(|c| log_lum(*c)).filter(|l| l.is_finite()).collect();
    if v.is_empty() {
        return 0.0;
    }
    let mid = v.len() / 2;
    let (_, m, _) = v.select_nth_unstable_by(mid, f32::total_cmp);
    *m
}

/// The tonal range of the whole output frame for process V19's Highlights ([`crate::hs_range`]): the base layer's
/// percentiles on a small render of it (`proxy_w` px wide), so that a window, a preview and an export of one photo
/// share it. Before exposure, like [`Prepared::base`](crate::Prepared), and after the same stages before it that
/// change tone: Convert Negative when it is on, the camera's local tone mapping when it is on, then the white balance (as
/// `lin_cpu`).
///
/// Cached on what it depends on (the source, frame and proxy size, the process, the base layer's detail settings, the
/// white balance, the local tone map and Convert Negative), so the renders of one slider drag measure it once (review on #4100).
pub(crate) fn frame_range<'a>(
    src: impl Into<PixelView<'a>>,
    info: &SourceInfo,
    s: &DevelopSettings,
    frame: &Frame,
    proxy_w: usize,
    proxy_h: usize,
) -> Option<crate::hs_range::FrameRange> {
    let src: PixelView<'a> = src.into();
    type Key = (u64, Frame, usize, usize, lightcraft_develop::Process, usize, bool, Option<[[u32; 3]; 3]>, Option<usize>, Option<String>);
    type Entry = (Key, Option<crate::hs_range::FrameRange>);
    static CACHE: std::sync::Mutex<Vec<Entry>> = std::sync::Mutex::new(Vec::new());
    let ppl = frame.px_per_long(proxy_w);
    let local_tone = info.local_tone.as_ref().filter(|_| crate::local_tone::enabled(info, s)).map(|lt| Arc::as_ptr(lt) as usize);
    let key: Key = (
        crate::optics::fingerprint(src),
        frame.clone(),
        proxy_w,
        proxy_h,
        s.process.process(),
        tone_base_detail(s, ppl),
        base_keeps_gaps(s),
        wb_matrix_for(info, s).map(|m| m.map(|r| r.map(f32::to_bits))),
        local_tone,
        crate::negative::key(s),
    );
    if let Some(e) = CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().find(|e| e.0 == key) {
        return e.1;
    }
    let range = frame_range_uncached(src, info, s, frame, proxy_w, proxy_h);
    let mut c = CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    c.push((key, range));
    if c.len() > FRAME_RANGES_KEPT {
        c.remove(0);
    }
    range
}

/// How many frame ranges [`frame_range`] keeps (a few bytes each).
const FRAME_RANGES_KEPT: usize = 16;

/// [`frame_range`], measured.
fn frame_range_uncached(
    src: PixelView<'_>,
    info: &SourceInfo,
    s: &DevelopSettings,
    frame: &Frame,
    proxy_w: usize,
    proxy_h: usize,
) -> Option<crate::hs_range::FrameRange> {
    let mut img = Rgb32f::clone(&frame_proxy(src, frame, proxy_w, proxy_h));
    // (the positive of a negative, as the render it stands in for sees it)
    crate::negative::apply_in(&mut img, s, Some(frame));
    crate::local_tone::apply_in(&mut img, info, s, frame);
    white_balance(&mut img, info, s);
    let ppl = frame.px_per_long(proxy_w);
    let base = tone_base(&img.map(log_lum), (0.015 * ppl as f32).max(1.0), tone_base_detail(s, ppl), base_keeps_gaps(s), [0, 0]);
    crate::hs_range::FrameRange::of(&base.data, 0.0)
}

/// The whole output frame's neighbourhood for Lightroom's Highlights / Shadows on Apple ProRAW
/// (log luminance blurred by [`crate::proraw::LR_CONTEXT_SIGMA`] of the long edge, as the base plane
/// of a whole render), estimated on a small render of it (`proxy_w` × `proxy_h`): its σ spans far
/// more than a zoomed window holds, so a windowed render reads it from here ([`context_window`]).
pub(crate) fn frame_context<'a>(
    src: impl Into<PixelView<'a>>,
    info: &SourceInfo,
    s: &DevelopSettings,
    frame: &Frame,
    proxy_w: usize,
    proxy_h: usize,
) -> Plane {
    let mut img = Rgb32f::clone(&frame_proxy(src, frame, proxy_w, proxy_h));
    // (the positive of a negative, as the render it stands in for sees it)
    crate::negative::apply_in(&mut img, s, Some(frame));
    // (with the camera's local tone mapping, as the whole render's source has it)
    crate::local_tone::apply_in(&mut img, info, s, frame);
    white_balance(&mut img, info, s);
    let sigma = (crate::proraw::LR_CONTEXT_SIGMA as f64 * frame.px_per_long(proxy_w)).max(1.0) as f32;
    gaussian(&img.map(log_lum), sigma)
}

/// [`frame_context`] at the pixels of a `w` × `h` window at `view` of the whole output (bilinear,
/// clamped to the frame).
pub fn context_window(ctx: &Plane, view: ViewWindow, w: usize, h: usize) -> Plane {
    let (cw, ch) = (ctx.width, ctx.height);
    if cw == 0 || ch == 0 || ctx.data.len() < cw * ch {
        return Plane { width: w, height: h, data: vec![0.0; w * h] };
    }
    let (kx, ky) = (cw as f64 / view.full_w.max(1.0), ch as f64 / view.full_h.max(1.0));
    // proxy coordinate of a window pixel: its integer part and fraction
    let at = |o: f64, i: usize, k: f64, n: usize| {
        let f = ((o + i as f64 + 0.5) * k - 0.5).clamp(0.0, (n - 1) as f64);
        let i0 = (f as usize).min(n - 1);
        (i0, (i0 + 1).min(n - 1), (f - i0 as f64) as f32)
    };
    let cols: Vec<(usize, usize, f32)> = (0..w).map(|x| at(view.x, x, kx, cw)).collect();
    let mut data = vec![0.0f32; w * h];
    let px = |r: usize, c: usize| ctx.data.get(r * cw + c).copied().unwrap_or(0.0);
    for_rows(&mut data, w, |y, row| {
        let (y0, y1, ty) = at(view.y, y, ky, ch);
        for (o, &(x0, x1, tx)) in row.iter_mut().zip(&cols) {
            let top = px(y0, x0) + (px(y0, x1) - px(y0, x0)) * tx;
            let bottom = px(y1, x0) + (px(y1, x1) - px(y1, x0)) * tx;
            *o = top + (bottom - top) * ty;
        }
    });
    Plane { width: w, height: h, data }
}

/// How many airlight proxies [`frame_proxy`] keeps (one per photo and frame being zoomed into; each ≤ 1.8 MB).
const FRAME_PROXIES_KEPT: usize = 4;

/// `frame.sample(src, w, h)`, kept for the last few (source, frame, size): sampling a 64 MP original down to the
/// airlight proxy reads all of it (~190 ms of CPU), and every window of a zoomed view with Dehaze asked for it again,
/// on each pan and slider tick. The proxy is taken before white balance, so a WB change still hits.
fn frame_proxy<'a>(src: impl Into<PixelView<'a>>, frame: &Frame, w: usize, h: usize) -> Arc<Rgb32f> {
    let src: PixelView<'a> = src.into();
    type Entry = (u64, Frame, usize, usize, Arc<Rgb32f>);
    static CACHE: std::sync::Mutex<Vec<Entry>> = std::sync::Mutex::new(Vec::new());
    let key = crate::optics::fingerprint(src);
    let found = |c: &[Entry]| c.iter().find(|e| e.0 == key && e.1 == *frame && (e.2, e.3) == (w, h)).map(|e| e.4.clone());
    if let Some(img) = found(&CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)) {
        return img;
    }
    let img = Arc::new(frame.sample(src, w, h));
    let mut c = CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    c.push((key, frame.clone(), w, h, img.clone()));
    if c.len() > FRAME_PROXIES_KEPT {
        c.remove(0);
    }
    img
}

/// The airlight is estimated from every `AIRLIGHT_STEP`-th value of the dark channel.
pub const AIRLIGHT_STEP: usize = 7;

/// Airlight estimate: bright end of the dark channel.
pub fn airlight(dark: &Plane) -> f32 {
    airlight_of(dark.data.iter().step_by(AIRLIGHT_STEP).copied().collect())
}

/// Airlight from the sampled dark-channel values (see [`airlight`]): their 99.5th percentile.
pub fn airlight_of(mut v: Vec<f32>) -> f32 {
    if v.is_empty() {
        return 1.0;
    }
    let k = ((v.len() as f32) * 0.995) as usize;
    let k = k.min(v.len() - 1);
    v.select_nth_unstable_by(k, |a, b| a.total_cmp(b));
    v[k].max(0.05)
}

#[cfg(test)]
mod tests {
    use lightcraft_color::cct::xy_to_uv;

    #[test]
    fn process_v11_uses_checked_wb() {
        let mut s = super::DevelopSettings::default();
        for p in super::Process::ALL.into_iter().filter(|p| *p < super::Process::V11) {
            s.process = p.version();
            assert!(!super::checked_wb(&s), "{p:?}");
        }
        // (fork 10 names no process and renders as V9)
        s.process = lightcraft_develop::ProcessVersion(10);
        assert!(!super::checked_wb(&s));
        s.process = super::Process::V11.version();
        assert!(super::checked_wb(&s));
    }

    #[test]
    fn kelvin_to_legacy_inverts_legacy_to_kelvin() {
        for as_shot in [(4986.0, -2.0), (6500.0, 0.0), (3200.0, 14.0), (9500.0, -12.0)] {
            // the relative slider's whole reach: temp 0..100 (2000–13550 K around 6500), tint −150..150
            for pct in [0.0, 12.5, 25.0, 50.0, 75.0, 100.0] {
                for tint in [-150.0, -40.0, 0.0, 33.0, 150.0] {
                    let (lt, ltint) = controls_relative(pct, tint);
                    let (kt, ktint) = legacy_to_kelvin(lt, ltint, as_shot);
                    // past the Kelvin parametrisation's own reach (its search runs 1000–50000 K) the forward
                    // conversion has already clamped, so the pair is not expected to come back
                    if !(1050.0..=49_000.0).contains(&kt) {
                        continue;
                    }
                    let back = kelvin_to_legacy(kt, ktint, as_shot).unwrap();
                    let (x1, y1) = xy_to_uv(temp_tint_to_xy(lt, ltint));
                    let (x2, y2) = xy_to_uv(temp_tint_to_xy(back.0, back.1));
                    // the pair may differ by more than the slider's own step at the extreme corners (the Kelvin
                    // parametrisation is read back through a search), but never by much, and the white it renders
                    // is the same
                    assert!(
                        (back.0 - lt).abs() <= lt.abs() * 0.01 && (back.1 - ltint).abs() < 0.5,
                        "as shot {as_shot:?}: relative ({lt}, {ltint}) -> kelvin ({kt}, {ktint}) -> {back:?}"
                    );
                    assert!((x1 - x2).hypot(y1 - y2) < 1e-3, "as shot {as_shot:?}: relative ({lt}, {ltint}) -> kelvin ({kt}, {ktint}) -> {back:?}");
                }
            }
            // the other direction: every white the relative scale can hold maps back to a pair that renders the same
            for kt in [as_shot.0, 2500.0, 4200.0, 6500.0, 12000.0] {
                for ktint in [-60.0, 0.0, 45.0] {
                    let Some((lt, ltint)) = kelvin_to_legacy(kt, ktint, as_shot) else { continue };
                    // outside the slider's reach the relative scale has no value for this white: the forward
                    // conversion would clamp, so the round trip is not expected to close there
                    if !(2000.0..=13550.0).contains(&lt) || ltint.abs() > 150.0 {
                        continue;
                    }
                    let (kt2, ktint2) = legacy_to_kelvin(lt, ltint, as_shot);
                    let (x1, y1) = xy_to_uv(temp_tint_to_xy(kt, ktint));
                    let (x2, y2) = xy_to_uv(temp_tint_to_xy(kt2, ktint2));
                    assert!(
                        (x1 - x2).hypot(y1 - y2) < 1e-3,
                        "as shot {as_shot:?}: kelvin ({kt}, {ktint}) -> relative ({lt}, {ltint}) -> ({kt2}, {ktint2})"
                    );
                }
            }
            // the source's own white is the relative scale's as-shot reference, exactly
            assert_eq!(kelvin_to_legacy(as_shot.0, as_shot.1, as_shot), Some((6500.0, 0.0)));
        }
        // the exact inverse of the special case inside legacy_to_kelvin
        assert_eq!(kelvin_to_legacy(4986.0, -2.0, (4986.0, -2.0)), Some((6500.0, 0.0)));
        assert_eq!(legacy_to_kelvin(6500.0, 0.0, (4986.0, -2.0)), (4986.0, -2.0));
        // hostile numbers answer None, never a panic or a plausible lie
        assert_eq!(kelvin_to_legacy(f64::NAN, 0.0, (5000.0, 0.0)), None);
        assert_eq!(kelvin_to_legacy(5000.0, f64::INFINITY, (5000.0, 0.0)), None);
        assert_eq!(kelvin_to_legacy(5000.0, 0.0, (f64::NAN, 0.0)), None);
    }

    /// The relative scale's `(temp, tint)` for a slider temperature at `pct` % (2000–7000 K fill the left half) and tint.
    fn controls_relative(pct: f64, tint: f64) -> (f64, f64) {
        let t = if pct <= 50.0 { 2000.0 + pct * 100.0 } else { 7000.0 + (pct - 50.0) * 131.0 };
        (t, tint)
    }

    /// Edits saved under V1 to V6 keep the blurred-chromaticity colour noise reduction; V7 gets
    /// the joint method of `nrc_joint`.
    #[test]
    fn colour_nr_follows_the_process() {
        use lightcraft_develop::{DevelopSettings, Process};
        let (w, h) = (96usize, 64usize);
        let img = Rgb32f::from_fn(w, h, |x, y| {
            let n = |c: u32| {
                let mut v = (x as u32).wrapping_mul(0x9e37_79b9) ^ (y as u32).wrapping_mul(0x85eb_ca6b) ^ c.wrapping_mul(0xc2b2_ae35) | 1;
                v ^= v << 13;
                v ^= v >> 17;
                v ^= v << 5;
                (v as f32 / u32::MAX as f32 - 0.5) * 0.02
            };
            let base = if x < w / 2 { [0.06, 0.03, 0.02] } else { [0.02, 0.04, 0.06] };
            [base[0] + n(1), base[1] + n(2), base[2] + n(3)]
        });
        let run = |p: Process| {
            let mut s = DevelopSettings { process: p.version(), ..Default::default() };
            s.detail.nr_color = 50.0;
            let mut o = img.clone();
            denoise(&mut o, &s, 1.0, None);
            o
        };
        let (v1, v2, v5, v6) = (run(Process::V1), run(Process::V2), run(Process::V6), run(Process::V7));
        assert!(v1.data == v2.data && v2.data == v5.data, "V1 to V6 share the blurred-chromaticity colour NR");
        // the blurred-chromaticity colour NR clamps at 0 and keeps each pixel's luminance; the joint method keeps it too
        assert!(v5.data != v6.data, "V7 takes the joint colour NR");
        let mut s = DevelopSettings { process: Process::V7.version(), ..Default::default() };
        s.detail.nr_color = 50.0;
        let mut joint = img.clone();
        let p = nrc_params(&s, 1.0).expect("Color 50 has parameters");
        crate::nrc_joint::denoise(&mut joint, &p, (s.detail.nr_color_detail / 100.0) as f32, 0.5, None);
        assert!(joint.data == v6.data, "V7 is the joint method");
    }

    /// Float mean of a flat, noisy dark patch over three noise realisations; linear modes assert drift bounds.
    #[test]
    #[ignore]
    fn probe_nrc_mean_drift() {
        use lightcraft_develop::DevelopSettings;
        let (w, h) = (768usize, 768usize);
        let mut worst = 0.0f64;
        for seed0 in [0x2545_f491_4f6c_dd1du64, 0x9e37_79b9_7f4a_7c15, 0x1234_5678_9abc_def1] {
            let mut seed = seed0;
            let mut gauss = || {
                (0..4)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        (seed >> 11) as f32 / (1u64 << 53) as f32 - 0.5
                    })
                    .sum::<f32>()
                    * 1.732
            };
            for (name, base, sigma) in [
                ("dark warm, blue near 0", [0.006f32, 0.004, 0.0008], [0.002f32, 0.0015, 0.003]),
                ("cat-like, red near 0", [0.0015, 0.004, 0.009], [0.004, 0.003, 0.005]),
            ] {
                let mut img = Rgb32f::new(w, h);
                for p in img.data.iter_mut() {
                    *p = [0, 1, 2].map(|i| base[i] + sigma[i] * gauss());
                }
                let mean = |im: &Rgb32f| {
                    let n = im.data.len() as f64;
                    [0, 1, 2].map(|i| im.data.iter().map(|p| p[i] as f64).sum::<f64>() / n)
                };
                let m0 = mean(&img);
                for nr in [25.0, 100.0] {
                    let mut s = DevelopSettings::default();
                    s.detail.nr_color = nr;
                    let mut a = img.clone();
                    denoise(&mut a, &s, 1.0, None);
                    let m = mean(&a);
                    let clipped0 = mean(&img.map(|p| p.map(|v| v.max(0.0))));
                    let sd = |im: &Rgb32f, mm: [f64; 3]| {
                        [0, 1, 2].map(|i| (im.data.iter().map(|p| (p[i] as f64 - mm[i]).powi(2)).sum::<f64>() / im.data.len() as f64).sqrt())
                    };
                    worst = worst.max([0, 1, 2].iter().map(|&i| (m[i] / m0[i] - 1.0).abs()).fold(0.0, f64::max));
                    println!(
                        "{name} NR {nr}: true mean {m0:.5?}, clipped noisy mean {clipped0:.5?}, after v2 {m:.5?} → {:+.3?} % vs true; noise sd {:.5?} → {:.5?}",
                        [0, 1, 2].map(|i| 100.0 * (m[i] / m0[i] - 1.0)),
                        sd(&img, m0),
                        sd(&a, m)
                    );
                }
            }
        }
        println!("worst mean deviation {:.4} %", 100.0 * worst);
        assert!(worst < 0.0005, "the joint colour NR moved a channel's mean by {:.3} %", 100.0 * worst);
    }

    /// PROBE (prints, never fails): what colour NR v2 keeps of real colour. A clean synthetic scene (an
    /// equal-luminance red/green edge, a 2 px red line on grey, a saturated blue patch near black, a flat grey
    /// patch) plus noise; each measure compares the output with the clean scene.
    #[test]
    #[ignore]
    fn probe_nrc_real_colour() {
        use lightcraft_develop::DevelopSettings;
        let (w, h) = (768usize, 512usize);
        let y_of = |c: [f32; 3]| luminance_2020(c);
        // two colours of the same luminance 0.03
        let red = [0.08f32, 0.0155, 0.02];
        let green = {
            let g = [0.012f32, 0.04, 0.015];
            let k = y_of(red) / y_of(g);
            g.map(|v| v * k)
        };
        let grey = [0.03f32; 3];
        let blue_dark = [0.001f32, 0.0015, 0.02];
        // a bright saturated green next to black (a lit leaf against a dark background)
        let leaf = [0.02f32, 0.12, 0.01];
        let clean = |x: usize, y: usize| -> [f32; 3] {
            if y < 256 {
                if x < 384 { red } else { green }
            } else if x < 384 {
                if (190..192).contains(&x) { red } else { grey }
            } else if x < 576 {
                blue_dark
            } else if y < 384 {
                grey
            } else if x < 672 {
                leaf
            } else {
                [0.0005f32; 3]
            }
        };
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut gauss = || {
            (0..4)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    (seed >> 11) as f32 / (1u64 << 53) as f32 - 0.5
                })
                .sum::<f32>()
                * 1.732
        };
        let mut img = Rgb32f::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let c = clean(x, y);
                // shot + read noise per channel
                img.data[y * w + x] = c.map(|v| v + (0.00002 + 0.004 * v.max(0.0)).sqrt() * 0.6 * gauss());
            }
        }
        let chroma = |c: [f32; 3]| {
            let y = y_of(c);
            c.map(|v| v - y)
        };
        let dist = |a: [f32; 3], b: [f32; 3]| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt();
        for nr in [25.0, 100.0] {
            let mut s = DevelopSettings::default();
            s.detail.nr_color = nr;
            let mut o = img.clone();
            denoise(&mut o, &s, 1.0, None);
            let px = |x: usize, y: usize| o.data[y * w + x];
            // edge: chroma error 1..8 px either side, relative to the step between the two colours
            let step = dist(chroma(red), chroma(green));
            let mut e = 0.0;
            let mut n = 0.0;
            for y in 40..216 {
                for d in 1..=8 {
                    for x in [384 - d, 383 + d] {
                        e += dist(chroma(px(x, y)), chroma(clean(x, y)));
                        n += 1.0;
                    }
                }
            }
            // line: share of the line's chroma kept (mean over its rows)
            let (mut kept, mut m) = (0.0, 0.0);
            for y in 300..480 {
                for x in 190..192 {
                    let c = chroma(px(x, y));
                    let r = chroma(red);
                    let rg = chroma(grey);
                    let full = [0, 1, 2].map(|i| r[i] - rg[i]);
                    let got = [0, 1, 2].map(|i| c[i] - rg[i]);
                    kept += (got[0] * full[0] + got[1] * full[1] + got[2] * full[2]) / (full[0] * full[0] + full[1] * full[1] + full[2] * full[2]);
                    m += 1.0;
                }
            }
            // saturated blue near black: chroma of the patch's mean kept
            let mut acc = [0.0f32; 3];
            let mut cnt = 0.0;
            for y in 300..480 {
                for x in 420..540 {
                    acc = [0, 1, 2].map(|i| acc[i] + px(x, y)[i]);
                    cnt += 1.0;
                }
            }
            let mean = acc.map(|v| v / cnt);
            let sat_kept = dist(chroma(mean), [0.0; 3]) / dist(chroma(blue_dark), [0.0; 3]);
            // grey: residual chroma noise
            let mut sd = 0.0;
            let mut k = 0.0;
            for y in 270..370 {
                for x in 600..760 {
                    sd += dist(chroma(px(x, y)), [0.0; 3]).powi(2);
                    k += 1.0;
                }
            }
            let mut sd0 = 0.0;
            for y in 270..370 {
                for x in 600..760 {
                    sd0 += dist(chroma(img.data[y * w + x]), [0.0; 3]).powi(2);
                }
            }
            // leaf next to black: chroma kept in the leaf's 12 px next to the black (mean over rows)
            let (mut lk, mut ln) = (0.0f32, 0.0f32);
            for y in 400..500 {
                for x in 660..672 {
                    let c = chroma(px(x, y));
                    let r = chroma(leaf);
                    lk += (c[0] * r[0] + c[1] * r[1] + c[2] * r[2]) / (r[0] * r[0] + r[1] * r[1] + r[2] * r[2]);
                    ln += 1.0;
                }
            }
            println!("NR {nr}: leaf next to black keeps {:.0} % of its chroma (12 px next to the black)", 100.0 * lk / ln);
            println!(
                "NR {nr}: edge error {:.1} % of the step | red line kept {:.0} % | dark blue chroma kept {:.0} % | grey chroma noise {:.5} → {:.5}",
                100.0 * e / n / step,
                100.0 * kept / m,
                100.0 * sat_kept,
                (sd0 / k).sqrt(),
                (sd / k).sqrt()
            );
        }
    }

    #[test]
    fn nrc_noise_fit_is_non_negative() {
        // a falling cloud would give a negative slope: the constant fits instead
        let (a, b) = fit_nonneg_line(&[(0.0, 4.0, 1.0), (1.0, 3.0, 1.0), (2.0, 2.0, 1.0)]);
        assert!(a == 0.0 && (b - 3.0).abs() < 1e-9);
        // a line through a negative intercept: refitted through the origin
        let (a, b) = fit_nonneg_line(&[(1.0, 1.0, 1.0), (2.0, 3.0, 1.0), (3.0, 5.0, 1.0)]);
        assert!(a > 0.0 && b == 0.0);
        // an exact shot + read noise line is found as it is
        let (a, b) = fit_nonneg_line(&[(0.0, 2.0, 1.0), (1.0, 5.0, 1.0), (2.0, 8.0, 1.0)]);
        assert!((a - 3.0).abs() < 1e-9 && (b - 2.0).abs() < 1e-9);
    }
    use super::*;

    #[test]
    fn guided_preserves_step_edges_and_flattens_texture() {
        let p = Plane::from_fn(80, 20, |x, y| if x < 40 { -2.0 } else { 2.0 } + if (x + y) % 2 == 0 { 0.05 } else { -0.05 });
        let q = guided(&p, 4.0, 0.3);
        // edge kept
        assert!(q.get(35, 10) < -1.5 && q.get(45, 10) > 1.5);
        // checkerboard texture removed away from the edge
        assert!((q.get(10, 10) - q.get(11, 10)).abs() < 0.02);
    }

    #[test]
    fn wb_as_shot_is_identity_and_warming_adds_red() {
        let s = DevelopSettings::default();
        let info = SourceInfo::default();
        let mut img = Rgb32f::filled(4, 4, [0.3, 0.3, 0.3]);
        scene_linear_pre(&mut img, &info, &s);
        assert!((img.get(0, 0)[0] - 0.3).abs() < 1e-6);
        let mut warm = s.clone();
        warm.wb.mode = lightcraft_develop::WbMode::Custom;
        warm.wb.temp = 9000.0;
        let mut img2 = Rgb32f::filled(4, 4, [0.3, 0.3, 0.3]);
        scene_linear_pre(&mut img2, &info, &warm);
        let c = img2.get(0, 0);
        assert!(c[0] > c[2], "{c:?}");
        // luminance preserved
        assert!((luminance_2020(c) - 0.3).abs() < 0.01);
    }

    // A windowed render's airlight proxy is kept per (source, frame, size): the airlight is the one sampling anew gives,
    // and another source or frame of the same size gets its own, never the proxy kept for the last one
    #[test]
    fn the_kept_airlight_proxy_matches_a_fresh_one_and_misses_on_another_source_or_frame() {
        let (info, s) = (SourceInfo::default(), DevelopSettings::default());
        let hazy = Rgb32f::from_fn(300, 200, |x, y| {
            let v = 0.05 + 0.6 * x as f32 / 300.0;
            [v, v * 0.95, v * (0.8 + 0.2 * y as f32 / 200.0)]
        });
        let other = Rgb32f::from_fn(300, 200, |x, y| [0.02 + 0.1 * ((x + y) % 7) as f32 / 7.0; 3]);
        let fresh = |src: &Rgb32f, frame: &Frame| {
            let mut img = frame.sample(src, 48, 32);
            white_balance(&mut img, &info, &s);
            let ppl = frame.px_per_long(48);
            airlight(&dark_plane(&img, (0.02 * ppl).max(1.0) as f32, dehaze_patch_radius(&s, ppl)))
        };
        let frame = crate::frame_for(&hazy, &info, &s, true);
        let kept = frame_proxy(&hazy, &frame, 48, 32);
        assert!(Arc::ptr_eq(&kept, &frame_proxy(&hazy, &frame, 48, 32)), "the second ask is served from the cache");
        assert_eq!(frame_airlight(&hazy, &info, &s, &frame, 48, 32).to_bits(), fresh(&hazy, &frame).to_bits());
        assert_eq!(frame_airlight(&hazy, &info, &s, &frame, 48, 32).to_bits(), fresh(&hazy, &frame).to_bits());
        // another source of the same size
        assert_ne!(fresh(&other, &frame), fresh(&hazy, &frame));
        assert_eq!(frame_airlight(&other, &info, &s, &frame, 48, 32).to_bits(), fresh(&other, &frame).to_bits());
        // the same source, cropped to its darker half
        let mut cropped = frame.clone();
        cropped.crop.rect.x1 = 0.5;
        assert_ne!(fresh(&hazy, &cropped), fresh(&hazy, &frame));
        assert_eq!(frame_airlight(&hazy, &info, &s, &cropped, 48, 32).to_bits(), fresh(&hazy, &cropped).to_bits());
    }

    #[test]
    fn a_hidden_or_empty_mask_does_not_request_the_tone_base() {
        use lightcraft_develop::{Mask, MaskComponent, MaskOp, MaskShape};
        use lightcraft_geom::Point;
        let shape = MaskShape::Linear { start: Point::new(0.0, 0.0), end: Point::new(1.0, 0.0) };
        let component = MaskComponent { name: None, op: MaskOp::Add, invert: false, shape, depth: None };
        let mut s = DevelopSettings::default();
        s.masks.push(Mask {
            visible: false,
            components: vec![component],
            adjust: lightcraft_develop::LocalAdjustments { highlights: 40.0, ..Default::default() },
            ..Default::default()
        });
        assert!(plane_sigmas(&s, 2000.0, Quality::Full, false).base.is_none());
        s.masks[0].visible = true;
        s.masks[0].components.clear();
        assert!(plane_sigmas(&s, 2000.0, Quality::Full, false).base.is_none());
        s.masks[0].components.push(MaskComponent {
            name: None,
            op: MaskOp::Add,
            invert: false,
            shape: MaskShape::Linear { start: Point::new(0.0, 0.0), end: Point::new(1.0, 0.0) },
            depth: None,
        });
        assert!(plane_sigmas(&s, 2000.0, Quality::Full, false).base.is_some());
    }

    #[test]
    fn exposure_doubles() {
        let mut s = DevelopSettings::default();
        s.light.exposure = 1.0;
        let mut img = Rgb32f::filled(2, 2, [0.1, 0.2, 0.3]);
        scene_linear_pre(&mut img, &SourceInfo::default(), &s);
        assert!((img.get(1, 1)[2] - 0.6).abs() < 1e-5);
    }
}

#[cfg(test)]
mod fast_tests {
    use super::*;

    /// [`detail_free`] enlarges the coarse median as it clamps; on a frame of whole coarse cells the
    /// result is the plain composition of `resize` and [`median_hv`] (up to the taps' rounding).
    #[test]
    fn detail_free_matches_its_reference() {
        use lightcraft_raster::resample::{Filter, resize};
        for (w, h) in [(3, 3), (6, 3), (3, 9), (60, 48), (201, 33)] {
            let p = Plane::from_fn(w, h, |x, y| ((x * 37 + y * 101) % 23) as f32 * 0.4 - 4.0 + if (x / 5 + y / 7) % 2 == 0 { 2.0 } else { 0.0 });
            for r in [1, 2, 5, 10] {
                let fine = median_hv(&p, r);
                let (lw, lh) = (w / BASE_COARSE_STEP, h / BASE_COARSE_STEP);
                let coarse = resize(&median_hv(&resize(&p, lw, lh, Filter::Box), r), w, h, Filter::Bilinear);
                let got = detail_free(&p, r, [0, 0]);
                for i in 0..w * h {
                    let want = clamp_between(p.data[i], fine.data[i], coarse.data[i]);
                    assert!((got.data[i] - want).abs() < 1e-4, "{w}×{h} r={r} at {i}: {} vs {want}", got.data[i]);
                }
            }
        }
    }

    /// A window of the plane (a zoomed view, an export band) takes the whole frame's coarse cells:
    /// away from its edges by the coarse median's reach, it is the whole plane's [`detail_free`].
    /// Before, the window's grid started at its own corner and the bands of an export disagreed by
    /// up to 10 levels at Shadows +50.
    #[test]
    fn a_window_of_detail_free_is_the_whole_planes() {
        let (w, h, r) = (95, 130, 4);
        let p = Plane::from_fn(w, h, |x, y| ((x * 37 + y * 101) % 23) as f32 * 0.4 - 4.0 + if (x / 5 + y / 7) % 2 == 0 { 2.0 } else { 0.0 });
        let whole = detail_free(&p, r, [0, 0]);
        let reach = BASE_COARSE_STEP * (r + 2);
        for (x0, y0, ww, wh) in [(0, 31, w, 50), (13, 0, 41, 67), (7, 44, 59, 86), (2, 1, 90, 128)] {
            let win = Plane::from_fn(ww, wh, |x, y| p.get(x0 + x, y0 + y));
            let got = detail_free(&win, r, [x0, y0]);
            for y in 0..wh {
                for x in 0..ww {
                    let inside = |v: usize, at: usize, n: usize, all: usize| (at == 0 || v >= reach) && (at + n == all || v + reach < n);
                    if inside(x, x0, ww, w) && inside(y, y0, wh, h) {
                        assert_eq!(got.get(x, y).to_bits(), whole.get(x0 + x, y0 + y).to_bits(), "window at {x0},{y0}: {x},{y}");
                    }
                }
            }
        }
    }

    /// CPU highlights/shadows base timings on the #3460 frame size:
    /// `cargo test --release -p lightcraft-pipeline bench_tone_base_cpu -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_tone_base_cpu() {
        let (w, h) = (6960, 4640);
        let r = base_detail_radius(w as f64);
        let p = Plane::from_fn(w, h, |x, y| ((x * 7 + y * 13) % 1000) as f32 / 250.0 - 6.0 + if (x / 40 + y / 40) % 2 == 0 { 1.0 } else { 0.0 });
        let sigma = 0.015 * w as f32;
        let time = |name: &str, f: &dyn Fn() -> Plane| {
            let mut ts: Vec<f64> = (0..5)
                .map(|_| {
                    let t = std::time::Instant::now();
                    std::hint::black_box(f());
                    t.elapsed().as_secs_f64() * 1e3
                })
                .collect();
            ts.sort_by(f64::total_cmp);
            eprintln!("{name:<20} min {:.1} ms  median {:.1} ms", ts[0], ts[2]);
        };
        time("median_hv", &|| median_hv(&p, r));
        time("detail_free", &|| detail_free(&p, r, [0, 0]));
        time("guided_fast", &|| guided_fast(&p, sigma, BASE_EPS));
        time("tone_base", &|| tone_base(&p, sigma, r, true, [0, 0]));
    }

    /// The previous fast path, including its two materialized coefficient resizes.
    fn resized_reference(p: &Plane, sigma: f32, eps: f32) -> Plane {
        use lightcraft_raster::resample::{Filter, resize};
        let s = guided_fast_step(sigma);
        if s <= 1 {
            return guided(p, sigma, eps);
        }
        let lo = resize(p, p.width.div_ceil(s).max(1), p.height.div_ceil(s).max(1), Filter::Box);
        let (a, b) = guided_coeffs(&lo, sigma / s as f32, eps);
        let (a, b) = (resize(&a, p.width, p.height, Filter::Bilinear), resize(&b, p.width, p.height, Filter::Bilinear));
        Plane::from_fn(p.width, p.height, |x, y| a.get(x, y) * p.get(x, y) + b.get(x, y))
    }

    #[test]
    fn sampled_coefficients_match_materialized_resizes() {
        for (w, h) in [(0, 0), (1, 1), (1, 19), (23, 1), (2, 3), (17, 13), (64, 48), (161, 119)] {
            let planes = [
                Plane::filled(w, h, -3.25),
                Plane::from_fn(w, h, |x, y| ((x * 7919 + y * 104729) % 97) as f32 / 7.0 - 8.0),
                Plane::from_fn(w, h, |x, y| {
                    if x == w / 2 && y == h / 2 {
                        9.0
                    } else if x < w / 2 {
                        -5.0
                    } else {
                        2.0
                    }
                }),
            ];
            // Step 1 fallback, every small step, Draft's cap, and the maximum step (16).
            for sigma in [0.0, 2.99, 5.99, 6.0, 9.0, 12.0, 24.0, 48.0, 200.0] {
                for eps in [BASE_EPS, CLARITY_EPS, 0.0001] {
                    for p in &planes {
                        let expected = resized_reference(p, sigma, eps);
                        let actual = guided_fast(p, sigma, eps);
                        assert_eq!((actual.width, actual.height), (w, h));
                        assert_eq!(actual.data, expected.data, "{w}x{h}, sigma {sigma}, eps {eps}");
                    }
                }
            }
        }
    }

    #[test]
    fn sampled_tone_base_keeps_the_detail_free_plane_before_the_guided_filter() {
        let p = Plane::from_fn(73, 51, |x, y| if x % 9 == 0 { 3.0 } else { -4.0 + ((x + y) % 7) as f32 * 0.03 });
        for sigma in [6.0, 24.0, 120.0] {
            for detail in [0, 1, 3, BASE_DETAIL_MAX] {
                let free = detail_free(&p, detail, [0, 0]);
                assert_eq!(tone_base(&p, sigma, detail, true, [0, 0]).data, resized_reference(&free, sigma, BASE_EPS).data, "{sigma}, {detail}");
            }
        }
    }

    #[test]
    fn fast_guided_close_to_reference() {
        let p = Plane::from_fn(160, 120, |x, y| ((x as f32 * 0.13).sin() + (y as f32 * 0.07).cos()) * 2.0 + if x > 80 { 1.5 } else { 0.0 });
        let a = guided(&p, 12.0, 0.3);
        let b = guided_fast(&p, 12.0, 0.3);
        let err: f32 = a.data.iter().zip(&b.data).map(|(u, v)| (u - v).abs()).sum::<f32>() / a.len() as f32;
        assert!(err < 0.08, "{err}");
    }
}

#[cfg(test)]
mod nr_tests {
    use super::*;

    #[test]
    fn luminance_nr_reduces_noise_keeps_mean() {
        let mut img = Rgb32f::from_fn(64, 64, |x, y| {
            let n = (((x * 7919 + y * 104729) % 97) as f32 / 97.0 - 0.5) * 0.06;
            [0.2 + n; 3]
        });
        let var = |im: &Rgb32f| {
            let m = im.data.iter().map(|p| p[1]).sum::<f32>() / im.len() as f32;
            (im.data.iter().map(|p| (p[1] - m).powi(2)).sum::<f32>() / im.len() as f32, m)
        };
        let (v0, m0) = var(&img);
        let mut s = DevelopSettings::default();
        s.detail.nr_luminance = 80.0;
        denoise(&mut img, &s, 1.0, None);
        let (v1, m1) = var(&img);
        assert!(v1 < v0 * 0.5, "{v0} -> {v1}");
        assert!((m1 - m0).abs() < 0.01);
    }
}

#[cfg(test)]
mod frame_proxy_tests {
    use super::*;

    /// Highlights' range is measured on the tones it adjusts: with the camera's local tone mapping on, the range proxy
    /// gets the same gain as the render before its base (review on #4100).
    #[test]
    fn the_range_is_measured_after_the_local_tone_map() {
        use lightcraft_raw::gaintable::{GainTableMap, SourcePlacement};
        let src = Rgb32f::from_fn(192, 128, |x, y| {
            let t = 0.02 + 0.2 * ((x * 5 + y * 3) % 192) as f32 / 192.0;
            [t, t, t]
        });
        // a gain rising from 1 at the left of the frame to 4 at the right
        let local_tone = crate::local_tone::LocalTone {
            map: GainTableMap {
                points_v: 1,
                points_h: 2,
                points_n: 1,
                spacing_v: 1.0,
                spacing_h: 1.0,
                origin_v: 0.0,
                origin_h: 0.0,
                weights: [1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0, 0.0, 0.0],
                gamma: 1.0,
                gains: vec![1.0, 4.0],
            },
            placement: SourcePlacement { rect: [0.0, 0.0, 1.0, 1.0], orientation: lightcraft_geom::Orientation::Normal },
        };
        let info = SourceInfo { raw: true, local_tone: Some(Arc::new(local_tone)), ..Default::default() };
        let mut s = DevelopSettings { process: Process::V19.version(), ..Default::default() };
        s.light.highlights = -60.0;
        let range = |on: bool| {
            let mut s = s.clone();
            s.profile.camera_local_tone = on;
            let frame = crate::frame_for(&src, &info, &s, true);
            frame_range(&src, &info, &s, &frame, 96, 64).expect("a range")
        };
        let (off, on) = (range(false), range(true));
        // the brightened right lifts the top of the range by up to log2(4) = 2 stops, the dark end by less
        assert!(on.hi - off.hi > 1.0, "{off:?} -> {on:?}");
        assert!(on.hi - off.hi > on.lo - off.lo, "{off:?} -> {on:?}");
    }

    /// The cached frame range is always the one the settings would measure: a white balance or crop change measures
    /// again, an exposure change (which the range does not depend on) reuses it.
    #[test]
    fn the_cached_range_follows_what_it_depends_on() {
        let src = Rgb32f::from_fn(192, 128, |x, y| {
            let t = 0.01 + 0.4 * ((x * 7 + y * 5) % 192) as f32 / 192.0;
            [t, t * 0.8, t * 0.5]
        });
        let info = SourceInfo { raw: true, ..Default::default() };
        let base = DevelopSettings { process: Process::V19.version(), ..Default::default() };
        let mut variants = vec![base.clone()];
        for change in [
            (|s: &mut DevelopSettings| s.light.exposure = 1.5) as fn(&mut DevelopSettings),
            |s| s.wb.temp = 3200.0,
            |s| s.wb.tint = 40.0,
            |s| s.crop.flip_h = true,
        ] {
            let mut s = base.clone();
            change(&mut s);
            variants.push(s);
        }
        for s in variants.iter().chain(variants.iter()) {
            let frame = crate::frame_for(&src, &info, s, true);
            assert_eq!(frame_range(&src, &info, s, &frame, 96, 64), frame_range_uncached((&src).into(), &info, s, &frame, 96, 64));
        }
    }

    /// A zoomed window of a converted negative estimates the airlight from the positive, as the
    /// whole-frame render it stands in for does.
    #[test]
    fn the_airlight_proxy_of_a_negative_is_the_positive() {
        let info = SourceInfo::default();
        let scan = Rgb32f::from_fn(300, 200, |x, _| {
            let t = 0.08 + 0.5 * x as f32 / 300.0;
            [t, t * 0.6, t * 0.3]
        });
        let mut s = DevelopSettings::default();
        let frame = crate::frame_for(&scan, &info, &s, true);
        let plain = frame_airlight(&scan, &info, &s, &frame, 48, 32);
        s.film_negative.enabled = true;
        let converted = frame_airlight(&scan, &info, &s, &frame, 48, 32);
        let mut positive = frame.sample(&scan, 48, 32);
        crate::negative::apply_in(&mut positive, &s, Some(&frame));
        white_balance(&mut positive, &info, &s);
        let ppl = frame.px_per_long(48);
        let want = airlight(&dark_plane(&positive, (0.02 * ppl).max(1.0) as f32, dehaze_patch_radius(&s, ppl)));
        assert_eq!(converted.to_bits(), want.to_bits());
        assert_ne!(converted.to_bits(), plain.to_bits());
    }

    /// The frame context of a converted negative is read from the positive, as the whole-frame
    /// render it stands in for does.
    #[test]
    fn the_context_proxy_of_a_negative_is_the_positive() {
        let info = SourceInfo::default();
        let scan = Rgb32f::from_fn(300, 200, |x, _| {
            let t = 0.08 + 0.5 * x as f32 / 300.0;
            [t, t * 0.6, t * 0.3]
        });
        let mut s = DevelopSettings::default();
        let frame = crate::frame_for(&scan, &info, &s, true);
        let plain = frame_context(&scan, &info, &s, &frame, 48, 32);
        s.film_negative.enabled = true;
        let converted = frame_context(&scan, &info, &s, &frame, 48, 32);
        let mut positive = frame.sample(&scan, 48, 32);
        crate::negative::apply_in(&mut positive, &s, Some(&frame));
        white_balance(&mut positive, &info, &s);
        let want = gaussian(&positive.map(log_lum), (crate::proraw::LR_CONTEXT_SIGMA as f64 * frame.px_per_long(48)).max(1.0) as f32);
        assert!(converted.data.iter().zip(&want.data).all(|(a, b)| a.to_bits() == b.to_bits()));
        assert!(converted.data.iter().zip(&plain.data).any(|(a, b)| a.to_bits() != b.to_bits()));
    }

    /// (Contrast lowers the filter's edge threshold here, [`nr_params`]: 1.4 times the texture on this checkerboard.)
    #[test]
    fn nr_contrast_keeps_fine_texture() {
        let src = Rgb32f::from_fn(48, 16, |x, y| {
            let n = if (x + y) % 2 == 0 { 0.12 } else { -0.12 };
            [0.3 + n; 3]
        });
        let mut flat = DevelopSettings::default();
        flat.detail.nr_luminance = 100.0;
        let mut held = flat.clone();
        held.detail.nr_contrast = 100.0;
        let mut a = src.clone();
        let mut b = src.clone();
        denoise(&mut a, &flat, 1.0, None);
        denoise(&mut b, &held, 1.0, None);
        let spread = |img: &Rgb32f| {
            let row: Vec<f32> = (8..40).map(|x| img.get(x, 8)[0]).collect();
            let mean = row.iter().sum::<f32>() / row.len() as f32;
            row.iter().map(|v| (v - mean).abs()).sum::<f32>()
        };
        assert!(spread(&b) > spread(&a) * 1.3, "contrast {} vs flat {}", spread(&b), spread(&a));
    }
}
