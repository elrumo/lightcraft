//! The per-pixel stage: everything after the spatial planes are ready, in one parallel pass.

use lightcraft_color::Map3;
use lightcraft_color::Mat3;
use lightcraft_color::luminance_2020;
use lightcraft_color::spline::{Lut1, MonotoneCurve};
use lightcraft_color::transfer::{linear_to_srgb, srgb_to_linear};
use lightcraft_develop::{DevelopSettings, GrainStyle, LocalAdjustments, Process, ToneCurve, VignetteStyle};
use lightcraft_geom::Point;
use lightcraft_raster::Rgba8;

use crate::colorops::ColorOps;
use crate::geometry::Frame;
use crate::local::log_lum;
use crate::output::{DeepImage, DeepSamples, OutputDepth, OutputSpace, OutputTrc};
use crate::tone::{CHROMA_N, ToneMap};
use crate::{Prepared, SourceInfo, for_rows};

/// Capture sharpening's change of log2 luminance (process V3) for `det`, log luminance less its
/// blur ([`crate::local::Capture`], weighted): `sp` the amount (and a mask's Sharpness), `detail`
/// the Detail slider (0..1: what strong edges get of it, where halos would show; fine texture gets
/// all), `mask` the Masking slider (0..1: only edges stronger than it). The GPU kernel mirrors it.
#[inline]
pub(crate) fn capture_delta(sp: f32, det: f32, detail: f32, mask: f32) -> f32 {
    let a = det.abs();
    sp * 1.3 * det.clamp(-0.8, 0.8) * sharpen_mask_weight(mask, a) * capture_keep(detail, a)
}

/// What a strong edge (`a`, the size of its detail in EV) keeps of capture sharpening under Detail
/// `detail` (0..1): all of it for fine texture, only `detail` of it where halos would show.
#[inline]
pub(crate) fn capture_keep(detail: f32, a: f32) -> f32 {
    detail + (1.0 - detail) * (1.0 - smooth(0.15, 1.0, a))
}

#[inline]
fn smooth(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// How much of the sharpening a pixel gets (0..1) under Masking `masking` (0..1), from its fine
/// detail `det` (log luminance minus its texture blur): 1 everywhere at 0, only stronger edges
/// as it rises. The GPU kernel (`finish.wgsl`) computes the same; Alt-drag on Masking shows it
/// ([`crate::Overlay::SharpenMask`]).
#[inline]
pub fn sharpen_mask_weight(masking: f32, det: f32) -> f32 {
    if masking > 0.0 { smooth(masking * 0.25, masking * 0.25 + 0.15, det.abs()) } else { 1.0 }
}

/// A point curve as a table of `n` entries: the natural spline through its points, which can overshoot between them,
/// clipped to the graph as Lightroom clips it.
pub(crate) fn point_curve_lut(points: &[Point], n: usize) -> Lut1 {
    let pts: Vec<(f64, f64)> = points.iter().map(|q| (q.x, q.y)).collect();
    let mut l = MonotoneCurve::natural(&pts).to_lut(n);
    l.v.iter_mut().for_each(|v| *v = v.clamp(0.0, 1.0));
    l
}

/// Parametric region curve (encoded domain) composed with the master point curve.
pub(crate) fn curve_luts(c: &ToneCurve) -> Option<[Lut1; 3]> {
    let parametric = c.highlights != 0.0 || c.lights != 0.0 || c.darks != 0.0 || c.shadows != 0.0;
    let master = !ToneCurve::point_curve_is_identity(&c.master);
    let chans = [&c.red, &c.green, &c.blue].map(|p| !ToneCurve::point_curve_is_identity(p));
    if !parametric && !master && !chans.iter().any(|b| *b) {
        return None;
    }
    const N: usize = 1024;
    let mut base = crate::curve::ParametricCurve::new(c).to_lut();
    if master {
        base = point_curve_lut(&c.master, N).compose_len(&base, N);
    }
    let per = [&c.red, &c.green, &c.blue];
    Some(std::array::from_fn(|i| {
        if chans.get(i).copied().unwrap_or(false) {
            per.get(i).map_or_else(|| base.clone(), |p| point_curve_lut(p, N).compose_len(&base, N))
        } else {
            base.clone()
        }
    }))
}

/// The space the tone curves work in, as Lightroom's do: ProPhoto's primaries under the sRGB curve. Fitted to
/// Lightroom's exports of six cameras with red / green / blue curves against the same photos without them, curves on
/// sRGB's own primaries gave a third of Lightroom's change in chroma (mean ΔE 9.0 against 3.4 here;
/// `docs/lightroom-preset-fit.md`). The matrices take the working space (linear Rec. 2020) there and back; the GPU
/// kernel gets the same numbers (`gpu/src/ctx.rs`).
/// The third value is that space's luminance weights, which Refine Saturation pivots on there.
pub fn curve_space() -> ([[f32; 3]; 3], [[f32; 3]; 3], [f32; 3]) {
    let m = lightcraft_color::REC2020.to_space(&lightcraft_color::PROPHOTO);
    let back = m.inverse().unwrap_or(Mat3::IDENTITY);
    (m.to_f32(), back.to_f32(), lightcraft_color::PROPHOTO.luma().map(|v| v as f32))
}

/// Curve `l` at an encoded `x`; above white it continues with slope 1 from its end point.
#[inline]
fn curve_past_white(l: &Lut1, x: f32) -> f32 {
    if x > 1.0 { l.eval(1.0) + (x - 1.0) } else { l.eval(x) }
}

/// A LUT profile's table is made for sRGB. For an output with other primaries (Display P3, a monitor's own, Adobe RGB,
/// ProPhoto, Rec. 2020) the colour goes to sRGB's primaries through these matrices (linear output → linear sRGB, and
/// back), takes the lookup there and returns, so a look is the same in a preview and in any export. `None` for sRGB
/// itself or a display whose primaries are sRGB's to within a thousandth (and for primaries that can't be inverted).
pub fn lut_space(to_out: &[[f32; 3]; 3]) -> Option<([[f32; 3]; 3], [[f32; 3]; 3])> {
    let srgb = crate::output::OutputSpace::Srgb.from_working();
    if to_out.iter().flatten().zip(srgb.iter().flatten()).all(|(a, b)| (a - b).abs() < 1e-3) {
        return None;
    }
    let m = |a: &[[f32; 3]; 3]| Mat3(a.map(|r| r.map(f64::from)));
    let (out, s) = (m(to_out), m(&srgb));
    // linear output → Rec.2020 → sRGB, and back
    Some((s.mul(&out.inverse()?).to_f32(), out.mul(&s.inverse()?).to_f32()))
}

/// The LUT profile's lookup of the display-encoded colour `e` (output primaries, sRGB curve), blended by its amount `k`,
/// then the look's Fade ([`fade_lift`]): the table sees SDR values (an HDR render keeps what is above SDR white), both in
/// sRGB's primaries when `space` says so. The GPU kernel (`finish.wgsl`, `look_through`) computes the same.
#[inline]
fn look_pixel(
    lut: Option<(&crate::lut::Lut3d, f32)>,
    lift: Option<[f32; 3]>,
    e: [f32; 3],
    space: Option<&([[f32; 3]; 3], [[f32; 3]; 3])>,
    hdr: bool,
) -> [f32; 3] {
    let through = |e: [f32; 3]| {
        let e = lut.map_or(e, |(l, k)| {
            let c = e.map3(|v| v.clamp(0.0, 1.0));
            let m = l.apply(c);
            // (an SDR render pulls towards the table's colour from where it is, an HDR one from the clamped colour)
            let from = if hdr { c } else { e };
            [e[0] + (m[0] - from[0]) * k, e[1] + (m[1] - from[1]) * k, e[2] + (m[2] - from[2]) * k]
        });
        lift.map_or(e, |f| [fade_apply(e[0], f[0]), fade_apply(e[1], f[1]), fade_apply(e[2], f[2])])
    };
    match space {
        None => through(e),
        Some((to_s, from_s)) => {
            let s = mul3(to_s, e.map3(srgb_to_linear)).map3(linear_to_srgb);
            mul3(from_s, through(s).map3(srgb_to_linear)).map3(linear_to_srgb)
        }
    }
}

/// How much of [`fade_apply`]'s change an encoded value takes: all of it at black, none from the middle up.
#[inline]
fn fade_weight(v: f32) -> f32 {
    let t = (1.0 - 2.0 * v).clamp(0.0, 1.0);
    t * t
}

/// Fade on one encoded channel: moved by `lift` as far as [`fade_weight`] lets it, never below black.
#[inline]
fn fade_apply(v: f32, lift: f32) -> f32 {
    (v + lift * fade_weight(v)).max(v.min(0.0))
}

/// How far Fade 100 lifts black, encoded. (Below 0.25 the darkest tones stay in order.)
const FADE_UP: f32 = 28.0 / 255.0;
/// The most black a look can lift that Fade takes out whole: past it the darkest tones would be stretched too far apart.
const FADE_BLACK_MAX: f32 = 0.25;

/// Fade as what [`fade_apply`] adds to each channel's black: above 0 up to [`FADE_UP`], below 0 what takes the look's own
/// black out, all of it at −100 (each channel's, so a tinted black goes to a neutral one). `None` when nothing changes: at 0,
/// and below 0 without a look that lifts black. `lut`: the profile's table and its amount.
fn fade_lift(s: &DevelopSettings, info: &SourceInfo, lut: Option<(&crate::lut::Lut3d, f32)>) -> Option<[f32; 3]> {
    let f = (s.profile.fade / 100.0).clamp(-1.0, 1.0) as f32;
    if f > 0.0 {
        return Some([f * FADE_UP; 3]);
    }
    if f == 0.0 || !f.is_finite() {
        return None;
    }
    let black = match lut {
        Some((l, k)) => l.apply([0.0; 3]).map3(|v| v * k),
        None => curve_black(&crate::profiles::effective(&DevelopSettings { profile: s.profile.clone(), ..Default::default() }, info).curve)?,
    };
    let lift = black.map3(|b| {
        let b = if b.is_finite() { b.clamp(0.0, FADE_BLACK_MAX) } else { 0.0 };
        // (what the weight leaves of it at `b` itself is `b`, so that black lands on 0)
        f * b / fade_weight(b)
    });
    lift.iter().any(|v| *v != 0.0).then_some(lift)
}

/// The black a built-in look's own curves give, sRGB-encoded in sRGB's primaries (the curves work in [`curve_space`]).
fn curve_black(c: &ToneCurve) -> Option<[f32; 3]> {
    let l = curve_luts(c)?;
    let (_, from_wide, _) = curve_space();
    let wide = std::array::from_fn(|k| l.get(k).map_or(0.0, |l| srgb_to_linear(l.eval(0.0))));
    Some(mul3(&crate::output::OutputSpace::Srgb.from_working(), mul3(&from_wide, wide)).map3(|v| linear_to_srgb(v.max(0.0))))
}

/// Vignette (post-crop) parameters.
#[derive(Clone, Copy, Debug)]
pub struct Vig {
    pub amount: f32,
    pub start: f32,
    pub width: f32,
    pub aspect_mix: f32,
    pub power: f32,
    pub highlights: f32,
    pub style: VignetteStyle,
    /// Paint renders as its own flat paint (process V25 and later); before that it renders like Color.
    pub paint_flat: bool,
    /// Darken only up to SDR white and keep the excess above it as it is: an HDR render with a profile made for SDR
    /// only ([`crate::imported::Registration::sdr_only`]), whose look's vignette must not take the headroom away.
    pub keep_headroom: bool,
}

/// A vignette's falloff over the summed per-axis terms: the direct formula's arithmetic, so a row and a column term can
/// each be computed once and every render keeps its exact values.
#[derive(Clone, Copy, Debug)]
struct VigFalloff {
    power: f32,
    sx: f32,
    sy: f32,
    start: f32,
    end: f32,
    /// The band's edges raised to the power: outside them the falloff is flat and takes no root.
    s0: f32,
    s1: f32,
}

impl VigFalloff {
    fn new(v: &Vig, aspect: f32) -> Self {
        let sx = 1.0 + (aspect - 1.0) * v.aspect_mix;
        let sy = 1.0 + (1.0 / aspect - 1.0) * v.aspect_mix;
        let end = v.start + v.width;
        Self { power: v.power, sx, sy, start: v.start, end, s0: v.start.powf(v.power), s1: end.powf(v.power) }
    }

    /// One axis's share of the distance for a normalised coordinate `c` in -1..1 (`horizontal` picks the axis).
    fn axis(&self, c: f32, horizontal: bool) -> f32 {
        let s = if horizontal { self.sx } else { self.sy };
        (c * s.max(1.0) / self.sx.max(self.sy)).abs().powf(self.power)
    }

    /// The vignette strength 0..1 from the summed axis terms.
    fn falloff(&self, s: f32) -> f32 {
        if s <= self.s0 {
            0.0
        } else if s >= self.s1 {
            1.0
        } else {
            smooth(self.start, self.end, s.powf(1.0 / self.power))
        }
    }
}

/// Build the photo's post-crop vignette parameters, or `None` when Amount is 0 (no vignette).
fn vignette(s: &DevelopSettings) -> Option<Vig> {
    let v = &s.vignette;
    (v.amount != 0.0).then(|| {
        let r = (v.roundness / 100.0) as f32;
        Vig {
            amount: (v.amount / 100.0) as f32,
            start: 0.15 + (v.midpoint / 100.0) as f32 * 0.95,
            width: 0.05 + (v.feather / 100.0) as f32 * 1.1,
            aspect_mix: ((r + 1.0) / 2.0).clamp(0.0, 1.0),
            power: if r >= 0.0 { 2.0 } else { 2.0 + (-r) * 6.0 },
            highlights: (v.highlights / 100.0) as f32,
            style: v.style,
            paint_flat: s.process.process() >= Process::V25,
            keep_headroom: false,
        }
    })
}

/// A channel value split into the part a vignette darkens and the excess above SDR white it leaves alone
/// (`keep_headroom`), or the whole value and no excess.
#[inline]
fn split_headroom(c: f32, keep_headroom: bool) -> (f32, f32) {
    if keep_headroom { (c.min(1.0), (c - 1.0).max(0.0)) } else { (c, 0.0) }
}

/// Paint Overlay's own level (process V25 and later; before it, Paint renders like Color): where a painted corner settles, as a fraction of white. Not 0 or 1,
/// because the paint has a density of its own and never quite reaches the base, which is the
/// black-point lift (and the bright-side cap) that makes this style flatten a corner instead of
/// scaling it.
const PAINT_LEVEL: f32 = 0.08;

/// Hash constants of [`grain_node`] (shared with the GPU kernel).
pub const GRAIN_HASH: [u32; 4] = [0x8da6_b343, 0xd816_3841, 0xcb1a_b31f, 0x5bd1_e995];

/// Grain lattice spacing in pixels of a 6000 px long edge at Grain Size 0 and per Size point: Lightroom's grain at
/// Size 25 on a 6000 px export has its power spectrum flat to 0.3 cycles/px and falling steeply after, which is white
/// noise on a 1.5 px lattice reconstructed with a cubic (`grain_weights`). Only Size 25 was measured; the rest of the
/// range is extrapolated linearly.
const GRAIN_CELL_BASE: f32 = 1.0;
const GRAIN_CELL_PER_SIZE: f32 = 0.02;
/// The long edge (px) the lattice spacings above are given for; a render's lattice scales with its long edge.
const GRAIN_REF_LONG: f32 = 6000.0;
/// Lattice units per output pixel (1 / the Size 25 spacing) up to which the grain keeps its full strength; above it a
/// pixel averages several lattice cells and the grain loses strength, as Lightroom's full-resolution grain does when
/// it is downsized.
const GRAIN_FULL_RES: f32 = 2.0 / 3.0;

/// Grain of an amount (0..1), Size and Roughness (0..1) for a render of `px_per_long` output pixels per long
/// edge: the strength (std of the noise at mid grey), the lattice spacing in output pixels, and the weight of
/// a coarser second layer (Roughness above 50 clumps the grain).
pub fn grain_params(amount: f32, size: f32, roughness: f32, px_per_long: f32) -> (f32, f32, f32) {
    let cell = (GRAIN_CELL_BASE + GRAIN_CELL_PER_SIZE * size * 100.0) * (0.75 + 0.5 * roughness.min(0.5)) * px_per_long / GRAIN_REF_LONG;
    let cell = cell.max(1e-4);
    // averaging `f` lattice cells per pixel leaves 1/sqrt(1 + 0.9 f²) of the strength (measured on the field)
    let f = 1.0 / cell;
    let att = ((1.0 + 0.9 * GRAIN_FULL_RES * GRAIN_FULL_RES) / (1.0 + 0.9 * f * f)).sqrt().min(1.0);
    (amount * att, cell, ((roughness - 0.5) * 0.9).max(0.0))
}

/// Std of the grain added to an encoded channel value `v` (0..1) at Grain 100, in encoded units: Lightroom's
/// measured profile (0.066 at the extremes of the range, 0.084 at mid grey).
#[inline]
pub fn grain_strength(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    0.0575 + 0.106 * v * (1.0 - v)
}

/// One lattice node's value: unit variance, triangular distribution, from a hash of its cell and the seed.
#[inline]
fn grain_node(i: i32, j: i32, seed: u32) -> f32 {
    let mut v = (i as u32).wrapping_mul(GRAIN_HASH[0]) ^ (j as u32).wrapping_mul(GRAIN_HASH[1]) ^ seed.wrapping_mul(GRAIN_HASH[2]);
    v ^= v >> 16;
    v = v.wrapping_mul(GRAIN_HASH[3]);
    v ^= v >> 13;
    v = v.wrapping_mul(0x85eb_ca6b);
    v ^= v >> 16;
    (((v & 0xffff) + (v >> 16)) as f32 * (1.0 / 32768.0) - 2.0) * 1.224_744_9
}

/// Weights of the four lattice nodes (one before, the cell's two, one after) at fraction `t` of the cell: the
/// Mitchell-Netravali cubic with B = 0.1, C = 0.45, which sums to 1 and has the flat-then-steep spectrum of
/// Lightroom's grain.
#[inline]
fn grain_weights(t: f32) -> [f32; 4] {
    let near = |x: f32| 0.966_667 + x * x * (1.4 * x - 2.35);
    let far = |x: f32| 1.933_333 + x * (-3.8 + x * (2.35 - 0.466_667 * x));
    [far(1.0 + t), near(t), near(1.0 - t), far(2.0 - t)]
}

/// Grain at lattice coordinates `(x, y)`: white noise on the lattice, reconstructed by [`grain_weights`] and
/// scaled to unit variance at every position.
#[inline]
fn grain_field(x: f32, y: f32, seed: u32) -> f32 {
    // A degenerate frame (zero-width crop) maps pixels to NaN/inf coordinates: no grain there.
    if !x.is_finite() || !y.is_finite() {
        return 0.0;
    }
    let (x0, y0) = (x.floor(), y.floor());
    let (wx, wy) = (grain_weights(x - x0), grain_weights(y - y0));
    let (i, j) = (x0 as i32, y0 as i32);
    let mut sum = 0.0;
    for (dj, wj) in wy.iter().enumerate() {
        for (di, wi) in wx.iter().enumerate() {
            sum += wi * wj * grain_node(i.wrapping_add(di as i32 - 1), j.wrapping_add(dj as i32 - 1), seed);
        }
    }
    let norm = wx.iter().map(|w| w * w).sum::<f32>() * wy.iter().map(|w| w * w).sum::<f32>();
    sum / norm.sqrt().max(1e-6)
}

/// The grain at lattice coordinates `(x, y)`: [`grain_field`] with `coarse` of a second layer three times
/// coarser (variance kept at 1).
#[inline]
fn grain_noise(x: f32, y: f32, coarse: f32, seed: u32) -> f32 {
    let g = grain_field(x, y, seed);
    if coarse > 0.0 { g * (1.0 - coarse * coarse).max(0.0).sqrt() + grain_field(x / 3.0, y / 3.0, seed ^ 0x55) * coarse } else { g }
}

/// What each channel's own noise adds to the seed (digital and colour noise; shared with the GPU kernel).
pub const GRAIN_CHANNEL: [u32; 3] = [0x9e37_79b9, 0x3c6e_f372, 0xdaa6_6d2b];

/// Std of digital and colour noise added to an encoded channel value `v` at Grain 100: a sensor's noise shows most in
/// the shadows.
#[inline]
pub fn noise_strength(v: f32) -> f32 {
    0.10 - 0.06 * v.clamp(0.0, 1.0)
}

/// The encoded pixel `e` with its grain, at lattice coordinates `(x, y)` (`docs/film-effects.md` → Grain). Film: one noise for the
/// three channels, by film grain's strength at each value. Digital: a sensor's noise, 0.8 of it the same in the three
/// channels and 0.6 each channel's own (unit variance together), by [`noise_strength`]. Color: each channel's own
/// noise on a lattice twice as coarse, less the three's mean, so a grey keeps its brightness and takes colour.
#[inline]
pub fn grain_apply(e: [f32; 3], x: f32, y: f32, amt: f32, coarse: f32, seed: u32, style: GrainStyle) -> [f32; 3] {
    match style {
        GrainStyle::Film | GrainStyle::Realistic => {
            let g = amt * grain_noise(x, y, coarse, seed);
            e.map(|v| v + g * grain_strength(v))
        }
        GrainStyle::Digital => {
            let g = 0.8 * grain_noise(x, y, coarse, seed);
            std::array::from_fn(|k| e[k] + amt * (g + 0.6 * grain_noise(x, y, coarse, seed ^ GRAIN_CHANNEL[k])) * noise_strength(e[k]))
        }
        GrainStyle::Color => {
            let c: [f32; 3] = std::array::from_fn(|k| grain_noise(x / 2.0, y / 2.0, coarse, seed ^ GRAIN_CHANNEL[k]));
            let mean = (c[0] + c[1] + c[2]) / 3.0;
            // (the three less their mean have 2/3 of the variance)
            std::array::from_fn(|k| e[k] + amt * (c[k] - mean) * 1.224_744_9 * noise_strength(e[k]))
        }
    }
}

/// The crystal grain of output row `y` (`w` pixels) when its pixels are axis-aligned; empty
/// otherwise (and without crystal grain): the pixels then take it one by one.
fn crystal_row(fp: &FinishParams, y: usize, w: usize) -> Vec<f32> {
    let Some(g) = &fp.crystal else { return Vec::new() };
    let long = fp.ow.max(fp.oh);
    let (a, b) = (fp.out_to_norm.apply(Point::new(0.5, y as f64 + 0.5)), fp.out_to_norm.apply(Point::new(1.5, y as f64 + 0.5)));
    let (gx, gy) = (a.x * fp.ow / long, a.y * fp.oh / long);
    let (dx, dy) = ((b.x - a.x) * fp.ow / long, (b.y - a.y) * fp.oh / long);
    let mut out = vec![0.0; w];
    if !g.row(gx, gy, dx, dy, &mut out) {
        out.clear();
    }
    out
}

/// Number of per-mask terms in [`mask_terms`].
pub const MASK_TERMS: usize = 21;

/// Number of alpha-weighted terms at the start of [`mask_terms`].
pub const MASK_SUMS: usize = 17;

/// Positive dehaze from process V4 (#1237; upstream's "V3") of scene-linear `c`: `dz` the strength (0..1, with a
/// local adjustment's added), `d` the dark channel over the airlight (0..1), `air` the airlight.
/// The strength acts in proportion to the slider, the transmission is floored at [`POS_DEHAZE_FLOOR`], and the veil
/// removed never exceeds [`POS_DEHAZE_VEIL`] of the pixel's darkest channel, so no pixel is pushed to black (V1 clipped
/// shadows next to bright sky from +10). The constants are fitted to Lightroom's exports of six cameras' raws at
/// Dehaze +16, +50 and +100 (rendered output only, card #439; the ease-in of #1237 made +16 act at a third of
/// Lightroom's). Lightroom also darkens haze-free photos and keeps their white, which this veil model cannot do, so +100
/// stays far from it (#439). The GPU mirrors it in `finish.wgsl`, the Apple renderer in `LocalToneKernel.swift`.
/// Sources: He, Sun, Tang, "Single Image Haze Removal Using Dark Channel Prior" (CVPR 2009), with own veil limit.
#[inline]
pub fn dehaze_v4_pixel(c: [f32; 3], dz: f32, d: f32, air: f32) -> [f32; 3] {
    let k = dz.clamp(0.0, 1.0);
    let t = (1.0 - POS_DEHAZE_STRENGTH * k * d).max(POS_DEHAZE_FLOOR);
    let veil = (air * (1.0 - t)).min(POS_DEHAZE_VEIL * c[0].min(c[1]).min(c[2]).max(0.0));
    c.map(|v| ((v - veil) / t).max(0.0))
}

/// Strength of positive dehaze: the share of a fully hazy pixel's veil removed at Dehaze +100.
pub const POS_DEHAZE_STRENGTH: f32 = 1.0;
/// The lowest transmission positive dehaze assumes (the most it divides a pixel by is its inverse).
pub const POS_DEHAZE_FLOOR: f32 = 0.12;
/// The most of a pixel's darkest channel positive dehaze removes as veil.
pub const POS_DEHAZE_VEIL: f32 = 0.9;

/// Negative dehaze (haze added) of scene-linear Rec. 2020 `c`: `dz` the strength (-1..0, with a local adjustment's added),
/// `d` the dark channel over the airlight (0..1), `air` the airlight. The pixel is pulled towards
/// `NEG_DEHAZE_TARGET · air` by `k = -dz · NEG_DEHAZE_STRENGTH · (NEG_DEHAZE_FLOOR + (1 - NEG_DEHAZE_FLOOR) · d)` in the
/// space of `c^(1 / NEG_DEHAZE_GAMMA)` (close to a blend in log light: the darks lift little more than the mids, and the
/// highlights below the target lift too), then its colour is taken towards the grey of its new luminance by the factor
/// `(1 - k)^NEG_DEHAZE_DESATURATE` (more than the blend alone takes out, and never past grey). The constants are
/// fitted to Lightroom's exports of six cameras' raws at Dehaze -16 (ILCE-6000, ILCE-6700, EOS RP, X-A5, D70, E-1;
/// rendered output only, card #387), on the Apple renderer's display and scene paths together. The GPU mirrors it in
/// `finish.wgsl`, the Apple renderer in `LocalToneKernel.swift`.
#[inline]
pub fn add_haze(c: [f32; 3], dz: f32, d: f32, air: f32) -> [f32; 3] {
    let k = (-dz).clamp(0.0, 1.0) * NEG_DEHAZE_STRENGTH * (NEG_DEHAZE_FLOOR + (1.0 - NEG_DEHAZE_FLOOR) * d);
    let ig = 1.0 / NEG_DEHAZE_GAMMA;
    let t = (air * NEG_DEHAZE_TARGET).max(0.0).powf(ig);
    let h = c.map(|v| (v.max(0.0).powf(ig) * (1.0 - k) + t * k).powf(NEG_DEHAZE_GAMMA));
    let y = luminance_2020(h);
    let s = (1.0 - k).max(0.0).powf(NEG_DEHAZE_DESATURATE);
    h.map(|v| (y + (v - y) * s).max(0.0))
}

/// The gamma of [`add_haze`]'s blend.
pub const NEG_DEHAZE_GAMMA: f32 = 8.4;
/// Strength of negative dehaze: the share of the target blended in at Dehaze -100 over a fully hazy pixel.
pub const NEG_DEHAZE_STRENGTH: f32 = 0.9;
/// The share of [`NEG_DEHAZE_STRENGTH`] a pixel with no haze of its own (dark channel 0) still takes.
pub const NEG_DEHAZE_FLOOR: f32 = 0.37;
/// The haze [`add_haze`] blends towards, as a multiple of the airlight.
pub const NEG_DEHAZE_TARGET: f32 = 1.52;
/// The exponent of [`add_haze`]'s desaturation: a pixel keeps `(1 - k)^NEG_DEHAZE_DESATURATE` of its colour around grey.
pub const NEG_DEHAZE_DESATURATE: f32 = 0.56;
/// Positive Highlights gain (log2 luminance per unit of the slider; a negative one pulls by 0.6, Shadows lift by 1.07).
/// Highlights weigh base luminance from −3.3 to +4.5 EV over grey and Shadows from +1.05 down to −2.15 EV: fitted to
/// Lightroom's exports of one raw at ±54 and ±100 (its display luminance per tone band before and after each slider).
/// The top of the Highlights window is held at +4.5 EV, past that raw's brightest sky (+1.6 EV), and above +1.6 EV a
/// negative Highlights' gain grows back towards 1.7 ([`highlights_down`]), so blown areas still recover.
pub const HIGHLIGHTS_UP: f32 = 0.55;

/// Negative Highlights' gain at log luminance `l` (EV over grey, exposed): Lightroom's 0.6 over the tones its exports
/// measured, rising to 1.7 by +3 EV, where they had nothing (a clipped light must still come down below white). The
/// pixel loop passes the larger of the base and the pixel: a bright pixel beside a dark edge keeps its gain (no halo),
/// a dark twig in a bright sky takes its surroundings' (its contrast stays).
pub fn highlights_down(l: f32) -> f32 {
    0.6 + 1.1 * smooth(1.6, 3.0, l)
}

/// A mask's local adjustments as the per-pixel stage uses them (alpha-weighted sums), in order:
/// exposure, temp, tint, contrast, highlights, shadows, whites, blacks, texture, clarity, dehaze,
/// saturation, hue, sharpness, noise, moiré, defringe, then the colour overlay: on (0/1), cos and
/// sin of its OkLCh hue, and its strength.
pub fn mask_terms(j: &LocalAdjustments) -> [f32; MASK_TERMS] {
    let (on, cos, sin, amt) = if j.color_sat > 0.0 {
        let hue = crate::colorops::oklch_hue_of_srgb_hue(j.color_hue);
        (1.0, hue.cos(), hue.sin(), (j.color_sat / 100.0) as f32)
    } else {
        (0.0, 0.0, 0.0, 0.0)
    };
    [
        j.exposure as f32,
        (j.temp / 100.0) as f32,
        (j.tint / 100.0) as f32,
        (j.contrast / 100.0) as f32,
        (j.highlights / 100.0) as f32,
        (j.shadows / 100.0) as f32,
        (j.whites / 100.0) as f32,
        (j.blacks / 100.0) as f32,
        (j.texture / 100.0) as f32,
        (j.clarity / 100.0) as f32,
        (j.dehaze / 100.0) as f32,
        (j.saturation / 100.0) as f32,
        (j.hue / 100.0) as f32 * 0.6,
        (j.sharpness / 100.0) as f32,
        (j.noise / 100.0) as f32,
        (j.moire / 100.0) as f32,
        (j.defringe / 100.0) as f32,
        on,
        cos,
        sin,
        amt,
    ]
}

/// Process V29's camera-chroma bound (`monotone_chroma`).
#[derive(Clone, Copy, Debug)]
pub struct ChromaBound {
    /// Linear Rec.2020 → linear sRGB, the gamut the bound is taken against whatever the destination.
    pub reference: [[f32; 3]; 3],
    /// Largest rise and fall of the fitted chroma's slope: a ray that allows both keeps the fit.
    pub need: [f32; 2],
    /// The camera look's fitted chroma scales by display luminance ([`crate::tone::CameraTone::chroma`]).
    /// [`FinishParams::tone`] leaves them out, so its own chroma scales are the edit's alone.
    pub knots: [f32; CHROMA_N],
}

impl ChromaBound {
    fn new(knots: [f32; CHROMA_N]) -> Self {
        Self { reference: OutputSpace::Srgb.from_working(), need: chroma_slopes(&knots), knots }
    }
}

/// Everything the per-pixel stage computes once per render: the CPU loop below and the GPU kernel
/// (`lightcraft-gpu`) both read their parameters from here, so the two cannot drift apart.
pub struct FinishParams {
    /// A `.cube` LUT profile and its amount (0..2), applied to the display-encoded colour. Private:
    /// the LUT a render applies is [`Self::lut`] (this one, else the profile's colour table baked
    /// on first use), so no reader can take this field for the whole answer.
    cube: Option<(std::sync::Arc<crate::lut::Lut3d>, f32)>,
    /// The colour table of the profile and the Amount it is baked at: [`Self::lut`] resamples it
    /// for `to_out` with its Amount baked in (amount 1), once `to_out` is final.
    pub table: Option<TableAt>,
    /// [`Self::table`]'s bake, made on first use ([`Self::lut`]) and forgotten when `to_out` changes
    /// ([`Self::for_display`]): a bake per Amount is what an Amount drag costs, so parameters built for
    /// the output space and then turned to a display's (or never asked for their LUT: colour
    /// sampling, curve input) don't bake one they don't use.
    baked: std::sync::OnceLock<Option<(std::sync::Arc<crate::lut::Lut3d>, f32)>>,
    /// Fade, after the look and before the grain: what it adds to each channel's black ([`fade_lift`]).
    pub fade: Option<[f32; 3]>,
    pub tone: ToneMap,
    /// V29's bound on the camera chroma along each colour ray, with that chroma. Absent on older
    /// processes, when the camera supplies no chroma correction and when the tone
    /// map applies per channel ([`Self::rgb_tone`]).
    pub chroma_bound: Option<ChromaBound>,
    /// The tone map applies hue preserving on linear ProPhoto channels ([`crate::default_tone::rgb_tone`]) instead
    /// of scaling by luminance: process V19 with the fitted default curve ([`crate::default_tone`]), or process V24
    /// with an imported profile's own curve ([`SourceInfo::camera_tone_rgb`]), which Adobe applies that way (#5147).
    pub rgb_tone: bool,
    /// Apple ProRAW's tone in Lightroom's chain for process V18 ([`crate::proraw`]). When present,
    /// CPU and GPU use its tables in place of the normal tone map.
    pub proraw: Option<crate::proraw::ProRawMap>,
    /// Highlights / Shadows as Lightroom applies them there, after the tone map; the base plane is
    /// then the neighbourhood blur ([`crate::proraw::LR_CONTEXT_SIGMA`]) and `hl` / `sh` are 0.
    pub lr_hs: Option<crate::proraw::LrHs>,
    pub ops: ColorOps,
    /// The channel mixer and calibration primaries as one matrix (row-major, linear Rec.2020,
    /// [`crate::colorops::scene_colour_matrix`]) and the shadows tint (−3..3).
    pub calib: Option<[[f32; 3]; 3]>,
    pub shadow_tint: f32,
    /// Tone curves (parametric ∘ point, per channel) on encoded values, 1024 entries each.
    pub curves: Option<[Lut1; 3]>,
    /// Process V19's colour mixer (it replaces the mixer in `ops`).
    pub mixer_stage: Option<crate::mixer_stage::MixerStage>,
    /// Process V19's Whites and tone curves (they replace `curves`, which stays `None` from V19 on).
    pub curve_stage: Option<crate::curve_stage::CurveStage>,
    /// A curve-input sample ([`crate::curve_input`]) under V19 is taken where the curve stage reads: right after it, as
    /// sRGB-encoded linear ProPhoto, before the colour tools and the output.
    pub sample_at_curve_stage: bool,
    /// Refine Saturation as 0..1 (1 = the curves' own saturation).
    pub refine_sat: f32,
    pub vig: Option<Vig>,
    /// Linear Rec.2020 → linear output RGB, the output's luminance weights (gamut mapping) and its
    /// encoding curve (see [`crate::output`]).
    pub to_out: [[f32; 3]; 3],
    pub out_luma: [f32; 3],
    pub out_trc: OutputTrc,
    /// Soft proofing (the GPU kernel reads the same parameters).
    pub proof: Option<crate::output::ProofParams>,
    pub hl: f32,
    pub sh: f32,
    /// Process V19: Highlights acts relative to the frame's tonal range, exposure included ([`crate::hs_range`]).
    pub hs_range: Option<crate::hs_range::FrameRange>,
    pub clar: f32,
    pub tex: f32,
    pub dehaze: f32,
    /// Dehaze's process-V4 response ([`dehaze_v4_pixel`]) instead of V1's.
    pub dehaze_v4: bool,
    /// Refinements made while the fork had no process versions, from V5 on.
    pub fork_refinements: bool,
    pub sharpen: f32,
    pub sharpen_mask: f32,
    /// Sharpening reads the texture band (before process V3); from V3 it reads the capture plane.
    pub band_sharpen: bool,
    /// Capture sharpening's parameters (from V3, when the render has its plane: the GPU kernel's).
    pub capture: Option<crate::local::Capture>,
    /// Airlight after and before exposure, exposure gain and EV (see [`crate::Prepared`]).
    pub air: f32,
    pub air_pre: f32,
    pub gain: f32,
    /// Process V23's Exposure on a display-referred source: the channel level past which a brightening gain (the
    /// global one, and a brush or mask's local Exposure) is compressed towards white instead of clipping
    /// ([`expose`], [`EXPOSURE_KNEE`]); 0 when off (raws, which have their tone curve's roll-off, renders whose peak
    /// is above 1 (HDR with headroom; HDR on with 0 EV of headroom has a peak of 1 and takes it), and processes
    /// before V23). A gain of 1 or less is a plain gain whatever the knee.
    pub expo_knee: f32,
    pub ev: f32,
    /// How far (EV) the Shadows window sits below where it sits for a photo of [`SHADOW_KEY_REF`]'s key ([`shadow_window_shift`]).
    pub sh_shift: f32,
    /// Grain: strength, lattice spacing (output px), coarse layer weight, seed (see [`grain_params`]), and what it is.
    /// The grain of V1 to V7, and from V8 that of the digital and colour noise styles.
    pub grain: Option<(f32, f32, f32, u32, GrainStyle)>,
    /// Film grain from crystal layers ([`crate::crystal`], process V8 on, the film style): in place of `grain`.
    pub crystal: Option<crate::crystal::CrystalGrain>,
    /// Output px → normalized oriented coordinates.
    pub out_to_norm: lightcraft_geom::Affine,
    pub ow: f64,
    pub oh: f64,
    pub w: usize,
    pub h: usize,
    pub px_per_long: f64,
    /// The window's offset and the whole output's size (pixels): `(0, 0, w, h)` unless windowed.
    pub view: [f32; 4],
    /// Peak linear output relative to SDR white: 1 for SDR renders; `2^max_ev` for an HDR render
    /// ([`OutputDepth::F32Hdr`] with HDR on), which keeps values above 1 instead of clipping them.
    pub peak: f32,
}

/// What [`FinishParams::new`] reads.
pub struct FinishParamsInput<'a> {
    pub settings: &'a DevelopSettings,
    pub frame: &'a Frame,
    pub info: &'a SourceInfo,
    pub image_size: (usize, usize),
    pub px_per_long: f64,
    /// The airlight before exposure ([`crate::Prepared::air`]).
    pub air_pre: f32,
    /// The whole photo's key ([`crate::Plan::shadow_key`]), which places the Shadows window ([`shadow_window_shift`]).
    pub shadow_key: Option<f32>,
    /// The whole frame's tonal range before exposure ([`crate::Plan::hs_range`]).
    pub hs_range: Option<crate::hs_range::FrameRange>,
    pub space: OutputSpace,
    /// A draft render (a drag, [`crate::Quality::Draft`]): see [`crate::crystal::CrystalGrain::draft`].
    pub draft: bool,
    /// The profile's imported look put something in `settings` ([`crate::Plan::profile_look_applied`]).
    pub profile_look_applied: bool,
}

/// The key ([`crate::local::frame_key`]) of the photo the Shadows window was fitted on, a bright Sony ILCE-6000 street (median L*
/// 74, key -0.02 EV), where Lightroom's Shadows +100 lifts the darks and mids by 15-18 L*: there the window does not move.
pub const SHADOW_KEY_REF: f32 = 0.0;
/// How far the Shadows window follows a photo's key away from [`SHADOW_KEY_REF`] (EV per EV), and how much Exposure counts in that key.
/// Fitted to Lightroom's exports of a low-key Canon EOS R6 street at dusk (median L* 20, key -2.7 EV) with Shadows +76 and +100 at
/// Exposure -1, 0 and +1.37: Lightroom lifts its darks by 0.3-4.5 L*, a window that stayed put lifted the whole photo by 8-22 L*
/// (mean error 12.4 L* by tone band), this one is 0.6 L* off.
pub const SHADOW_KEY_FOLLOW: f32 = 1.25;
pub const SHADOW_KEY_EV: f32 = 0.7;

/// How far (EV) the Shadows window moves for a photo whose key ([`crate::local::frame_key`], before exposure) is `key` at Exposure
/// `ev`: Lightroom's Shadows lifts what is dark *in the photo*, not a fixed brightness. 0 without a key.
// ponytail: the window only moves down, for photos darker than the bright one it was fitted on; whether Lightroom's moves up for a
// brighter photo was not measured (add it with exports of a high-key photo)
pub fn shadow_window_shift(key: Option<f32>, ev: f32) -> f32 {
    let Some(k) = key.filter(|k| k.is_finite()) else { return 0.0 };
    let shift = SHADOW_KEY_FOLLOW * (k + SHADOW_KEY_EV * ev - SHADOW_KEY_REF);
    if shift.is_finite() { shift.clamp(-6.0, 0.0) } else { 0.0 }
}

impl FinishParams {
    /// Parameters for a render into the input's space.
    pub fn new(input: FinishParamsInput<'_>) -> FinishParams {
        let FinishParamsInput {
            settings: s,
            frame,
            info,
            image_size: (w, h),
            px_per_long,
            air_pre,
            shadow_key,
            hs_range,
            space,
            draft,
            profile_look_applied,
        } = input;
        let effects = s.section_enabled("effects");
        let (clar, tex, dehaze) = if effects {
            ((s.effects.clarity / 100.0) as f32, texture_slider(s.effects.texture, s.process.process()), (s.effects.dehaze / 100.0) as f32)
        } else {
            (0.0, 0.0, 0.0)
        };
        let ev = s.light.exposure as f32;
        let gain = 2f32.powf(ev);
        // A degenerate frame (zero-width crop, zero scale) has no finite grain mapping: skip grain (CPU and GPU).
        let out_to_norm = frame.out_to_norm(w, h);
        let finite_frame = px_per_long.is_finite()
            && px_per_long > 0.0
            && frame.ow.is_finite()
            && frame.oh.is_finite()
            && frame.ow.max(frame.oh) > 0.0
            && out_to_norm.0.iter().all(|v| v.is_finite());
        let grain_on = s.grain.amount > 0.0 && effects && finite_frame;
        // from V8 film grain is grown from crystal layers (on any process in the realistic style, newer than all of
        // them); the noise styles keep the lattice
        let crystal_grain = match s.grain.style {
            GrainStyle::Film => s.process.process() >= Process::V8,
            GrainStyle::Realistic => true,
            GrainStyle::Digital | GrainStyle::Color => false,
        };
        let crystal = if grain_on && crystal_grain {
            let g = if draft {
                crate::crystal::CrystalGrain::draft(&s.grain, px_per_long)
            } else {
                crate::crystal::CrystalGrain::new(&s.grain, px_per_long)
            };
            g.map(|g| g.of_photo(info.film_salt))
        } else {
            None
        };
        let grain = (grain_on && !crystal_grain).then(|| {
            let (amt, cell, coarse) =
                grain_params((s.grain.amount / 100.0) as f32, (s.grain.size / 100.0) as f32, (s.grain.roughness / 100.0) as f32, px_per_long as f32);
            (amt, cell, coarse, s.grain.seed, s.grain.style)
        });
        let calibration = s.section_enabled("calibration");
        let peak = s.hdr.peak();
        let expo_knee = if s.process.process() >= Process::V23 && !info.raw && peak <= 1.0 { EXPOSURE_KNEE } else { 0.0 };
        let l = &s.light;
        let lr = crate::proraw::active(s, info);
        let lr_hs = lr.and_then(|_| crate::proraw::LrHs::new(l.highlights, l.shadows));
        let proraw = lr.map(|t| crate::proraw::ProRawMap::new(t, l.exposure, l.contrast, l.whites, l.blacks, lr_hs.is_some(), peak));
        // (from the job's snapshot of the imported profiles, never a later lookup)
        let cube = crate::lut::resolve(info, &s.profile.id).map(|l| (l, (s.profile.amount / 100.0).clamp(0.0, 2.0) as f32));
        let table = if cube.is_some() { None } else { table_at(s, info) };
        FinishParams {
            peak,
            fade: fade_lift(s, info, cube.as_ref().map(|(l, k)| (l.as_ref(), *k))),
            chroma_bound: bounded_look(s, info).map(ChromaBound::new),
            // the channel mixer and the calibration primaries, composed (each only when its section is on)
            calib: crate::colorops::scene_colour_matrix(s),
            // (past the slider's own range for a body whose Lightroom tint is stronger: `controls::SHADOWS_TINT_STORED`)
            shadow_tint: if calibration { (s.calibration.shadows_tint / 100.0).clamp(-3.0, 3.0) as f32 } else { 0.0 },
            tone: base_tone(s, info, peak),
            rgb_tone: per_channel_tone(s, info),
            cube,
            table,
            baked: std::sync::OnceLock::new(),
            ops: ColorOps::new(s),
            curves: if s.process.process() < Process::V19 { curve_luts(&s.curve) } else { None },
            mixer_stage: crate::mixer_stage::MixerStage::new(s),
            sample_at_curve_stage: false,
            curve_stage: curve_stage_for(s, proraw.is_some()),
            refine_sat: (s.curve.refine_saturation / 100.0).clamp(0.0, 1.0) as f32,
            vig: if effects {
                // (a profile made for SDR only shapes the range up to SDR white: its photo's vignette leaves the HDR
                // headroom above it, from the job's snapshot of the imported profiles; only while the profile is in
                // the render: at an Amount that applies none of it, or when the photo's own point curve blocks all of
                // it, the photo's own vignette is as without it)
                let sdr_only = peak > 1.0
                    && info.profiles.get(&s.profile.id).is_some_and(|p| p.sdr_only && p.applied_to(profile_look_applied, s.profile.amount));
                vignette(s).map(|v| Vig { keep_headroom: sdr_only, ..v })
            } else {
                None
            },
            to_out: space.from_working(),
            out_luma: space.luma(),
            out_trc: space.trc(),
            proof: None,
            hl: if proraw.is_some() { 0.0 } else { (s.light.highlights / 100.0) as f32 },
            sh: if proraw.is_some() { 0.0 } else { (s.light.shadows / 100.0) as f32 },
            hs_range: hs_range.filter(|_| crate::hs_range::wanted(s)).map(|r| r.shifted(ev)),
            proraw,
            lr_hs,
            clar,
            tex,
            dehaze,
            dehaze_v4: s.process.process() >= Process::V4,
            // (and every process after V5 keeps them)
            fork_refinements: s.process.process() >= Process::V5,
            sharpen: (s.detail.sharpen_amount / 150.0) as f32,
            sharpen_mask: (s.detail.sharpen_masking / 100.0) as f32,
            band_sharpen: !crate::local::capture_process(s),
            capture: None,
            air: air_pre * gain,
            air_pre,
            gain,
            expo_knee,
            ev,
            sh_shift: shadow_window_shift(shadow_key, ev),
            grain,
            crystal,
            out_to_norm,
            ow: frame.ow,
            oh: frame.oh,
            w,
            h,
            px_per_long,
            view: frame.view.map_or([0.0, 0.0, w as f32, h as f32], |v| [v.x as f32, v.y as f32, v.full_w as f32, v.full_h as f32]),
        }
    }

    /// Render into a display's primaries (sRGB curve) instead of the output space, soft proof
    /// included (see [`crate::DisplaySpace`]).
    pub fn for_display(&mut self, d: &crate::DisplaySpace, proof: Option<crate::Proof>) {
        self.to_out = d.from_working;
        self.out_luma = d.luma;
        self.out_trc = OutputTrc::Srgb;
        self.proof = proof.map(|pr| pr.params_display(d));
        // (the table is baked for the display when the render reads it)
        self.baked = std::sync::OnceLock::new();
    }

    /// The LUT the render applies, with its amount: the `.cube` profile's, else the colour table's baked
    /// for `to_out` ([`crate::color_table::ColorTable::bake`]), made on first use.
    pub fn lut(&self) -> Option<&(std::sync::Arc<crate::lut::Lut3d>, f32)> {
        self.cube.as_ref().or_else(|| {
            self.baked.get_or_init(|| self.table.as_ref().and_then(|t| t.table.bake(&self.to_out, t.k, t.top(self.peak))).map(|l| (l, 1.0))).as_ref()
        })
    }

    /// Whether `lut` is a colour table that clips to its space ([`crate::color_table::Gamut::Clip`]):
    /// in HDR its result stays as it is (within the table's space), where a `.cube` LUT or an
    /// extending table carries the part of the colour above SDR white over. A profile made for
    /// SDR only ([`crate::imported::Registration::sdr_only`]) never clips the headroom away: its
    /// table shapes the range up to SDR white and the part above is carried over.
    pub fn lut_clips(&self) -> bool {
        self.table.as_ref().is_some_and(|t| !t.sdr_only && t.table.gamut == crate::color_table::Gamut::Clip)
    }

    /// For a colour table that clips ([`Self::lut_clips`]): the matrices an HDR render holds a colour to the table's
    /// space with before the lookup ([`crate::color_table::ClipSpace::hold`]); `None` for any other LUT.
    pub fn lut_clip_space(&self) -> Option<crate::color_table::ClipSpace> {
        self.table.as_ref().filter(|_| self.lut_clips()).map(|t| t.table.clip_space(&self.to_out))
    }
}

/// A profile's colour table as a render applies it.
pub struct TableAt {
    pub table: std::sync::Arc<crate::color_table::ColorTable>,
    /// The Amount it is baked at.
    pub k: f64,
    /// Its profile is made for SDR only (see [`FinishParams::lut_clips`]).
    pub sdr_only: bool,
}

impl TableAt {
    /// The brightest linear output its bake covers in a render whose peak is `peak`
    /// ([`crate::color_table::ColorTable::bake`]): the peak, so a table that clips keeps the
    /// headroom of colours inside its space; SDR white for a profile made for SDR only (its table
    /// sees SDR values and the part above is carried over).
    pub fn top(&self, peak: f32) -> f32 {
        if self.sdr_only { 1.0 } else { peak }
    }
}

/// The colour table of `s`'s profile (from `info`'s snapshot of the imported profiles) and the
/// Amount it applies at (`None` at an Amount of 0).
fn table_at(s: &DevelopSettings, info: &SourceInfo) -> Option<TableAt> {
    let p = info.profiles.get(&s.profile.id)?;
    let t = p.table.clone()?;
    let k = t.amount_fraction(s.profile.amount);
    (k > 0.0).then_some(TableAt { table: t, k, sdr_only: p.sdr_only })
}

/// How much of its strength a global negative Texture keeps from process V14.
pub const NEGATIVE_TEXTURE_V14: f64 = 0.67;

/// The global Texture slider (−100..100) as the strength of the texture band (−1..1).
///
/// From V14 a negative amount smooths at [`NEGATIVE_TEXTURE_V14`] of its earlier strength: at Texture −27, the earlier
/// processes left the 1–8 px detail of four full-size Lightroom exports of real Canon EOS R6 edits at 0.87–0.94 of the
/// exports' and 0.67 of the amount brings it to 0.94–1.02 (upstream's V13). Positive amounts, masks and V1 to V11 are
/// unchanged. (Upstream's V13 also eases global Shadows and the Global grading wheel; this fork's Shadows and grading
/// are fitted to Lightroom's exports already, so they stay as they are.)
pub fn texture_slider(value: f64, process: Process) -> f32 {
    let t = value / 100.0;
    if process >= Process::V14 && t < 0.0 { (t * NEGATIVE_TEXTURE_V14) as f32 } else { t as f32 }
}

/// The display-linear level up to which process V23's Exposure brightens a display-referred source (a JPEG, PNG,
/// TIFF) by the plain gain: about 73 % in sRGB, so shadows and midtones move by the full amount.
pub const EXPOSURE_KNEE: f32 = 0.5;

/// A pixel brightened or darkened by Exposure's `gain`: `c · gain`, unless `knee` is on (> 0, [`FinishParams::expo_knee`])
/// and the pixel's largest channel passes it after the gain.
///
/// A plain gain clips everything the gain lifts past white: at +1 EV every tone above 50 % (73 % in sRGB) of a
/// JPEG turns flat white (issue #4586). Here the channel maximum `y = m·gain` follows the gain up to `knee` and then
/// an extended Reinhard shoulder, `knee + (1 − knee)·z·(1 + z / z_w²) / (1 + z)` for `z = (y − knee) / (1 − knee)` and
/// `z_w = (gain − knee) / (1 − knee)`: slope 1 at the knee (no kink), the source's white (`m = 1`) on white, every
/// brighter tone still brighter and spread over the highlights (no flat white), and the identity as the gain
/// approaches 1. A pixel already above white (a channel a warm white balance lifted past 1) keeps that excess and sees
/// it grow with the gain, `1 + (m − 1)·gain`, as a plain Exposure's would: its order is kept (a local darkening
/// after it brings the tones back apart), and raising Exposure never darkens a pixel. A tiny gain renders like
/// none. The pixel is scaled by `f / m`, keeping its hue and saturation.
pub fn expose(c: [f32; 3], gain: f32, knee: f32) -> [f32; 3] {
    compress_exposed(c.map(|v| v * gain), gain, knee)
}

/// [`expose`]'s compression towards white of a pixel `c` already multiplied by the plain `gain`.
pub fn compress_exposed(c: [f32; 3], gain: f32, knee: f32) -> [f32; 3] {
    let scale = exposure_scale(c, gain, knee);
    c.map(|v| v * scale)
}

/// The factor [`compress_exposed`] scales a pixel `c` (already multiplied by the plain `gain`) by; 1 when off.
///
/// The scene stage reads it off the pixel right after the plain gain and applies it after Dehaze, which divides out
/// an airlight scaled by the plain gain ([`FinishParams::air`]): Dehaze on a compressed pixel would take the gap
/// between the two for veil and darken the image as Exposure rises. A negative Dehaze, which adds haze, comes after
/// it instead, towards the airlight compressed the same way, so it can't swap two tones it brings close. The factor comes from the source's level, so
/// the source's white lands on white without Dehaze, and with Dehaze when the airlight is white (`air_pre` 1).
/// Otherwise Dehaze lifts white above 1, to `(1 − air_pre·(1 − t)) / t` for a transmission `t`. Dehaze (whose result
/// grows with the gain) keeps raising Exposure from darkening a pixel.
pub fn exposure_scale(c: [f32; 3], gain: f32, knee: f32) -> f32 {
    let y = c[0].max(c[1]).max(c[2]);
    if knee <= 0.0 || gain <= 1.0 || y <= knee {
        return 1.0;
    }
    let m = y / gain;
    let f = if m >= 1.0 {
        // (the shoulder puts white on white whatever the gain, so what is past it only grows)
        1.0 + (m - 1.0) * gain
    } else {
        let zw = (gain - knee) / (1.0 - knee);
        let z = (y - knee) / (1.0 - knee);
        knee + (1.0 - knee) * z * (1.0 + z / (zw * zw)) / (1.0 + z)
    };
    f / y
}

/// Whether the tone map of `s` applies hue preserving on linear ProPhoto channels instead of scaling by luminance
/// ([`FinishParams::rgb_tone`]).
fn per_channel_tone(s: &DevelopSettings, info: &SourceInfo) -> bool {
    // from V24; `base_tone` takes the camera curve exactly when the source is a raw with one
    let profile_rgb = s.process.process() >= Process::V24 && info.raw && info.camera_tone.is_some() && info.camera_tone_rgb;
    profile_rgb || crate::default_tone::for_source(s, info).is_some()
}

/// The camera look's chroma scales when process V29 bounds them along each colour ray ([`ChromaBound`]): a raw whose
/// camera curve has some, applied on luminance. [`base_tone`] then leaves them out of the tone map.
fn bounded_look(s: &DevelopSettings, info: &SourceInfo) -> Option<[f32; CHROMA_N]> {
    let curve = info.camera_tone.as_ref().filter(|_| info.raw && s.process.process() >= Process::V29 && !per_channel_tone(s, info))?;
    curve.chroma().iter().any(|&k| k != 1.0).then(|| *curve.chroma())
}

/// The base tone map (scene → display luminance, with Contrast, Whites and Blacks) of `s`'s
/// rendering process. This is where a new tone model branches: a retuned default tone curve (issue
/// #146) is a new [`Process`] with its own arm here, and V1's arm stays as it is, so photos edited
/// under V1 keep their look (`docs/process-versions.md`). CPU and GPU both take it from here.
/// `peak` is the HDR render's peak relative to SDR white ([`lightcraft_develop::Hdr::peak`]); at 1.0 (SDR)
/// every arm is the SDR tone map. An HDR render keeps the camera's look through the midtones and
/// lifts its highlights past white ([`ToneMap::camera_hdr`]), so it matches the SDR render below them.
/// From V29 a camera look's own chroma scales are not in it: they are bounded in [`FinishParams::chroma_bound`].
pub fn base_tone(s: &DevelopSettings, info: &SourceInfo, peak: f32) -> ToneMap {
    let l = &s.light;
    match s.process.process() {
        // V2 changes the Highlights/Shadows base (`local::tone_base`), V3 sharpening, V4 dehaze: not the tone map
        Process::V1 | Process::V2 | Process::V3 | Process::V4 | Process::V5 => match info.camera_tone.as_ref().filter(|_| info.raw) {
            Some(curve) => ToneMap::camera_hdr(curve, l.contrast, l.whites, l.blacks, peak),
            None if info.raw => ToneMap::hdr(l.contrast, l.whites, l.blacks, peak),
            None => ToneMap::display_hdr(l.contrast, l.whites, l.blacks, peak),
        },
        // V6 on: a raw's tone curve rolls off into white in stops, a camera curve past its last knot, the
        // generic curve from half a stop below its white point instead of clipping (issue #1632); V7 to V18
        // change noise reduction, grain, the Highlights/Shadows base, white balance, Texture, spots, brushes and
        // ProRAW's own chain ([`FinishParams::proraw`]), not the tone map
        Process::V6
        | Process::V7
        | Process::V8
        | Process::V9
        | Process::V11
        | Process::V14
        | Process::V15
        | Process::V16
        | Process::V17
        | Process::V18 => match info.camera_tone.as_ref().filter(|_| info.raw) {
            Some(curve) => ToneMap::camera_rolloff_hdr(curve, l.contrast, l.whites, l.blacks, peak),
            None if info.raw => ToneMap::rolloff_hdr(l.contrast, l.whites, l.blacks, peak),
            None => ToneMap::display_hdr(l.contrast, l.whites, l.blacks, peak),
        },
        // V19 on: V18 with Whites moved out of the tone map: the curve stage applies Whites (`crate::curve_stage`). A raw
        // whose profile has no tone curve gets the fitted default curve (`crate::default_tone`) instead of its own.
        // Contrast and Blacks stay this fork's, inside the tone map.
        Process::V19 | Process::V20 | Process::V23 | Process::V24 | Process::V25 | Process::V27 | Process::V29 => {
            let camera = || {
                let curve = info.camera_tone.filter(|_| info.raw)?;
                Some(if bounded_look(s, info).is_some() { curve.with_chroma([1.0; CHROMA_N]).unwrap_or(curve) } else { curve })
            };
            match crate::default_tone::for_source(s, info).or_else(camera) {
                Some(curve) => ToneMap::camera_rolloff_hdr(&curve, l.contrast, 0.0, l.blacks, peak),
                None if info.raw => ToneMap::rolloff_hdr(l.contrast, 0.0, l.blacks, peak),
                None => ToneMap::display_hdr(l.contrast, 0.0, l.blacks, peak),
            }
        }
    }
}

/// The curve stage of `s` ([`crate::curve_stage`]). Apple ProRAW's chain applies Whites itself (`crate::proraw`), so
/// on ProRAW (`proraw`) the stage keeps only the curves. The render and the curve editor's input sample
/// ([`crate::curve_input`]) both build it here, so Whites applies once in each.
pub(crate) fn curve_stage_for(s: &DevelopSettings, proraw: bool) -> Option<crate::curve_stage::CurveStage> {
    if proraw && s.light.whites != 0.0 {
        let mut no_whites = s.clone();
        no_whites.light.whites = 0.0;
        crate::curve_stage::CurveStage::new(&no_whites)
    } else {
        crate::curve_stage::CurveStage::new(s)
    }
}

/// Finish the prepared pipeline stages into an 8-bit RGBA image in the request's space (or for its display).
pub(crate) fn finish(p: &Prepared, plan: &crate::Plan<'_>, info: &SourceInfo, req: &crate::RenderRequest) -> Rgba8 {
    let (space, proof) = (req.space, req.proof);
    let (w, h) = (p.img.width, p.img.height);
    let mut fp = params_of(p, plan, info, req);
    fp.proof = proof.map(|pr| pr.params(space));
    if let Some(d) = req.display.as_ref() {
        fp.for_display(d, proof);
    }
    let trc = fp.out_trc;
    let data = finish_with(p, &fp, false, Stop::Output, |x, y, e| {
        let d = bayer_dither_offset(x, y);
        match trc {
            OutputTrc::Srgb => [enc(e[0], d), enc(e[1], d), enc(e[2], d), 255],
            t => {
                let c = e.map(|v| enc(t.encode(lightcraft_color::transfer::srgb_to_linear(v.clamp(0.0, 1.0))), d));
                [c[0], c[1], c[2], 255]
            }
        }
    });
    Rgba8 { width: w, height: h, data }
}

/// The per-pixel stage's parameters for the prepared planes `p` of `plan`, in the request's output space.
fn params_of(p: &Prepared, plan: &crate::Plan<'_>, info: &SourceInfo, req: &crate::RenderRequest) -> FinishParams {
    FinishParams::new(FinishParamsInput {
        settings: &plan.settings,
        frame: &plan.frame,
        info,
        image_size: (p.img.width, p.img.height),
        px_per_long: p.px_per_long,
        air_pre: p.air,
        shadow_key: p.key,
        hs_range: p.hs_range,
        space: req.space,
        draft: req.quality == crate::Quality::Draft,
        profile_look_applied: plan.profile_look_applied,
    })
}

/// [`finish`] into 16-bit display-encoded or 32-bit float linear samples (output primaries).
pub(crate) fn finish_deep(p: &Prepared, plan: &crate::Plan<'_>, info: &SourceInfo, req: &crate::RenderRequest) -> DeepImage {
    let space = req.space;
    let (w, h) = (p.img.width, p.img.height);
    let mut fp = params_of(p, plan, info, req);
    fp.proof = req.proof.map(|pr| pr.params(space));
    let trc = fp.out_trc;
    let samples = match req.depth {
        OutputDepth::F32Linear => {
            let v = finish_with(p, &fp, true, Stop::Output, |_x, _y, e| e.map3(|v| srgb_to_linear(v.clamp(0.0, 1.0))));
            DeepSamples::F32(v.into_flattened())
        }
        OutputDepth::F32Hdr => {
            // the sRGB curve extended past 1 (it is unbounded), so values up to `peak` survive
            let peak = fp.peak;
            let v = finish_with(p, &fp, true, Stop::Output, |_x, _y, e| e.map3(|v| srgb_to_linear(v.max(0.0)).clamp(0.0, peak)));
            DeepSamples::F32(v.into_flattened())
        }
        _ => {
            let q = |v: f32| (v.clamp(0.0, 1.0) * 65535.0 + 0.5) as u16;
            let v = finish_with(p, &fp, true, Stop::Output, |_x, _y, e| match trc {
                OutputTrc::Srgb => e.map(q),
                t => e.map(|v| q(t.encode(srgb_to_linear(v.clamp(0.0, 1.0))))),
            });
            DeepSamples::U16(v.into_flattened())
        }
    };
    DeepImage { width: w, height: h, space, samples }
}

/// Where the per-pixel stage stops: at the output, at the input of the tone curves ([`crate::curve_input`]) or at a
/// colour tool's own input ([`crate::colorops::sample`]).
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Stop {
    Output,
    Curve,
    Color(crate::colorops::ColorInput),
}

/// The per-pixel stage: every output pixel's colour in the output primaries, encoded with the sRGB
/// curve (tone curves and grain applied; not clamped), handed to `store` for the final encoding with its place in the
/// whole output frame (a window's pixels are offset by the window's place, so dithering lines up across windows).
/// `exact`: encode with the exact sRGB curve instead of the (8/10-bit accurate) table.
pub(crate) fn finish_with<T: Copy + Default + Send>(
    p: &Prepared,
    fp: &FinishParams,
    exact: bool,
    stop: Stop,
    store: impl Fn(usize, usize, [f32; 3]) -> T + Sync + Send,
) -> Vec<T> {
    if p.masks.is_empty() && fp.grain.is_none() && fp.crystal.is_none() && fp.ops.is_identity() {
        finish_pixels::<true, _>(p, fp, exact, stop, store)
    } else {
        finish_pixels::<false, _>(p, fp, exact, stop, store)
    }
}

// Resolve the common global-only case once. The same arithmetic runs for every
// enabled adjustment, with zero local terms visible to the optimizer.
#[allow(clippy::cognitive_complexity)] // fork code that predates the lint; split it when it is next reworked
fn finish_pixels<const GLOBAL_ONLY: bool, T: Copy + Default + Send>(
    p: &Prepared,
    fp: &FinishParams,
    exact: bool,
    stop: Stop,
    store: impl Fn(usize, usize, [f32; 3]) -> T + Sync + Send,
) -> Vec<T> {
    let (w, h) = (p.img.width, p.img.height);
    // (only a render to the output applies the LUT: curve samples and colour probes stop before it, so they never
    // decode or bake a profile's colour table they don't use)
    let p_lut = if stop == Stop::Output { fp.lut().cloned() } else { None };
    // a `.cube` table is made for sRGB, as Fade is; a profile's colour table is baked for the output's own primaries
    let table = p_lut.as_ref().filter(|_| fp.table.is_some()).map(|(l, k)| (l.as_ref(), *k));
    let cube = p_lut.as_ref().filter(|_| fp.table.is_none()).map(|(l, k)| (l.as_ref(), *k));
    let look = cube.is_some() || fp.fade.is_some();
    let look_sp = if look { lut_space(&fp.to_out) } else { None };
    let lut_clip = fp.lut_clip_space();
    let lut_knees = p_lut.as_ref().map_or((0, 0), |(l, _)| {
        let (k0, k1) = crate::color_table::hdr_knees(l.size, &l.domain_min, &l.domain_max);
        (k0 as u32, k1 as u32)
    });
    let FinishParams { curves, vig, to_out, out_luma, .. } = fp;
    let terms: Vec<[f32; MASK_TERMS]> = p.masks.iter().map(|m| mask_terms(&m.adjust)).collect();
    let [vx, vy, vw, vh] = fp.view;
    let at = |v: f32| if v.is_finite() && v > 0.0 { v.round() as usize } else { 0 };
    let (vx_u, vy_u) = (at(vx), at(vy));
    // the vignette belongs to the whole output frame, not to the window being drawn
    let aspect = vw / vh;

    let highlight_curve = fp.hs_range.map(|range| range.highlight_curve());
    let srgb = srgb_lut();
    let peak = fp.peak;
    let hdr = peak > 1.0;
    // SDR: the curves work in their own wide space before the gamut map; HDR keeps them on the encoded output
    // (from V19 both are off: the curve stage takes their place)
    let (to_wide, from_wide, wide_luma) = curve_space();
    let wide_curves = if hdr { None } else { curves.as_ref() };
    let out_curves = if hdr { curves.as_ref() } else { None };
    let mut out = vec![T::default(); w * h];
    // the vignette splits into a column term and a row term, so each is computed once
    let vig_fall = vig.as_ref().map(|v| VigFalloff::new(v, aspect));
    let vig_cols: Vec<f32> =
        vig_fall.as_ref().map_or_else(Vec::new, |f| (0..w).map(|x| f.axis((vx + x as f32 + 0.5) / vw * 2.0 - 1.0, true)).collect());
    for_rows(&mut out, w, |y, row| {
        let vig_row = vig_fall.as_ref().map_or(0.0, |f| f.axis((vy + y as f32 + 0.5) / vh * 2.0 - 1.0, false));
        // the crystal grain of the whole row at once when its pixels are axis-aligned
        let crystal_row = if GLOBAL_ONLY { Vec::new() } else { crystal_row(fp, y, row.len()) };
        for (x, px) in row.iter_mut().enumerate() {
            let i = y * w + x;
            let raw = p.img.data[i];
            let local = if GLOBAL_ONLY { PixelLocalTerms { values: [0.0; MASK_SUMS], tint: None } } else { pixel_local_terms(p, &terms, i) };
            let l_sat = local.values[11];
            let l_hue = local.values[12];
            let l0 = p.log_l.data[i] + fp.ev;
            let (mut c, l1) = adjust_scene_pixel(p, fp, i, raw, &local);

            // --- local tone in log luminance
            let shift = l1 - l0;
            let base = p.base.data[i] + fp.ev + shift;
            let delta = local_tone_delta(p, fp, i, base, l1, &local, highlight_curve.as_ref());
            if delta != 0.0 {
                let g = delta.exp2();
                c = c.map3(|v| v * g);
            }

            // --- calibration (scene linear, before the tone map)
            if fp.calib.is_some() || fp.shadow_tint != 0.0 {
                c = crate::colorops::calibrate(c, fp.calib.as_ref(), fp.shadow_tint, fp.gain);
            }

            // --- tone map: on luminance with highlight desaturation, or Apple ProRAW's in
            // Lightroom's chain (per channel, with its Highlights / Shadows)
            let mut d = match &fp.proraw {
                Some(map) => proraw_tone(map, fp.lr_hs.as_ref(), c, base),
                None => luminance_tone(fp, c),
            };

            // --- the colour mixer's own input, ahead of V19's mixer stage and curves (a picker's sample)
            if stop == Stop::Color(crate::colorops::ColorInput::Mixer) {
                *px = store(vx_u + x, vy_u + y, d);
                continue;
            }

            // --- process V19: the colour mixer, then Whites and the tone curves
            d = fp.mixer_stage.as_ref().map_or(d, |stage| stage.apply(d));
            d = fp.curve_stage.as_ref().map_or(d, |stage| if exact { stage.apply(d) } else { stage.apply_preview(d) });
            if stop == Stop::Curve && fp.sample_at_curve_stage {
                // (above SDR white stays above 1, beyond the curve's axes, as on the output path)
                *px = store(vx_u + x, vy_u + y, mul3(&to_wide, d).map3(|v| linear_to_srgb(v.max(0.0))));
                continue;
            }

            // --- colour
            // A colour probe uses the same resolved ops, truncated at its target.
            // Only the B&W mix follows the mask's saturation and hue.
            if let Stop::Color(input) = stop {
                let value = match input {
                    crate::colorops::ColorInput::Mixer => d,
                    crate::colorops::ColorInput::Point => fp.ops.apply(d, 0.0, 0.0),
                    // The B&W probe needs the band angle even at zero chroma.
                    crate::colorops::ColorInput::Bw => fp.ops.bw_input(d, l_sat, l_hue),
                };
                *px = store(vx_u + x, vy_u + y, value);
                continue;
            }
            if !GLOBAL_ONLY {
                d = fp.ops.apply(d, l_sat, l_hue);
            }
            if let Some((dir, amt)) = local.tint {
                let lab = lightcraft_color::perceptual::oklab_from_2020(d);
                d = lightcraft_color::perceptual::oklab_to_2020([lab[0], lab[1] + dir[0] * 0.08 * amt, lab[2] + dir[1] * 0.08 * amt]);
            }

            // --- vignette (display linear, post-crop)
            if let (Some(v), Some(f)) = (vig, &vig_fall) {
                let t = f.falloff(vig_cols.get(x).copied().unwrap_or(0.0) + vig_row);
                d = apply_vignette(d, v, t, hdr);
            }

            if let Some(l) = wide_curves {
                let e0 = mul3(&to_wide, d).map3(|v| linear_to_srgb(v.max(0.0)));
                let mut e = [curve_past_white(&l[0], e0[0]), curve_past_white(&l[1], e0[1]), curve_past_white(&l[2], e0[2])];
                if fp.refine_sat < 1.0 {
                    e = refine_saturation_in(e0, e, fp.refine_sat, wide_luma);
                }
                d = mul3(&from_wide, e.map3(srgb_to_linear));
            }

            // --- gamut map to the output space (desaturate towards luminance until in range);
            // soft proofing maps into the proof space first and shows that in the output space
            let mut warn = None;
            let mut r = match &fp.proof {
                Some(pp) if pp.table.is_some() => {
                    let (q, dist) = pp.table.as_ref().map_or((d, 0.0), |t| t.sample(d));
                    if pp.dest_warning && dist > crate::output::PROOF_GAMUT_TOLERANCE {
                        warn = Some(crate::output::PROOF_DEST_WARNING);
                    }
                    mul3(to_out, q)
                }
                Some(pp) => {
                    let q0 = mul3(&pp.to_proof, d);
                    let (q, t) = gamut_map_to(q0, pp.luma, peak);
                    if pp.dest_warning && out_of_gamut(q0, t) {
                        warn = Some(crate::output::PROOF_DEST_WARNING);
                    }
                    mul3(&pp.proof_to_out, q)
                }
                None => mul3(to_out, d),
            };
            let (mapped, t) = gamut_map_to(r, *out_luma, peak);
            if fp.proof.as_ref().is_some_and(|pp| pp.display_warning) && warn.is_none() && out_of_gamut(r, t) {
                warn = Some(crate::output::PROOF_DISPLAY_WARNING);
            }
            r = mapped;

            // --- encode, curves, grain
            let mut e = if hdr {
                // HDR: the (unbounded) sRGB curve, so values above SDR white encode above 1
                r.map3(|v| {
                    if v > 1.0 {
                        linear_to_srgb(v)
                    } else if exact {
                        linear_to_srgb(v.max(0.0))
                    } else {
                        encode_srgb(srgb, v)
                    }
                })
            } else if exact {
                r.map3(|v| linear_to_srgb(v.clamp(0.0, 1.0)))
            } else {
                r.map3(|v| encode_srgb(srgb, v))
            };
            if let Some(l) = out_curves {
                let e0 = e;
                // above SDR white the curves continue with slope 1 from their end point
                e = std::array::from_fn(|k| l.get(k).map_or(e[k], |l| curve_past_white(l, e[k])));
                if fp.refine_sat < 1.0 {
                    e = refine_saturation(e0, e, fp.refine_sat);
                }
            }
            if stop == Stop::Curve {
                // A diagnostic (`crate::curve_input`) supplies only the selected curve's predecessors. Do not include
                // grain, a LUT profile, proof warning colours or final output re-encoding.
                *px = store(vx_u + x, vy_u + y, e);
                continue;
            }
            // the colour table or LUT profile and the Fade, then the grain on the looked-up colour (a look neither
            // colours nor strengthens the grain)
            if let Some((l, k)) = table {
                e = if hdr { lut_hdr(l, k, e, lut_clip.as_ref(), lut_knees) } else { look_pixel(Some((l, k)), None, e, None, false) };
            }
            if look {
                e = look_pixel(cube, fp.fade, e, look_sp.as_ref(), hdr);
            }
            if !GLOBAL_ONLY {
                e = add_grain(fp, &crystal_row, x, y, e);
            }
            *px = store(vx_u + x, vy_u + y, warn.unwrap_or(e));
        }
    });
    out
}

/// LUT `l` at `k` on an HDR render's encoded colour `e` (above 1: above SDR white). A `.cube` LUT
/// or a table that extends its space sees SDR values and the part above SDR white is carried
/// over. A colour table that clips to its space (`clip`: the matrices to and from its space) gives all there is: its
/// bake covers its own space past SDR white and below 0 ([`crate::color_table::ColorTable::domain`],
/// [`crate::color_table::ColorTable::domain_below`]), so the colour is held to that space
/// ([`crate::color_table::ClipSpace::hold`]: never to the output's 0–1, nor to the bake's domain channel by channel,
/// first) and the table clips only what its space can't hold.
///
/// `knees` are where the bake's grid reaches 0 and SDR white ([`crate::color_table::hdr_knees`] of `l`, worked out
/// once per render).
pub(crate) fn lut_hdr(l: &crate::lut::Lut3d, k: f32, e: [f32; 3], clip: Option<&crate::color_table::ClipSpace>, knees: (u32, u32)) -> [f32; 3] {
    let clips = clip.is_some();
    let c: [f32; 3] = match clip {
        // (held to the table's space, which lies within the bake's domain; the domain still bounds a colour brighter
        // than the render's peak)
        Some(space) => {
            let h = space.hold(e);
            std::array::from_fn(|i| h[i].clamp(l.domain_min[i], l.domain_max[i].max(l.domain_min[i])))
        }
        None => e.map(|v| v.clamp(0.0, 1.0)),
    };
    // (a bake past SDR white has the SDR bake's grid up to it and a coarser one above: the colour is placed on it)
    let at = if clips && crate::color_table::hdr_grid(&l.domain_min, &l.domain_max) {
        std::array::from_fn(|i| crate::color_table::hdr_axis(c[i], l.size as u32, knees, l.domain_min[i], l.domain_max[i]))
    } else {
        c
    };
    let m = l.apply(at);
    let base = if clips { c } else { e };
    [base[0] + (m[0] - c[0]) * k, base[1] + (m[1] - c[1]) * k, base[2] + (m[2] - c[2]) * k]
}

#[inline]
fn apply_vignette(mut d: [f32; 3], v: &Vig, t: f32, hdr: bool) -> [f32; 3] {
    if t > 0.0 {
        let lum = luminance_2020(d).clamp(0.0, 1.0);
        let flat_paint = v.paint_flat && v.style == VignetteStyle::PaintOverlay;
        if v.amount < 0.0 {
            // darkening picks `c * scale + base`; the flat paint settles on its own level instead of scaling towards zero
            let (scale, base) = if flat_paint {
                let k = (-v.amount) * t;
                (1.0 - k, PAINT_LEVEL * k)
            } else {
                let mut f = 1.0 + v.amount * t;
                if v.style == VignetteStyle::HighlightPriority {
                    f += (1.0 - f) * v.highlights * smooth(0.4, 1.0, lum);
                }
                (f, 0.0)
            };
            d = d.map3(|c| {
                // with the headroom kept, the part up to SDR white darkens and the excess above it stays
                let (part, excess) = split_headroom(c, v.keep_headroom);
                part * scale + base + excess
            });
        } else if flat_paint {
            let k = v.amount * t;
            let flat = 1.0 - PAINT_LEVEL;
            // never pulls a pixel down, so anything brighter than the paint (HDR highlights included)
            // is left alone
            d = d.map3(|c| c + (flat - c).max(0.0) * k);
        } else if hdr {
            // lighten towards SDR white; never pull HDR highlights down to it
            d = d.map3(|c| c + (1.0 - c).max(0.0) * v.amount * t * 0.85);
        } else {
            d = d.map3(|c| c + (1.0 - c) * v.amount * t * 0.85);
        }
    }
    d
}

struct PixelLocalTerms {
    values: [f32; MASK_SUMS],
    tint: Option<([f32; 3], f32)>,
}

fn pixel_local_terms(p: &Prepared, terms: &[[f32; MASK_TERMS]], index: usize) -> PixelLocalTerms {
    let mut values = [0.0; MASK_SUMS];
    let mut tint = None;
    for (mask, terms) in p.masks.iter().zip(terms) {
        let alpha = mask.alpha.data[index];
        if alpha <= 0.0 {
            continue;
        }
        for (sum, term) in values.iter_mut().zip(terms.iter().take(MASK_SUMS)) {
            *sum += alpha * term;
        }
        if terms[MASK_SUMS] > 0.0 {
            tint = Some(([terms[MASK_SUMS + 1], terms[MASK_SUMS + 2], 0.0], alpha * terms[MASK_SUMS + 3]));
        }
    }
    PixelLocalTerms { values, tint }
}

#[inline(always)]
fn adjust_scene_pixel(p: &Prepared, fp: &FinishParams, i: usize, raw: [f32; 3], local: &PixelLocalTerms) -> ([f32; 3], f32) {
    let [l_exp, l_temp, l_tint, _, _, _, _, _, _, _, l_dehaze, _, _, _, l_noise, l_moire, l_defringe] = local.values;
    // The plain gain here. Process V23's compression towards white is read off this pixel (`exposure_scale`, so the
    // source's white lands on white also with Dehaze on) and applied after Dehaze, so Moiré, Defringe and Dehaze see
    // the plain gain's pixel exactly as V20's, and V23 is V20's result compressed instead of clipped. A negative
    // Dehaze is the exception: it adds its haze after the compression. A brush or mask's local Exposure takes the
    // same shoulder on its own gain, after it.
    let mut c = if fp.gain == 1.0 { raw } else { raw.map3(|v| v * fp.gain) };
    let mut shoulder = exposure_scale(c, fp.gain, fp.expo_knee);

    // --- local Moiré (and the colour part of Noise): chromaticity towards its blur
    let mt = (l_moire + 0.5 * l_noise.max(0.0)).clamp(-1.0, 1.0);
    if mt != 0.0
        && let Some(cb) = &p.chroma_blur
    {
        let (y, ch0, cb) = (luminance_2020(c), crate::masks::chromaticity(raw), cb.data[i]);
        c = std::array::from_fn(|k| ((ch0[k] + (cb[k] - ch0[k]) * mt) * y).max(0.0));
    }
    // --- local Defringe: desaturate purple / green fringes along edges
    let df = l_defringe.clamp(0.0, 1.0);
    if df > 0.0
        && let Some(b) = &p.texture_blur
    {
        let k = df * defringe_weight(c, p.log_l.data[i] - b.data[i]);
        if k > 0.0 {
            let y = luminance_2020(c);
            c = c.map3(|v| v + (y - v) * k);
        }
    }

    // --- dehaze (scene linear)
    let dz = fp.dehaze + l_dehaze;
    if dz != 0.0
        && let Some(dark) = &p.dark
    {
        let (air, air_pre) = (fp.air, fp.air_pre);
        // The dark channel is a blur, not a patch minimum: near bright neighbours it credits
        // dark pixels with veil they don't hold (and a windowed render borrows the whole
        // frame's airlight), so the subtraction went past zero and crushed them to black
        // (#2504). Never attribute more veil than the pixel's own minimum channel.
        let c_min = c[0].min(c[1]).min(c[2]);
        let raw_d = if air_pre > 0.0 { dark.data[i] / air_pre } else { 0.0 };
        let d = if fp.fork_refinements { raw_d.min(if air > 0.0 { c_min / air } else { 0.0 }) } else { raw_d }.clamp(0.0, 1.0);
        if dz > 0.0 && fp.dehaze_v4 {
            c = dehaze_v4_pixel(c, dz, d, air);
        } else if dz > 0.0 {
            let t = (1.0 - 0.95 * dz.min(1.0) * d).max(0.12);
            c = c.map3(|v| ((v - air * (1.0 - t)) / t).max(0.0));
        } else if fp.fork_refinements {
            // Adding haze pulls every pixel towards one level, so it comes after the compression, towards the airlight
            // compressed the same way: the factor read before it is larger for a darker pixel, and applied after it
            // would lift that pixel past a brighter neighbour the haze had brought close.
            if shoulder != 1.0 {
                c = c.map3(|v| v * shoulder);
                shoulder = 1.0;
            }
            c = add_haze(c, dz, d, air * exposure_scale([air; 3], fp.gain, fp.expo_knee));
        } else {
            let k = (-dz).min(1.0) * 0.8 * (0.35 + 0.65 * d);
            c = c.map3(|v| v + (air * 0.9 - v) * k);
        }
    }
    if shoulder != 1.0 {
        c = c.map3(|v| v * shoulder);
    }

    // --- local exposure / temp / tint
    if l_exp != 0.0 {
        // a brush or mask's brightening takes the same shoulder as the global Exposure
        let g = l_exp.exp2();
        c = compress_exposed(c.map3(|v| v * g), g, fp.expo_knee);
    }
    if l_temp != 0.0 || l_tint != 0.0 {
        let y0 = luminance_2020(c);
        c = [c[0] * (1.0 + 0.3 * l_temp), c[1] * (1.0 - 0.22 * l_tint), c[2] * (1.0 - 0.3 * l_temp).max(0.0)];
        let y1 = luminance_2020(c).max(1e-9);
        c = c.map3(|v| v * y0 / y1);
    }

    // (Exposure's compression towards white changes the pixel's luminance from the plain gain's)
    let l1 = if dz != 0.0 || l_exp != 0.0 || (fp.expo_knee > 0.0 && fp.gain > 1.0) { log_lum(c) } else { p.log_l.data[i] + fp.ev };
    (c, l1)
}

/// The derivative of x*k(x) is linear on each interval, so its extrema
/// are at the two ends. Compute them once to skip the search on safe rays.
/// Past the last knot the slope is the final scale itself.
fn chroma_slopes(knots: &[f32; CHROMA_N]) -> [f32; 2] {
    let mut rise = knots[CHROMA_N - 1];
    let mut fall = 0.0f32;
    for (i, k) in knots.windows(2).enumerate() {
        let delta = k[1] - k[0];
        let left = k[0] + i as f32 * delta;
        let right = k[1] + (i + 1) as f32 * delta;
        rise = rise.max(left).max(right);
        fall = fall.max(-left).max(-right);
    }
    [rise, fall]
}

/// Process V29. On a fixed ray each channel is o + r*q(o), with r = channel/Y - 1
/// and q(o) = o*k(o) for the fitted scale k. The bound is taken against linear
/// sRGB, s = reference*r, whatever the destination: R = 1/max(-s) and F = 1/max(s).
/// While a colour is inside sRGB's lower boundary (k <= R) q may rise no faster
/// than R, and outside it k may not rise. While it is inside sRGB's top
/// (q/(P-o) <= F, P the peak) q may fall no faster than F, and outside it q/(P-o)
/// may not fall. The result is the greatest q at or below the fit that satisfies
/// both ([`chroma_envelope`]), then V27's highlight roll on the working channels.
///
/// Guarantee: after [`gamut_map_to`] into any destination containing sRGB, no
/// channel falls as o rises. There is no black floor and no clip to that gamut
/// here, so colours the destination cannot hold stay out of gamut until that map
/// (and soft-proof warnings see them). Later edits can reorder channels.
///
/// Work in node units on both axes. Keep in sync with finish.wgsl.
#[inline]
fn monotone_chroma(bound: &ChromaBound, ray: [f32; 3], o: f32, peak: f32) -> [f32; 3] {
    let s = mul3(&bound.reference, ray);
    let rise = 1.0 / (-s[0].min(s[1]).min(s[2])).max(1e-9);
    let fall = 1.0 / s[0].max(s[1]).max(s[2]).max(1e-9);
    let n = (CHROMA_N - 1) as f32;
    let x = o * n;
    // Nonnegative weights preserve even a tiny last knot at and above SDR
    // white. The legacy a + (b - a) * t can round it to zero at t = 1.
    let knots = &bound.knots;
    let i = (x as usize).min(CHROMA_N - 2);
    let f = x.min(n) - i as f32;
    let mut q = x * ((1.0 - f) * knots[i] + f * knots[i + 1]);
    if rise < bound.need[0] || fall < bound.need[1] {
        q = chroma_envelope(knots, q, x, peak * n, rise, fall);
    }
    q = q.min((peak - o).max(0.0) * n / ray[0].max(ray[1]).max(ray[2]).max(1e-9));
    ray.map(|r| o + r * (q / n))
}

/// The greatest q at x, at most `fit`, under [`monotone_chroma`]'s rule; `p` is the
/// peak, all in node units. Every t left of x bounds q by
/// max(q(t) + rise*(x-t), x*k(t)), every t right of it by
/// max(q(t) + fall*(t-x), (p-x)*q(t)/(p-t)). With k >= 0 the least of these over
/// an interval is at a node, except where q' = rise on a rising interval left of x:
/// the two arms of a max slope the same way where they cross, q/(p-t) has no
/// minimum inside an interval, and q' cannot be -fall where k rises. Past the last
/// node k is constant and adds no bound.
fn chroma_envelope(knots: &[f32], fit: f32, x: f32, p: f32, rise: f32, fall: f32) -> f32 {
    let mut q = fit;
    let mut prev = 0.0;
    for (j, &k) in knots.iter().enumerate() {
        let t = j as f32;
        if x > t {
            q = q.min((t * k + (x - t) * rise).max(x * k));
        } else if t < p {
            // (at t = p the second arm is unbounded)
            q = q.min((t * k + (t - x) * fall).max((p - x) * (t * k) / (p - t)));
        }
        let delta = k - prev;
        if j > 0 && delta > 0.0 && x > t - 1.0 {
            // At t-u, q' = k + (t - 2u)*delta.
            let u = (k + t * delta - rise) / (2.0 * delta);
            if u > 0.0 && u < 1.0 && x >= t - u {
                // (k < rise there, so the first arm is the larger one)
                q = q.min((t - u) * (k - u * delta) + (x - (t - u)) * rise);
            }
        }
        prev = k;
    }
    q
}

/// The tone map on luminance, with its chroma scale (the camera look's and the edit's, [`ToneMap::chroma_at`]) and
/// desaturation above `peak`.
fn luminance_tone(fp: &FinishParams, c: [f32; 3]) -> [f32; 3] {
    let (tone, peak) = (&fp.tone, fp.peak);
    let yl = luminance_2020(c);
    let o = tone.apply(yl);
    if let Some(bound) = &fp.chroma_bound {
        // the camera look's chroma, bounded along the ray; `tone` then holds only the edit's ([`base_tone`])
        let d = if yl > 1e-9 { monotone_chroma(bound, c.map3(|v| v / yl - 1.0), o, peak) } else { [0.0; 3] };
        let k = tone.chroma_at(yl);
        return if k == 1.0 { d } else { roll_to_peak(d.map3(|v| o + (v - o) * k), o, peak) };
    }
    // V19's fitted default curve and V24's imported profile curve apply hue preserving on linear ProPhoto
    // channels ([`FinishParams::rgb_tone`]) instead of scaling by the luminance change; the edit's slope is in their
    // channels already, so only the curve's own chroma follows
    let (mut d, k) = if fp.rgb_tone {
        (crate::default_tone::rgb_tone(c, |v| tone.apply(v)), tone.chroma_scale(o))
    } else {
        (if yl > 1e-9 { c.map3(|v| v * o / yl) } else { [0.0; 3] }, tone.chroma_at(yl))
    };
    if k != 1.0 {
        d = d.map3(|v| o + (v - o) * k);
    }
    roll_to_peak(d, o, peak)
}

/// `d`, of display luminance `o`, desaturated until its brightest channel is at most `peak`.
#[inline]
fn roll_to_peak(d: [f32; 3], o: f32, peak: f32) -> [f32; 3] {
    let mx = d[0].max(d[1]).max(d[2]);
    if mx > peak {
        let t = ((mx - peak) / (mx - o).max(1e-6)).clamp(0.0, 1.0);
        d.map3(|v| v + (o - v) * t)
    } else {
        d
    }
}

/// Apple ProRAW's tone in Lightroom's chain on scene-linear `c` ([`crate::proraw::ProRawMap`]),
/// with Highlights / Shadows as Lightroom applies them there: a luminance gain read at the pixel's
/// and its neighbourhood's display luminance (`base`: the base plane, log2 relative to grey after
/// exposure), before Whites / Blacks (inside the map when those are set) and Contrast.
#[inline]
fn proraw_tone(map: &crate::proraw::ProRawMap, lr_hs: Option<&crate::proraw::LrHs>, c: [f32; 3], base: f32) -> [f32; 3] {
    let Some(lr) = lr_hs else {
        return map.apply_hdr(c, map.apply_rgb(c));
    };
    let ctx = map.apply_context(crate::tone::GREY * base.exp2()).max(1e-6).log2();
    if map.hs_inside() {
        return map.apply_hdr(c, map.apply_contrast_rgb(map.apply_rgb_hs(c, |y| lr.gain(y.max(1e-6).log2(), ctx))));
    }
    let mut d = map.apply_rgb(c);
    let k = lr.gain(luminance_2020(d).max(1e-6).log2(), ctx);
    if k != 0.0 {
        let g = k.exp2();
        d = d.map3(|v| v * g);
    }
    map.apply_hdr(c, map.apply_contrast_rgb(d))
}

/// The local tone tools' change of log luminance at pixel `i`: Highlights and Shadows by `base` (the base plane, exposed;
/// from V19 Highlights by the frame's own `range`), then the masks' Whites, Blacks and Contrast by `l1` (the pixel's log
/// luminance), Clarity, Texture, sharpening and the masks' Noise.
#[inline(always)]
fn local_tone_delta(
    p: &Prepared,
    fp: &FinishParams,
    i: usize,
    base: f32,
    l1: f32,
    local: &PixelLocalTerms,
    range: Option<&crate::hs_range::HighlightCurve>,
) -> f32 {
    let [_, _, _, l_con, l_hl, l_sh, l_wh, l_bl, l_tex, l_clar, _, _, _, l_sharp, l_noise, _, _] = local.values;
    let l_pre = p.log_l.data[i];
    let mut delta = 0.0f32;
    let (hh, ss) = (fp.hl + l_hl, fp.sh + l_sh);
    if hh != 0.0 || ss != 0.0 {
        let ws = 1.0 - smooth(-2.15 + fp.sh_shift, 1.05 + fp.sh_shift, base);
        let highlights = match range {
            Some(r) => r.apply(hh, base),
            None => {
                let wh = smooth(-3.3, 4.5, base);
                hh * if hh > 0.0 && fp.fork_refinements { HIGHLIGHTS_UP } else { highlights_down(base.max(l1)) } * wh
            }
        };
        delta += ss * 1.07 * ws * ws.sqrt() + highlights;
    }
    if l_wh != 0.0 {
        delta += l_wh * 0.8 * smooth(0.5, 3.0, l1);
    }
    if l_bl != 0.0 {
        delta += l_bl * 0.8 * (1.0 - smooth(-6.0, -1.5, l1));
    }
    if l_con != 0.0 {
        delta += l_con * 0.14 * l1.clamp(-6.0, 4.0);
    }
    let cl = fp.clar + l_clar;
    if cl != 0.0
        && let Some(b) = &p.clarity_blur
    {
        let det = (l_pre - b.data[i]).clamp(-2.5, 2.5);
        let mid = (-(base / 3.2).powi(2)).exp();
        delta += cl * 0.85 * det * (0.35 + 0.65 * mid);
    }
    let tx = fp.tex + l_tex;
    let sp = l_sharp * 0.6 + fp.sharpen;
    // (before V3 sharpening reads the texture band; from V3 its own plane, `Capture`)
    let sp_band = if fp.band_sharpen { sp } else { 0.0 };
    if (tx != 0.0 || sp_band != 0.0)
        && let Some(b) = &p.texture_blur
    {
        let det = l_pre - b.data[i];
        let tame = 1.0 - 0.6 * smooth(0.4, 1.6, det.abs());
        delta += tx * 1.1 * det.clamp(-1.0, 1.0) * tame;
        if sp_band != 0.0 {
            let m = sharpen_mask_weight(fp.sharpen_mask, det);
            delta += sp_band * 1.3 * det.clamp(-0.8, 0.8) * m;
        }
    }
    if sp != 0.0
        && let Some((cap, b)) = &p.sharpen
    {
        delta += capture_delta(sp, (l_pre - b.data[i]) * cap.w, cap.detail, fp.sharpen_mask);
    }
    // local Noise: smooth (or, negative, boost) small-amplitude detail, keep edges
    if l_noise != 0.0
        && let Some(b) = &p.texture_blur
    {
        let det = l_pre - b.data[i];
        delta -= l_noise.clamp(-1.0, 1.0) * 0.9 * det * (1.0 - smooth(0.1, 0.5, det.abs()));
    }
    delta
}

/// Grain on display-encoded colour `e` at output pixel `(x, y)`: the lattice's ([`FinishParams::grain`]) or the crystals'
/// ([`FinishParams::crystal`]). `crystal_row`: that row's crystal grain ([`crystal_row`]; empty: the pixel takes it alone).
#[inline]
fn add_grain(fp: &FinishParams, crystal_row: &[f32], x: usize, y: usize, mut e: [f32; 3]) -> [f32; 3] {
    let long = fp.ow.max(fp.oh);
    if let Some((amt, cell, coarse, seed, style)) = fp.grain {
        let n = fp.out_to_norm.apply(Point::new(x as f64 + 0.5, y as f64 + 0.5));
        let (gx, gy) = ((n.x * fp.ow) as f32 / long as f32, (n.y * fp.oh) as f32 / long as f32);
        let sc = fp.px_per_long as f32 / cell;
        e = grain_apply(e, gx * sc, gy * sc, amt, coarse, seed, style);
    }
    if let Some(g) = &fp.crystal {
        e = match crystal_row.get(x) {
            Some(&f) => g.apply_field(e, f),
            None => {
                let n = fp.out_to_norm.apply(Point::new(x as f64 + 0.5, y as f64 + 0.5));
                g.apply(e, (n.x * fp.ow / long) as f32, (n.y * fp.oh / long) as f32)
            }
        };
    }
    e
}

/// A colour needing more desaturation than this (scale < `GAMUT_WARN`) to fit is out of gamut for
/// the gamut warnings (tolerates rounding at the gamut boundary).
pub const GAMUT_WARN: f32 = 0.995;

/// For the gamut warnings: `r` needed desaturating by `t` to fit, and isn't simply a neutral
/// beyond white or below black (that's clipping, which the clipping warnings show).
#[inline]
fn out_of_gamut(r: [f32; 3], t: f32) -> bool {
    let (lo, hi) = (r[0].min(r[1]).min(r[2]), r[0].max(r[1]).max(r[2]));
    t < GAMUT_WARN && (hi - lo) > 0.02 * hi.abs().max(1e-3) && hi - lo > 1e-3 && (lo < -1e-3 || (hi > 1.0 && lo < 1.0))
}

#[inline]
fn mul3(m: &[[f32; 3]; 3], d: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * d[0] + m[0][1] * d[1] + m[0][2] * d[2],
        m[1][0] * d[0] + m[1][1] * d[1] + m[1][2] * d[2],
        m[2][0] * d[0] + m[2][1] * d[1] + m[2][2] * d[2],
    ]
}

/// Desaturate linear `r` towards its luminance (weights `luma`) until every channel is in 0..1;
/// returns the mapped colour and the chroma scale used (1 = already in gamut).
#[inline]
pub fn gamut_map(r: [f32; 3], luma: [f32; 3]) -> ([f32; 3], f32) {
    gamut_map_to(r, luma, 1.0)
}

/// [`gamut_map`] into `0..peak` (an HDR render's range; `peak` = 1 is [`gamut_map`]).
#[inline]
pub fn gamut_map_to(r: [f32; 3], luma: [f32; 3], peak: f32) -> ([f32; 3], f32) {
    let yy = (luma[0] * r[0] + luma[1] * r[1] + luma[2] * r[2]).clamp(0.0, peak);
    let mut t = 1.0f32;
    for c in r {
        if c < 0.0 {
            t = t.min(yy / (yy - c).max(1e-9));
        } else if c > peak {
            t = t.min((peak - yy) / (c - yy).max(1e-9));
        }
    }
    if t < 1.0 { (r.map3(|c| yy + (c - yy) * t), t) } else { (r, 1.0) }
}

/// Local Defringe weight of a scene-linear colour `c` whose log luminance differs by `det` from
/// its fine blur: high on strong edges with a purple or green cast.
#[inline]
pub fn defringe_weight(c: [f32; 3], det: f32) -> f32 {
    let y = luminance_2020(c).max(1e-6);
    let purple = (c[0].min(c[2]) - c[1]) / y;
    let green = (c[1] - c[0].max(c[2])) / y;
    smooth(0.04, 0.3, det.abs()) * smooth(0.02, 0.2, purple).max(smooth(0.02, 0.2, green))
}

/// Refine Saturation: scale the curved colour's chroma (around its luma, encoded values) so its
/// saturation (chroma / luma) moves from the curve's towards the pre-curve one: the ratio is
/// `(s_curve / s_before)^refine`, so 1 keeps the curve, 0 restores the original saturation.
#[inline]
pub fn refine_saturation(before: [f32; 3], after: [f32; 3], refine: f32) -> [f32; 3] {
    refine_saturation_in(before, after, refine, [0.2126, 0.7152, 0.0722])
}

/// [`refine_saturation`] in a space whose luminance weights are `w` (the curves' wide space, [`curve_space`]).
#[inline]
pub fn refine_saturation_in(before: [f32; 3], after: [f32; 3], refine: f32, w: [f32; 3]) -> [f32; 3] {
    let luma = |e: [f32; 3]| w[0] * e[0] + w[1] * e[1] + w[2] * e[2];
    let chroma = |e: [f32; 3]| e[0].max(e[1]).max(e[2]) - e[0].min(e[1]).min(e[2]);
    let (y0, y1) = (luma(before), luma(after));
    let s0 = chroma(before) / y0.max(1e-4);
    let s1 = chroma(after) / y1.max(1e-4);
    if s1 <= 1e-6 || s0 <= 1e-6 {
        return after;
    }
    let k = (s0 / s1).powf(1.0 - refine).clamp(0.0, 4.0);
    after.map3(|v| y1 + (v - y1) * k)
}

pub const SRGB_LUT_N: usize = 4096;

/// Linear → sRGB-encoded table (`SRGB_LUT_N + 1` entries over 0..1), interpolated linearly.
pub fn srgb_lut() -> &'static [f32; SRGB_LUT_N + 1] {
    static LUT: std::sync::OnceLock<Box<[f32; SRGB_LUT_N + 1]>> = std::sync::OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = Box::new([0.0f32; SRGB_LUT_N + 1]);
        for (i, v) in t.iter_mut().enumerate() {
            *v = linear_to_srgb(i as f32 / SRGB_LUT_N as f32);
        }
        t
    })
}

/// Linear → sRGB-encoded (clamped to 0..1) by an interpolated table: within 2e-5 of the exact
/// curve (≪ one 8-bit or 10-bit step), several times faster than `powf`.
#[inline]
pub(crate) fn encode_srgb(lut: &[f32; SRGB_LUT_N + 1], v: f32) -> f32 {
    let f = v.clamp(0.0, 1.0) * SRGB_LUT_N as f32;
    let i = (f as usize).min(SRGB_LUT_N - 1);
    let t = f - i as f32;
    lut[i] + (lut[i + 1] - lut[i]) * t
}

/// sRGB-encoded → linear table (`SRGB_LUT_N + 1` entries over 0..1), interpolated linearly.
pub fn srgb_decode_lut() -> &'static [f32; SRGB_LUT_N + 1] {
    static LUT: std::sync::OnceLock<Box<[f32; SRGB_LUT_N + 1]>> = std::sync::OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = Box::new([0.0f32; SRGB_LUT_N + 1]);
        for (i, v) in t.iter_mut().enumerate() {
            *v = lightcraft_color::transfer::srgb_to_linear(i as f32 / SRGB_LUT_N as f32);
        }
        t
    })
}

/// sRGB-encoded → linear (clamped to 0..1) by an interpolated table: the decoding curve is smooth, so this is within
/// 1e-7 of the exact one, and several times faster than `powf`. (The same interpolation as [`encode_srgb`], on the
/// decoding table.)
#[inline]
pub(crate) fn decode_srgb(lut: &[f32; SRGB_LUT_N + 1], v: f32) -> f32 {
    encode_srgb(lut, v)
}

#[rustfmt::skip]
const BAYER_8X8: [u8; 64] = [
     0, 32,  8, 40,  2, 34, 10, 42,
    48, 16, 56, 24, 50, 18, 58, 26,
    12, 44,  4, 36, 14, 46,  6, 38,
    60, 28, 52, 20, 62, 30, 54, 22,
     3, 35, 11, 43,  1, 33,  9, 41,
    51, 19, 59, 27, 49, 17, 57, 25,
    15, 47,  7, 39, 13, 45,  5, 37,
    63, 31, 55, 23, 61, 29, 53, 21,
];

/// Returns the ordered Bayer 8×8 dither threshold offset in `0..1` for pixel `(x, y)`.
#[inline]
pub(crate) fn bayer_dither_offset(x: usize, y: usize) -> f32 {
    let idx = (y & 7) * 8 + (x & 7);
    (BAYER_8X8[idx] as f32 + 0.5) / 64.0
}

/// Quantizes display-curve-encoded value `v` (0..1) to 8-bit integer with 8×8 ordered Bayer dithering.
#[inline]
pub(crate) fn enc(v: f32, dither: f32) -> u8 {
    let y = v.clamp(0.0, 1.0) * 255.0;
    // Guard against floating point rounding error (e.g. sRGB <-> Rec.2020 matrix conversion)
    // where numerical white (1.0) evaluates to ~254.95.
    if y >= 254.9 {
        return 255;
    }
    (y + dither).clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every process before V14, which renders negative Texture as before.
    fn before_v14() -> impl Iterator<Item = Process> {
        Process::ALL.into_iter().filter(|p| *p < Process::V14)
    }

    #[test]
    fn v14_eases_negative_texture_only() {
        for v in [-100.0, -27.0, 0.0, 35.0] {
            for p in before_v14() {
                assert_eq!(texture_slider(v, p), (v / 100.0) as f32, "{p:?} keeps the linear amount");
            }
        }
        let (eased, linear) = (texture_slider(-27.0, Process::V14), -0.27f32);
        assert!(eased < 0.0 && eased > linear, "a negative Texture still smooths, less: {eased}");
        assert_eq!(texture_slider(35.0, Process::V14), 0.35, "positive amounts unchanged");
        assert_eq!(texture_slider(0.0, Process::V14), 0.0);
    }

    #[test]
    fn neutral_mask_keeps_global_render_float_bits() {
        let src = lightcraft_raster::Rgb32f::from_fn(83, 17, |x, y| [x as f32 / 69.0, y as f32 / 13.0, (x + y) as f32 / 97.0]);
        let mut settings = DevelopSettings::default();
        settings.light.highlights = -30.0;
        settings.light.exposure = 0.3;
        settings.effects.clarity = 15.0;
        let req = crate::RenderRequest { depth: crate::OutputDepth::F32Linear, ..crate::RenderRequest::fit(83, 17) };
        let plain = crate::render(&src, &SourceInfo::default(), &settings, &req);
        use lightcraft_develop::{Mask, MaskComponent, MaskShape};
        let shape = MaskShape::Linear { start: lightcraft_geom::Point::new(0.1, 0.5), end: lightcraft_geom::Point::new(0.9, 0.5) };
        settings.masks.push(Mask {
            components: vec![MaskComponent { name: None, op: Default::default(), invert: false, shape, depth: None }],
            ..Default::default()
        });
        let masked = crate::render(&src, &SourceInfo::default(), &settings, &req);
        assert_eq!(plain.image, masked.image);
        let bits = |deep: Option<crate::DeepImage>| match deep.map(|image| image.samples) {
            Some(crate::DeepSamples::F32(values)) => values.into_iter().map(f32::to_bits).collect::<Vec<_>>(),
            _ => panic!("expected linear float samples"),
        };
        assert_eq!(bits(plain.deep), bits(masked.deep));
    }

    /// Issue #5147: from V24 an imported profile's curve runs per channel in linear ProPhoto, as Adobe applies it
    /// (`RefBaselineRGBTone`), not on luminance: under an S-shaped curve a saturated red comes out more saturated.
    /// V1 to V23 keep it on luminance.
    #[test]
    fn an_imported_profile_curve_runs_per_channel() {
        // an S-shaped curve with a toe, like a camera profile's `ProfileToneCurve`
        let s = |x: f32| x.powf(1.6) / (x.powf(1.6) + 0.25f32.powf(1.6));
        let curve = crate::tone::CameraTone::new(std::array::from_fn(|i| {
            let x = 2f32.powf(-12.0 + 12.0 * i as f32 / 31.0);
            [x, (s(x) / s(1.0)).min(0.9995)]
        }))
        .unwrap();
        let src = lightcraft_raster::Rgb32f::from_fn(8, 8, |_, _| [0.30, 0.06, 0.03]);
        let red = |process: Process, per_channel| {
            let info = SourceInfo { raw: true, camera_tone: Some(curve), camera_tone_rgb: per_channel, ..Default::default() };
            let s = DevelopSettings { process: process.version(), ..Default::default() };
            crate::render(&src, &info, &s, &crate::RenderRequest::fit(8, 8)).image.get(4, 4)
        };
        let saturation = |p: [u8; 4]| {
            let (max, min) = (p[0].max(p[1]).max(p[2]), p[0].min(p[1]).min(p[2]));
            f32::from(max - min) / f32::from(max.max(1))
        };
        let (rgb, lum) = (red(Process::V24, true), red(Process::V24, false));
        assert!(saturation(rgb) > saturation(lum) + 0.02, "per channel {rgb:?}, on luminance {lum:?}");
        assert_eq!(red(Process::V23, true), red(Process::V23, false), "V23 keeps the curve on luminance");
    }

    /// Raising Exposure never darkens a pixel: below white, at white and above it (a channel a warm white balance
    /// lifted past 1), at every gain.
    #[test]
    fn raising_exposure_never_darkens_a_pixel() {
        for m in [0.05f32, 0.3, 0.5, 0.7, 0.9, 0.99, 1.0, 1.01, 1.3, 2.0, 4.0] {
            let mut last = m;
            for step in 1..=60 {
                let gain = 1.0 + step as f32 * 0.25;
                let y = expose([m, m * 0.5, 0.0], gain, EXPOSURE_KNEE)[0];
                assert!(y >= last - 1e-5, "{m} at gain {gain}: {y} after {last}");
                last = y;
            }
        }
    }

    /// With Dehaze on, raising Exposure on a display-referred source still never darkens a pixel: Dehaze divides
    /// out an airlight scaled by the plain gain, so it has to see the plain gain's colour too.
    #[test]
    fn raising_exposure_with_dehaze_never_darkens_a_pixel() {
        let src = lightcraft_raster::Rgb32f::from_fn(256, 4, |x, _| [(0.2 + 0.8 * x as f32 / 255.0).powf(2.2); 3]);
        let mut s = DevelopSettings { process: Process::V23.version(), ..Default::default() };
        s.effects.dehaze = 100.0;
        let row = |s: &mut DevelopSettings, ev: f64| {
            s.light.exposure = ev;
            let r = crate::render(&src, &SourceInfo::default(), s, &crate::RenderRequest::fit(256, 4));
            (0..256).map(|x| r.image.get(x, 2)).collect::<Vec<_>>()
        };
        let mut last = row(&mut s, 0.0);
        for ev in [0.25, 0.5, 1.0, 2.0] {
            let next = row(&mut s, ev);
            for (x, (a, b)) in last.iter().zip(&next).enumerate() {
                assert!((0..3).all(|c| u16::from(b[c]) + 2 >= u16::from(a[c])), "x {x} at +{ev} EV: {b:?} after {a:?}");
            }
            last = next;
        }
    }

    /// A negative Dehaze pulls the tones together, and with Exposure raised on a JPEG it still keeps them in order: a
    /// darker patch stays darker than the brighter frame around it, as on V20. (Darker tones than upstream's test: this
    /// fork's haze pulls towards 1.5 times the airlight, which on a brighter frame is past white in both processes.)
    #[test]
    fn negative_dehaze_keeps_the_tones_in_order_with_exposure_raised() {
        let inside = |x: usize, y: usize| (26..38).contains(&x) && (26..38).contains(&y);
        let src = lightcraft_raster::Rgb32f::from_fn(64, 64, |x, y| [if inside(x, y) { 0.27 } else { 0.3 }; 3]);
        let mean = |r: &crate::Rendered, patch: bool| {
            let (mut sum, mut n) = (0.0, 0.0);
            for y in 0..64 {
                for x in 0..64 {
                    let core = (29..35).contains(&x) && (29..35).contains(&y);
                    let far = !(18..46).contains(&x) || !(18..46).contains(&y);
                    if (patch && core) || (!patch && far) {
                        sum += f64::from(r.image.get(x, y)[1]);
                        n += 1.0;
                    }
                }
            }
            sum / n
        };
        for process in [Process::V20, Process::V23] {
            let mut s = DevelopSettings { process: process.version(), ..Default::default() };
            s.light.exposure = 1.0;
            s.effects.dehaze = -100.0;
            let r = crate::render(&src, &SourceInfo::default(), &s, &crate::RenderRequest::fit(64, 64));
            let (patch, around) = (mean(&r, true), mean(&r, false));
            assert!(patch < around, "{process:?}: the darker patch renders at {patch:.1}, its brighter frame at {around:.1}");
        }
    }

    #[test]
    fn exposure_compresses_towards_white_instead_of_clipping() {
        let (gain, knee) = (2f32, EXPOSURE_KNEE);
        // below the knee: the plain gain
        assert_eq!(expose([0.1, 0.2, 0.05], gain, knee), [0.2, 0.4, 0.1]);
        // the source's white lands on white, not past it
        let white = expose([1.0, 1.0, 1.0], gain, knee);
        assert!(white.iter().all(|v| (v - 1.0).abs() < 1e-6), "{white:?}");
        // every brighter tone stays brighter (no flat highlight) and nothing passes white
        let mut last = 0.0;
        for i in 1..=100 {
            let v = expose([i as f32 / 100.0; 3], gain, knee)[0];
            assert!(v > last && v <= 1.0 + 1e-6, "{i}: {v} after {last}");
            last = v;
        }
        // hue kept: the channels keep their ratios
        let c = expose([0.9, 0.45, 0.3], gain, knee);
        assert!((c[1] / c[0] - 0.5).abs() < 1e-5 && (c[2] / c[0] - 1.0 / 3.0).abs() < 1e-5);
        // the identity as the gain approaches 1, and off (knee 0) a plain gain
        let near = expose([0.8, 0.6, 0.95], 1.0001, knee);
        assert!(near.iter().zip([0.8, 0.6, 0.95]).all(|(a, b)| (a - b).abs() < 1e-3), "{near:?}");
        assert_eq!(expose([0.9, 0.9, 0.9], gain, 0.0), [1.8, 1.8, 1.8]);
        // past the source's white (white balance can lift a channel there): still rising, so the order stays, and
        // the identity as the gain approaches 1
        let (a, b) = (expose([1.1; 3], gain, knee)[0], expose([1.3; 3], gain, knee)[0]);
        assert!(1.0 < a && a < b, "{a} {b}");
        let near = expose([1.3, 1.1, 0.9], 1.0001, knee);
        assert!(near.iter().zip([1.3, 1.1, 0.9]).all(|(a, b)| (a - b).abs() < 1e-3), "{near:?}");
        // no kink at the knee: the slope just past it is the gain's
        let (a, b) = (expose([0.25; 3], gain, knee)[0], expose([0.2501; 3], gain, knee)[0]);
        assert!(((b - a) / 0.0001 - gain).abs() < 0.01);
    }

    #[test]
    fn local_tone_sees_the_compressed_luminance_with_or_without_a_mask() {
        // Highlights after a compressing Exposure: a mask with a negligible local Exposure over the whole frame
        // must not change the render (the local tone took the plain gain's luminance without one, the compressed
        // pixel's with one)
        use lightcraft_develop::{LocalAdjustments, Mask, MaskComponent, MaskOp, MaskShape};
        let src = lightcraft_raster::Rgb32f::from_fn(256, 4, |x, _| [(x as f32 / 255.0).powf(2.2); 3]);
        let mut s = DevelopSettings { process: Process::V23.version(), ..Default::default() };
        s.light.exposure = 1.5;
        s.light.highlights = -60.0;
        let req = crate::RenderRequest::fit(256, 4);
        let plain = crate::render(&src, &SourceInfo::default(), &s, &req).image;
        s.masks.push(Mask {
            components: vec![MaskComponent {
                name: None,
                op: MaskOp::Add,
                invert: false,
                shape: MaskShape::Radial {
                    center: lightcraft_geom::Point::new(0.5, 0.5),
                    rx: 4.0,
                    ry: 4.0,
                    angle: 0.0,
                    feather: 0.0,
                    invert: false,
                    roundness: 100.0,
                },
                depth: None,
            }],
            adjust: LocalAdjustments { exposure: 0.001, ..Default::default() },
            ..Default::default()
        });
        let masked = crate::render(&src, &SourceInfo::default(), &s, &req).image;
        let worst = (0..256).map(|x| plain.get(x, 2)[1].abs_diff(masked.get(x, 2)[1])).max().unwrap_or(0);
        assert!(worst <= 2, "a negligible mask moved a tone by {worst} codes");
    }

    #[test]
    fn above_white_from_white_balance_keeps_its_order_under_local_darkening() {
        // a warm white balance lifts a bright JPEG's red past white before Exposure, and a mask darkening the whole
        // frame brings it back below: the shoulder keeps those tones apart, and a tiny Exposure renders like none
        use lightcraft_develop::{LocalAdjustments, Mask, MaskComponent, MaskOp, MaskShape, WbMode};
        let src = lightcraft_raster::Rgb32f::from_fn(256, 4, |x, _| [(0.6 + 0.4 * x as f32 / 255.0).powf(2.2); 3]);
        let mut s = DevelopSettings { process: Process::V23.version(), ..Default::default() };
        (s.wb.mode, s.wb.temp) = (WbMode::Custom, 12000.0);
        s.masks.push(Mask {
            components: vec![MaskComponent {
                name: None,
                op: MaskOp::Add,
                invert: false,
                shape: MaskShape::Radial {
                    center: lightcraft_geom::Point::new(0.5, 0.5),
                    rx: 4.0,
                    ry: 4.0,
                    angle: 0.0,
                    feather: 0.0,
                    invert: false,
                    roundness: 100.0,
                },
                depth: None,
            }],
            adjust: LocalAdjustments { exposure: -1.5, ..Default::default() },
            ..Default::default()
        });
        let row = |s: &mut DevelopSettings, ev: f64| {
            s.light.exposure = ev;
            let r = crate::render(&src, &SourceInfo::default(), s, &crate::RenderRequest::fit(256, 4));
            (0..256).map(|x| r.image.get(x, 2)).collect::<Vec<_>>()
        };
        let (zero, tiny, up) = (row(&mut s, 0.0), row(&mut s, 0.01), row(&mut s, 0.5));
        let worst = zero.iter().zip(&tiny).flat_map(|(a, b)| (0..3).map(move |c| a[c].abs_diff(b[c]))).max().unwrap_or(0);
        assert!(worst <= 2, "a tiny Exposure moved a tone by {worst} codes");
        // the brightest quarter (red past white after the white balance) stays a gradient after the darkening
        let red: Vec<u8> = up[192..].iter().map(|p| p[0]).collect();
        assert!(red.windows(2).all(|p| u16::from(p[1]) + 1 >= u16::from(p[0])), "{red:?}");
        assert!(red.last().copied().unwrap_or(0) > red[0].saturating_add(8), "flattened: {red:?}");
    }

    #[test]
    fn only_v22_brightening_a_display_source_compresses() {
        let knee = |p: Process, raw: bool, ev: f64| {
            let mut s = DevelopSettings { process: p.version(), ..Default::default() };
            s.light.exposure = ev;
            let frame = crate::geometry::Frame::new(64, 8, &s, false);
            let info = SourceInfo { raw, ..Default::default() };
            FinishParams::new(FinishParamsInput {
                settings: &s,
                frame: &frame,
                info: &info,
                image_size: (64, 8),
                px_per_long: 64.0,
                air_pre: 0.0,
                shadow_key: None,
                hs_range: None,
                space: OutputSpace::Srgb,
                draft: false,
                profile_look_applied: false,
            })
            .expo_knee
        };
        assert_eq!(knee(Process::V23, false, 1.0), EXPOSURE_KNEE);
        assert_eq!(knee(Process::V23, true, 1.0), 0.0, "raws keep their tone curve's roll-off");
        // (the knee is on for a local Exposure too: a gain of 1 or less is a plain gain in `exposure_scale`)
        assert_eq!(knee(Process::V23, false, -1.0), EXPOSURE_KNEE);
        assert_eq!(expose([0.9; 3], 0.5, EXPOSURE_KNEE), [0.45; 3], "darkening is a plain gain");
        for p in Process::ALL.into_iter().filter(|p| *p < Process::V23) {
            assert_eq!(knee(p, false, 1.0), 0.0, "{p:?} keeps its plain gain");
        }
    }

    #[test]
    fn a_local_exposure_brush_keeps_the_highlights_too() {
        // a mask over the whole frame brightening a display-referred ramp by +1.5 EV, Exposure at 0: V20 turns the
        // upper part flat white, V23 keeps it a gradient
        use lightcraft_develop::{LocalAdjustments, Mask, MaskComponent, MaskOp, MaskShape};
        let src = lightcraft_raster::Rgb32f::from_fn(256, 4, |x, _| [(x as f32 / 255.0).powf(2.2); 3]);
        let row = |p: Process| {
            let mut s = DevelopSettings { process: p.version(), ..Default::default() };
            s.masks.push(Mask {
                components: vec![MaskComponent {
                    name: None,
                    op: MaskOp::Add,
                    invert: false,
                    shape: MaskShape::Radial {
                        center: lightcraft_geom::Point::new(0.5, 0.5),
                        rx: 4.0,
                        ry: 4.0,
                        angle: 0.0,
                        feather: 0.0,
                        invert: false,
                        roundness: 100.0,
                    },
                    depth: None,
                }],
                adjust: LocalAdjustments { exposure: 1.5, ..Default::default() },
                ..Default::default()
            });
            let r = crate::render(&src, &SourceInfo::default(), &s, &crate::RenderRequest::fit(256, 4));
            (0..256).map(|x| r.image.get(x, 2)[1]).collect::<Vec<u8>>()
        };
        let (before, v22) = (row(Process::V20), row(Process::V23));
        let white = |r: &[u8]| r.iter().filter(|v| **v >= 254).count();
        assert!(white(&before) > 80 && white(&v22) * 4 < white(&before), "flat white: V20 {}, V23 {}", white(&before), white(&v22));
        assert!(v22.windows(2).all(|p| u16::from(p[1]) + 1 >= u16::from(p[0])), "V23 stays a ramp: {v22:?}");
    }

    #[test]
    fn a_brightened_jpeg_keeps_its_highlights() {
        // a display-referred ramp from black to white at +1.5 EV: V20 turns its whole upper part flat white, V23
        // keeps it a gradient up to white, and both treat the darks alike
        let src = lightcraft_raster::Rgb32f::from_fn(256, 4, |x, _| [(x as f32 / 255.0).powf(2.2); 3]);
        let row = |p: Process| {
            let mut s = DevelopSettings { process: p.version(), ..Default::default() };
            s.light.exposure = 1.5;
            let r = crate::render(&src, &SourceInfo::default(), &s, &crate::RenderRequest::fit(256, 4));
            (0..256).map(|x| r.image.get(x, 2)[1]).collect::<Vec<u8>>()
        };
        let (before, v22) = (row(Process::V20), row(Process::V23));
        let white = |r: &[u8]| r.iter().filter(|v| **v >= 254).count();
        assert!(white(&before) > 80 && white(&v22) * 4 < white(&before), "flat white: V20 {}, V23 {}", white(&before), white(&v22));
        // (8-bit output is dithered: one code of slack)
        assert!(v22.windows(2).all(|p| u16::from(p[1]) + 1 >= u16::from(p[0])), "V23 stays a ramp: {v22:?}");
        assert!((0..60).all(|x| before[x].abs_diff(v22[x]) <= 1), "the darks move alike");
    }

    #[test]
    fn hdr_chroma_keeps_a_small_last_scale_on_saturated_rays() {
        let knots = std::array::from_fn(|i| [(i + 1) as f32 / 33.0; 2]);
        let mut k = [4.0; 8];
        k[7] = 1e-7;
        let curve = crate::tone::CameraTone::new(knots).unwrap().with_chroma(k).unwrap();
        // Signed wide-gamut RGB with very little luminance. At the final knot,
        // 4 + (1e-7 - 4) rounds to zero and loses the red contribution.
        let ray = [1e6, -1e6 * (0.2627 / 0.678), 0.0];
        let bound = ChromaBound::new(*curve.chroma());
        let at = |o| monotone_chroma(&bound, ray, o, 4.0);
        for space in OutputSpace::ALL {
            let m = space.from_working();
            let shown = |o| gamut_map_to(mul3(&m, at(o)), space.luma(), 4.0).0;
            let mut prev = shown(0.75);
            for i in 1..=256 {
                let c = shown(0.75 + i as f32 / 512.0);
                assert!(prev.iter().zip(c).all(|(a, b)| b >= a - 2e-6), "{space:?} {i}: {prev:?} to {c:?}");
                prev = c;
            }
        }
        assert!((at(1.0)[0] - 1.1).abs() < 1e-6);
    }

    #[test]
    fn chroma_preserves_valid_scales_and_bounds_the_whole_interval() {
        let knots = std::array::from_fn(|i| [(i + 1) as f32 / 33.0; 2]);
        let curve = crate::tone::CameraTone::new(knots).unwrap();
        // A rising scale with the minimum of q(t) - rise*t strictly between
        // nodes. Checking the knots alone would leave a reversal here.
        let curve = curve.with_chroma([0.6, 0.6, 0.6, 0.6, 0.7, 1.0, 0.1, 1.3]).unwrap();
        let tone = ToneMap::camera_rolloff_hdr(&curve, 0.0, 0.0, 0.0, 4.0);
        let bound = ChromaBound::new(*curve.chroma());
        let spaces = OutputSpace::ALL.map(|space| (space, space.from_working(), space.luma()));
        for rgb in [[1.0, 1.0, 0.1], [1.0, 0.4, 0.2], [0.1, 0.2, 1.0], [1.0, 0.1, -0.1], [0.98, 1.0, 1.01]] {
            let ray = rgb.map(|v| v / luminance_2020(rgb) - 1.0);
            let mut previous = [[0.0f32; 3]; OutputSpace::ALL.len()];
            for i in 0..=4096 {
                let o = i as f32 / 1024.0;
                let c = monotone_chroma(&bound, ray, o, 4.0);
                for ((space, m, luma), prev) in spaces.iter().zip(&mut previous) {
                    let out = gamut_map_to(mul3(m, c), *luma, 4.0).0;
                    assert!(prev.iter().zip(out).all(|(a, b)| b >= a - 4e-6), "{rgb:?} {space:?} at {o}: {prev:?} to {out:?}");
                    *prev = out;
                }
                assert!((luminance_2020(c) - o).abs() < 2e-6);
                if rgb[0] == 0.98 && o < 3.5 {
                    for (v, r) in c.into_iter().zip(ray) {
                        assert!((v - o * (1.0 + r * tone.chroma_scale(o))).abs() < 1e-6);
                    }
                }
            }
        }
    }

    /// The search visits a few t per interval; its result is the greatest q under
    /// the rule over every t, never above the fit, and the fit for a constant k.
    #[test]
    fn chroma_envelope_matches_a_dense_search_over_every_t() {
        let scale = |k: &[f32; 8], t: f32| {
            let i = (t as usize).min(6);
            let f = t.min(7.0) - i as f32;
            (1.0 - f) * k[i] + f * k[i + 1]
        };
        let fits = [
            [1.15, 1.1, 1.05, 1.0, 0.9, 0.55, 0.45, 0.8],
            [1.0, 1.0, 1.0, 1.0, 1.0, 0.9, 0.2, 0.1],
            [0.6, 0.6, 0.6, 0.6, 0.7, 1.0, 0.1, 1.3],
            [0.2, 2.0, 0.3, 1.8, 0.2, 1.5, 0.1, 0.0],
            [0.7; 8],
        ];
        for k in fits {
            // past the last node no t adds a bound
            let grid: Vec<(f32, f32)> = (0..=14_000).map(|i| i as f32 / 2000.0).map(|t| (t, scale(&k, t))).collect();
            // the peak in node units: SDR and 2 stops of HDR
            for p in [7.0f32, 28.0] {
                for (rise, fall) in [(0.6, 0.4), (1.1, 1.0), (2.5, 0.2)] {
                    for j in 1..40 {
                        let x = p * j as f32 / 40.0;
                        let fit = x * scale(&k, x);
                        let dense = grid.iter().fold(fit, |q, &(t, kt)| {
                            if t <= x {
                                q.min((t * kt + (x - t) * rise).max(x * kt))
                            } else if t < p {
                                q.min((t * kt + (t - x) * fall).max((p - x) * (t * kt) / (p - t)))
                            } else {
                                q
                            }
                        });
                        let q = chroma_envelope(&k, fit, x, p, rise, fall);
                        assert!(q <= fit && q <= dense + 1e-4 && q >= dense - 5e-3, "{k:?} {p} {rise} {fall} at {x}: {q} vs {dense}");
                        if k == [0.7; 8] {
                            assert!(q >= fit - 1e-5 * fit, "constant scale at {x}: {q} vs {fit}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn separable_vignette_matches_the_direct_formula() {
        let (vx, vy, vw, vh) = (0.0f32, 0.0f32, 61.0f32, 41.0f32);
        let (mut zero, mut mid, mut one) = (false, false, false);
        let vigs = [(2.0, 1.0, 0.25, 0.6), (2.0, 0.5, 0.3, 0.8), (5.0, 1.0, 0.3, 0.5), (5.0, 0.0, 0.4, 0.7)];
        for aspect in [1.5f32, 0.6] {
            for (power, aspect_mix, start, width) in vigs {
                let v = Vig {
                    amount: -0.5,
                    start,
                    width,
                    aspect_mix,
                    power,
                    highlights: 0.0,
                    style: VignetteStyle::default(),
                    paint_flat: false,
                    keep_headroom: false,
                };
                let f = VigFalloff::new(&v, aspect);
                for y in 0..vh as usize {
                    for x in 0..vw as usize {
                        let u = (vx + x as f32 + 0.5) / vw * 2.0 - 1.0;
                        let vv = (vy + y as f32 + 0.5) / vh * 2.0 - 1.0;
                        let sx = 1.0 + (aspect - 1.0) * v.aspect_mix;
                        let sy = 1.0 + (1.0 / aspect - 1.0) * v.aspect_mix;
                        let (ax, ay) = ((u * sx.max(1.0) / sx.max(sy)).abs(), (vv * sy.max(1.0) / sx.max(sy)).abs());
                        let dist = (ax.powf(v.power) + ay.powf(v.power)).powf(1.0 / v.power);
                        let t_ref = smooth(v.start, v.start + v.width, dist);
                        let t = f.falloff(f.axis(u, true) + f.axis(vv, false));
                        // (this fork's split keeps the direct arithmetic, so photos of every process keep their exact render)
                        assert!((t - t_ref).abs() < 1e-7, "{power} {aspect} at {x},{y}: {t} vs {t_ref}");
                        zero |= t == 0.0;
                        one |= t == 1.0;
                        mid |= t > 0.0 && t < 1.0;
                    }
                }
            }
        }
        assert!(zero && mid && one, "the grid covers the whole falloff");
    }

    /// Process V29 bounds the camera look's chroma only: Contrast's own colour comes on top of it, and without either the
    /// render takes V27's.
    #[test]
    fn v29_keeps_the_edits_colour_beside_the_bounded_look() {
        let curve = |k: [f32; CHROMA_N]| {
            let knots = std::array::from_fn(|i| {
                let x = 2f32.powf(-10.0 + 10.0 * i as f32 / 31.0);
                [x, (x / (x + 0.18) * 1.18).min(0.9995)]
            });
            crate::tone::CameraTone::new(knots).unwrap().with_chroma(k).unwrap()
        };
        let src = lightcraft_raster::Rgb32f::from_fn(8, 8, |_, _| [0.12, 0.08, 0.06]);
        let chroma = |p: Process, k: [f32; CHROMA_N], contrast: f64| {
            let info = SourceInfo { raw: true, camera_tone: Some(curve(k)), ..Default::default() };
            let mut s = DevelopSettings { process: p.version(), ..Default::default() };
            s.light.contrast = contrast;
            let px = crate::render(&src, &info, &s, &crate::RenderRequest::fit(8, 8)).image.get(4, 4);
            i32::from(px[0]) - i32::from(px[2])
        };
        let look = [1.3; CHROMA_N];
        assert!(chroma(Process::V29, look, 0.0) > chroma(Process::V29, [1.0; CHROMA_N], 0.0), "the look colours");
        assert!((chroma(Process::V29, look, 0.0) - chroma(Process::V27, look, 0.0)).abs() <= 1, "in gamut the bound keeps the fit");
        assert!((chroma(Process::V29, look, 60.0) - chroma(Process::V27, look, 60.0)).abs() <= 2, "and Contrast's colour");
    }

    #[test]
    fn shared_tone_and_finish_match_pinned_legacy_values_at_neutral_highlights_and_channel_edges() {
        let disp = ToneMap::display(0.0, 0.0, 0.0);
        assert_eq!(disp.apply(0.0), 0.0);
        assert!((disp.apply(0.18) - 0.18).abs() < 2e-3);
        assert!((disp.apply(1.0) - 1.0).abs() < 2e-3);

        let roll = ToneMap::rolloff_hdr(20.0, 30.0, -10.0, 1.0);
        let (y_neutral, y_hi1, y_hi4) = (roll.apply(0.18), roll.apply(1.0), roll.apply(4.0));
        assert!(y_neutral.is_finite() && y_hi1 > y_neutral && y_hi4 > y_hi1 && y_hi4 <= 1.0);

        let st = capture_delta(1.0, 0.1, 0.5, 0.2);
        assert!(st.is_finite() && st > 0.0);

        let (mapped, t) = gamut_map_to([1.6, 0.05, 0.02], [0.2627, 0.6780, 0.0593], 1.0);
        assert!(t < GAMUT_WARN && mapped.iter().all(|&c| (0.0..=1.0).contains(&c)));
        assert!(mapped[0] > mapped[1] && mapped[1] >= mapped[2]);

        // Pinned real render covering neutral (0.18), highlights (4.0), and channel edges.
        let mut src = lightcraft_raster::Rgb32f::filled(8, 8, [0.18, 0.18, 0.18]);
        for x in 0..8 {
            src.data[x] = [4.0, 4.0, 4.0]; // row 0: highlight
            src.data[8 + x] = [1.6, 0.05, 0.02]; // row 1: red edge
            src.data[16 + x] = [0.01, 1.5, 0.02]; // row 2: green edge
            src.data[24 + x] = [0.02, 0.05, 1.8]; // row 3: blue edge
        }
        // the legacy pipeline: from V19 Highlights scales with the frame's tonal range (`crate::hs_range`), which
        // this 8 px chart barely has, so -30 no longer pulls the green edge out of the clip
        let mut s = DevelopSettings { process: Process::V17.version(), ..Default::default() };
        s.light.highlights = -30.0;
        s.light.shadows = 20.0;
        s.curve.master = vec![Point::new(0.0, 0.04), Point::new(0.5, 0.56), Point::new(1.0, 0.96)];
        s.curve.red = vec![Point::new(0.0, 0.0), Point::new(0.4, 0.46), Point::new(1.0, 1.0)];
        s.curve.blue = vec![Point::new(0.0, 0.0), Point::new(0.6, 0.54), Point::new(1.0, 1.0)];
        s.curve.refine_saturation = 25.0;
        s.detail.sharpen_amount = 40.0;
        s.vignette.amount = -20.0;
        s.grain.amount = 15.0;
        let out = crate::render(&src, &SourceInfo::default(), &s, &crate::RenderRequest::fit(8, 8)).image;
        let px = |row: usize, col: usize| out.data[row * 8 + col];
        let (hi, r_edge, g_edge, b_edge, neutral) = (px(0, 4), px(1, 4), px(2, 4), px(3, 4), px(5, 4));
        assert!(hi[0] > neutral[0] && hi[1] > neutral[1] && hi[2] > neutral[2]);
        assert!(r_edge[0] > r_edge[1] && r_edge[0] > r_edge[2]);
        assert!(g_edge[1] > g_edge[0] && g_edge[1] > g_edge[2]);
        assert!(b_edge[2] > b_edge[0] && b_edge[2] > b_edge[1]);
    }

    #[test]
    fn curve_luts_keep_1024_entries_when_composing_master_and_channel_curves() {
        let c = ToneCurve {
            highlights: -25.0,
            shadows: 20.0,
            master: vec![Point::new(0.0, 0.04), Point::new(0.5, 0.56), Point::new(1.0, 0.96)],
            red: vec![Point::new(0.0, 0.0), Point::new(0.4, 0.46), Point::new(1.0, 1.0)],
            blue: vec![Point::new(0.0, 0.0), Point::new(0.6, 0.54), Point::new(1.0, 1.0)],
            ..ToneCurve::default()
        };
        let luts = curve_luts(&c).expect("active curves");
        for lut in &luts {
            assert_eq!(lut.v.len(), 1024);
        }
        // (this fork's point curves are natural splines clipped to the graph)
        let spline = |pts: &[(f64, f64)]| {
            let mut l = MonotoneCurve::natural(pts).to_lut(1024);
            l.v.iter_mut().for_each(|v| *v = v.clamp(0.0, 1.0));
            l
        };
        let param = crate::curve::ParametricCurve::new(&c).to_lut();
        let master = spline(&[(0.0, 0.04), (0.5, 0.56), (1.0, 0.96)]);
        let red = spline(&[(0.0, 0.0), (0.4, 0.46), (1.0, 1.0)]);
        let blue = spline(&[(0.0, 0.0), (0.6, 0.54), (1.0, 1.0)]);
        let x = 512.0 / 1023.0;
        let base_mid = master.eval(param.eval(x));
        assert!((luts[1].v[512] - base_mid).abs() < 1e-4, "green/master-only mismatch");
        assert!((luts[0].v[512] - red.eval(base_mid)).abs() < 1e-3, "red composition mismatch");
        assert!((luts[2].v[512] - blue.eval(base_mid)).abs() < 1e-3, "blue composition mismatch");
        assert!((luts[0].v[512] - luts[1].v[512]).abs() > 0.01, "red must differ from master");
        assert!((luts[2].v[512] - luts[1].v[512]).abs() > 0.01, "blue must differ from master");
    }

    /// Verifies 8x8 Bayer dithering preserves endpoints, exact 8-bit quantization steps, and fractional levels.
    #[test]
    fn bayer_dithering_preserves_extremes_and_dithers_smoothly() {
        for y in 0..8 {
            for x in 0..8 {
                let d = bayer_dither_offset(x, y);
                // Zero is strictly 0 across all dither offsets
                assert_eq!(enc(0.0, d), 0);
                // One is strictly 255 across all dither offsets
                assert_eq!(enc(1.0, d), 255);
                // Exact 8-bit quantization steps have zero spatial noise
                for k in 0..=255 {
                    assert_eq!(enc(k as f32 / 255.0, d), k);
                }
            }
        }

        // Fractional level: 128.5 / 255.0 should dither equally between 128 and 129
        let v = 128.5 / 255.0;
        let mut sum = 0u32;
        let mut count_128 = 0;
        let mut count_129 = 0;
        for y in 0..8 {
            for x in 0..8 {
                let val = enc(v, bayer_dither_offset(x, y));
                sum += val as u32;
                if val == 128 {
                    count_128 += 1;
                } else if val == 129 {
                    count_129 += 1;
                }
            }
        }
        assert_eq!(count_128, 32);
        assert_eq!(count_129, 32);
        assert_eq!(sum, 32 * 128 + 32 * 129);

        // Fractional highlight level: 254.5 / 255.0 should dither equally between 254 and 255
        let v = 254.5 / 255.0;
        let mut sum_hl = 0u32;
        let mut count_254 = 0;
        let mut count_255 = 0;
        for y in 0..8 {
            for x in 0..8 {
                let val = enc(v, bayer_dither_offset(x, y));
                sum_hl += val as u32;
                if val == 254 {
                    count_254 += 1;
                } else if val == 255 {
                    count_255 += 1;
                }
            }
        }
        assert_eq!(count_254, 32);
        assert_eq!(count_255, 32);
        assert_eq!(sum_hl, 32 * 254 + 32 * 255);
    }

    #[test]
    fn grain_field_is_zero_at_degenerate_coordinates() {
        for (x, y) in [(f32::NAN, 1.0), (1.0, f32::INFINITY), (f32::NEG_INFINITY, f32::NAN)] {
            assert_eq!(grain_field(x, y, 7), 0.0);
        }
    }

    /// Lightroom's grain at 100 / 25 / 50 on a 6000 px export (measured on its export of the grain test raw):
    /// noise of unit variance whose neighbouring pixels correlate at 0.52 and whose pixels two apart don't.
    #[test]
    fn grain_has_the_statistics_of_lightroom_grain() {
        let (amt, cell, coarse) = grain_params(1.0, 0.25, 0.5, 6000.0);
        assert!((amt - 1.0).abs() < 1e-6 && (cell - 1.5).abs() < 1e-6 && coarse == 0.0, "{amt} {cell} {coarse}");
        let n = 256;
        let f: Vec<f32> = (0..n * n).map(|i| grain_noise(((i % n) as f32 + 0.5) / cell, ((i / n) as f32 + 0.5) / cell, coarse, 7)).collect();
        let mean = f.iter().sum::<f32>() / f.len() as f32;
        let var = f.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / f.len() as f32;
        let corr = |dx: usize| {
            let (mut s, mut c) = (0.0, 0);
            for y in 0..n {
                for x in 0..n - dx {
                    s += (f[y * n + x] - mean) * (f[y * n + x + dx] - mean);
                    c += 1;
                }
            }
            s / c as f32 / var
        };
        assert!(mean.abs() < 0.05 && (var.sqrt() - 1.0).abs() < 0.05, "mean {mean} std {}", var.sqrt());
        assert!((corr(1) - 0.52).abs() < 0.06, "lag 1: {}", corr(1));
        assert!(corr(2).abs() < 0.08 && corr(3).abs() < 0.1, "lags 2, 3: {} {}", corr(2), corr(3));
        // strongest at mid grey, 0.066 at the ends; a downsized render keeps less of it, a coarser Size more per cell
        assert!((grain_strength(0.5) - 0.084).abs() < 1e-3 && (grain_strength(0.0) - 0.0575).abs() < 1e-6);
        assert!(grain_params(1.0, 0.25, 0.5, 1500.0).0 < 0.6 && grain_params(1.0, 0.25, 0.5, 600.0).0 > 0.0);
        // a hostile coordinate or seed doesn't panic
        let _ = (grain_noise(f32::MAX, f32::NAN, 0.5, u32::MAX), grain_noise(f32::INFINITY, -1e30, 0.0, 0));
    }

    #[test]
    fn refine_saturation_restores_the_pre_curve_saturation() {
        let before = [0.5, 0.3, 0.2];
        let after = [0.7, 0.35, 0.15]; // a contrasty curve: more saturated
        assert_eq!(refine_saturation(before, after, 1.0), after);
        let r = refine_saturation(before, after, 0.0);
        let sat = |e: [f32; 3]| (e[0] - e[2]) / (0.2126 * e[0] + 0.7152 * e[1] + 0.0722 * e[2]);
        assert!((sat(r) - sat(before)).abs() < 1e-4, "{r:?}");
        let half = refine_saturation(before, after, 0.5);
        assert!(sat(half) > sat(before) && sat(half) < sat(after));
        // luma is kept
        let y = |e: [f32; 3]| 0.2126 * e[0] + 0.7152 * e[1] + 0.0722 * e[2];
        assert!((y(r) - y(after)).abs() < 1e-5);
    }

    /// Digital noise is a sensor's (the channels differ, the shadows are noisier than the highlights); colour noise
    /// leaves a grey its brightness and gives it colour; film's grain is the same in the three channels.
    #[test]
    fn grain_styles_are_film_a_sensor_and_colour() {
        let stats = |style, v: f32| {
            let n = 4096;
            let (mut mean, mut chroma) = (Vec::with_capacity(n), 0.0f32);
            for i in 0..n {
                let e = grain_apply([v; 3], (i % 64) as f32 * 0.7 + 0.3, (i / 64) as f32 * 0.7 + 0.3, 1.0, 0.0, 11, style);
                mean.push((e[0] + e[1] + e[2]) / 3.0 - v);
                chroma += (e[0] - e[1]).abs() + (e[1] - e[2]).abs();
            }
            let std = (mean.iter().map(|m| m * m).sum::<f32>() / n as f32).sqrt();
            (std, chroma / n as f32)
        };
        let (film, film_chroma) = stats(GrainStyle::Film, 0.5);
        assert!((film - grain_strength(0.5)).abs() < 0.01 && film_chroma < 1e-6, "film {film} {film_chroma}");
        let (dark, digital_chroma) = stats(GrainStyle::Digital, 0.1);
        let (light, _) = stats(GrainStyle::Digital, 0.9);
        assert!(dark > 1.5 * light && light > 0.02 && digital_chroma > 0.02, "digital {dark} {light} {digital_chroma}");
        let (colour, colour_chroma) = stats(GrainStyle::Color, 0.5);
        assert!(colour < 1e-6 && colour_chroma > 0.05, "colour {colour} {colour_chroma}");
        // hostile numbers: no panic
        for style in GrainStyle::ALL {
            let _ = grain_apply([f32::NAN, f32::INFINITY, -1e30], f32::MAX, f32::NAN, 1.0, 0.5, u32::MAX, style);
        }
    }

    #[test]
    fn a_lut_sees_srgb_primaries_whatever_the_output() {
        use crate::output::OutputSpace;
        // a table far from the identity: red and blue swapped, green lifted
        let n = 9;
        let mut data = Vec::new();
        for b in 0..n {
            for g in 0..n {
                for r in 0..n {
                    let f = |v: usize| v as f32 / (n - 1) as f32;
                    data.push([f(b), f(g) * 0.8 + 0.1, f(r)]);
                }
            }
        }
        let lut = crate::lut::Lut3d { size: n, data, domain_min: [0.0; 3], domain_max: [1.0; 3], title: None };
        assert!(lut_space(&OutputSpace::Srgb.from_working()).is_none(), "sRGB needs no conversion");
        for space in [OutputSpace::DisplayP3, OutputSpace::AdobeRgb, OutputSpace::ProPhoto, OutputSpace::Rec2020] {
            let sp = lut_space(&space.from_working()).unwrap();
            for c in [[0.2f32, 0.5, 0.7], [0.8, 0.3, 0.2], [0.5, 0.5, 0.5], [0.9, 0.7, 0.1], [0.05, 0.4, 0.2]] {
                // the colour as this output holds it, through the lookup, and back in sRGB's numbers
                let held = mul3(&sp.1, c.map3(srgb_to_linear)).map3(linear_to_srgb);
                let out = look_pixel(Some((&lut, 1.0)), None, held, Some(&sp), false);
                let back = mul3(&sp.0, out.map3(srgb_to_linear)).map3(linear_to_srgb);
                let want = lut.apply(c);
                assert!((0..3).all(|k| (back[k] - want[k]).abs() < 2e-3), "{space:?} {c:?}: {back:?} vs {want:?}");
                // and half the amount is half way, in the same primaries
                let half = look_pixel(Some((&lut, 0.5)), None, held, Some(&sp), false);
                let half = mul3(&sp.0, half.map3(srgb_to_linear)).map3(linear_to_srgb);
                assert!((0..3).all(|k| (half[k] - (c[k] + want[k]) / 2.0).abs() < 2e-3), "{space:?} {c:?} at half: {half:?}");
            }
        }
    }

    /// A table that lifts black to `black` and pulls white to 0.97, straight in between.
    fn lifted(black: [f32; 3]) -> crate::lut::Lut3d {
        let n = 2;
        let at = |v: usize, b: f32| if v == 0 { b } else { 0.97 };
        let mut data = Vec::new();
        for b in 0..n {
            for g in 0..n {
                for r in 0..n {
                    data.push([at(r, black[0]), at(g, black[1]), at(b, black[2])]);
                }
            }
        }
        crate::lut::Lut3d { size: n, data, domain_min: [0.0; 3], domain_max: [1.0; 3], title: None }
    }

    #[test]
    fn fade_takes_out_the_black_a_look_lifts_and_lifts_it_further() {
        let faded = |fade: f64| DevelopSettings { profile: lightcraft_develop::Profile { fade, ..Default::default() }, ..Default::default() };
        // (a tinted black, as a cross process or an expired film gives)
        for (black, k) in [([0.086, 0.086, 0.086], 1.0), ([0.15, 0.076, 0.08], 1.0), ([0.0, 0.004, 0.094], 1.0), ([0.055, 0.055, 0.055], 1.6)] {
            let lut = lifted(black);
            let at = |fade: f64, v: f32| {
                look_pixel(Some((&lut, k)), fade_lift(&faded(fade), &SourceInfo::default(), Some((&lut, k))), [v; 3], None, false)
            };
            assert!(fade_lift(&faded(0.0), &SourceInfo::default(), Some((&lut, k))).is_none(), "at 0 nothing is done");
            // −100 lands the look's black on deep black in every channel, −50 half way, +100 above it
            let (all, half, none, more) = (at(-100.0, 0.0), at(-50.0, 0.0), at(0.0, 0.0), at(100.0, 0.0));
            for i in 0..3 {
                assert!(all[i].abs() < 1e-5, "{black:?}: {all:?}");
                assert!((half[i] - none[i] / 2.0).abs() < 1e-5, "{black:?}: {half:?} of {none:?}");
                assert!(more[i] > none[i] + 0.04 && more[i] < none[i] + 0.12, "{black:?}: {more:?} over {none:?}");
            }
            for fade in [-100.0, -60.0, -10.0, 35.0, 100.0] {
                let mut last = [-1.0f32; 3];
                for j in 0..=512 {
                    let v = j as f32 / 512.0;
                    let (e, was) = (at(fade, v), at(0.0, v));
                    for i in 0..3 {
                        assert!(e[i] >= last[i], "{black:?} at {fade}: the tones stay in order at {v}: {e:?} after {last:?}");
                        assert!(was[i] < 0.5 || e[i] == was[i], "{black:?} at {fade}: the brighter half stays as it is: {e:?} was {was:?}");
                    }
                    last = e;
                }
            }
        }
        // without a look: nothing to take out, the same lift
        assert!(fade_lift(&faded(-100.0), &SourceInfo::default(), None).is_none());
        assert_eq!(fade_lift(&faded(100.0), &SourceInfo::default(), None), Some([FADE_UP; 3]));
        // a look that lifts nothing has nothing to take out either
        let flat = lifted([0.0; 3]);
        assert!(fade_lift(&faded(-100.0), &SourceInfo::default(), Some((&flat, 1.0))).is_none());
        // a built-in look's black is its curves'
        let mut s = faded(-100.0);
        s.profile.id = "lc.film.cool-fade".into();
        let lift = fade_lift(&s, &SourceInfo::default(), None).unwrap();
        assert!(lift.iter().all(|l| (0.07 + l * fade_weight(0.07)).abs() < 1e-3), "{lift:?}");
        // hostile numbers and tables: no panic, and a table that turns the picture round is not torn apart
        for fade in [f64::NAN, f64::INFINITY, -f64::INFINITY] {
            let _ = fade_lift(&faded(fade), &SourceInfo::default(), Some((&lifted([f32::NAN, f32::INFINITY, -1.0]), 2.0)));
        }
        let inverse = fade_lift(&faded(-100.0), &SourceInfo::default(), Some((&lifted([1.0; 3]), 1.0))).unwrap();
        assert!(inverse.iter().all(|l| l.abs() <= 1.0), "{inverse:?}");
        let _ = fade_apply(f32::NAN, 0.1);
    }

    #[test]
    fn fade_is_the_same_whatever_the_outputs_primaries() {
        use crate::output::OutputSpace;
        let lift = Some([-0.12, -0.05, 0.1]);
        for space in [OutputSpace::DisplayP3, OutputSpace::AdobeRgb, OutputSpace::ProPhoto, OutputSpace::Rec2020] {
            let sp = lut_space(&space.from_working()).unwrap();
            for c in [[0.2f32, 0.3, 0.25], [0.6, 0.2, 0.3], [0.3, 0.3, 0.3], [0.9, 0.7, 0.4]] {
                let held = mul3(&sp.1, c.map3(srgb_to_linear)).map3(linear_to_srgb);
                let back = mul3(&sp.0, look_pixel(None, lift, held, Some(&sp), false).map3(srgb_to_linear)).map3(linear_to_srgb);
                let want = look_pixel(None, lift, c, None, false);
                assert!((0..3).all(|k| (back[k] - want[k]).abs() < 2e-3), "{space:?} {c:?}: {back:?} vs {want:?}");
            }
        }
    }

    #[test]
    fn srgb_table_matches_the_exact_curve() {
        let lut = srgb_lut();
        let mut worst = 0.0f32;
        for i in 0..=200_000 {
            // dense near black, where the curve bends most
            let v = (i as f32 / 200_000.0).powi(3);
            worst = worst.max((encode_srgb(lut, v) - linear_to_srgb(v)).abs());
        }
        assert!(worst < 2e-5, "{worst}");
        assert_eq!(encode_srgb(lut, -1.0), 0.0);
        assert!((encode_srgb(lut, 2.0) - 1.0).abs() < 1e-6);
    }
}
