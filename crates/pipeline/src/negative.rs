//! Negative conversion ([`lightcraft_develop::Negative`], `docs/negative-conversion.md`): a scan or a camera photo of
//! film turned into a positive at the start of the scene-linear stage, before White Balance and Exposure, so every tool
//! after it works forwards on the positive.
//!
//! The model is the darkroom's, in densities. A channel's transmittance relative to the clear film is `t = I / base`
//! (dividing by the base takes the orange mask of a colour negative out), its density above the base `d = -log10 t`.
//! A negative is dense where the scene was bright, and film's density grows with the log of the exposure, so the scene's
//! light comes back as `10^(range · (d - high) / (high - low))`: white at the highlights' density `high`, the shadows'
//! density `low` a `range` of decades below it. Each channel has its own `low` and `high` (each layer of a colour film
//! has its own speed and contrast, and the base and the light their own colour), so a neutral highlight and a neutral
//! shadow come out neutral. Enlarger filtration is a gain per channel of 10^(0.01 · CC) with the brightness kept.
//!
//! The analysis ([`analyse`], [`analyse_roll`]) reads the base from the clearest film (the rebate between frames when
//! the scan shows it, else the thinnest part of the frame), and the clip points from percentiles of each channel's
//! densities inside the frame, a border left out (the film holder, the rebate, light around the film). The native Apple
//! renderer implements [`Params::apply`] (`NegativeKernel` in the app), so its constants are public.

use lightcraft_develop::{DevelopSettings, Negative, NegativeKind};
use lightcraft_raster::Rgb32f;
use lightcraft_raster::resample::{Filter, fit};

use crate::for_rows;

/// Rec. 2020 luminance weights (the working space's): a black-and-white negative's single density, and the brightness
/// filtration keeps.
pub const LUMA: [f32; 3] = [0.2627, 0.6780, 0.0593];
/// The thinnest transmittance read (a density of 6): darker input (noise, a black holder) is as dense as this.
pub const MIN_T: f32 = 1e-6;
/// The brightest a converted pixel gets (a density far past the highlights' would overflow).
pub const MAX_L: f32 = 64.0;
/// How far the highlight clip point moves at its ends, as a part of the frame's density range.
pub const WHITE_REACH: f32 = 0.3;
/// The light of the shadow clip point, at its ends, in units of the light at the shadows' density (10^-range).
pub const BLACK_REACH: f32 = 2.0;
/// The part of the frame on each side the analysis leaves out (the holder, the rebate, light around the film).
pub const BORDER: f64 = 0.1;
/// The density percentiles the clip points are read at: the shadows' and the highlights'.
pub const LOW_PERCENTILE: f64 = 0.001;
pub const HIGH_PERCENTILE: f64 = 0.997;
/// Typical film contrast (density per decade of exposure): the range of scene light the clip points span is the
/// frame's density range over it.
pub const COLOR_GAMMA: f64 = 0.6;
pub const BW_GAMMA: f64 = 0.65;
/// The range is kept within these decades.
pub const RANGE_LIMITS: [f64; 2] = [1.0, 3.5];
/// A channel at or above this (the white of an 8- or 16-bit scan) is clipped: the base is not read from it.
const CLIPPED: f32 = 0.998;
/// Long edge of the proxy the analysis reads.
const PROXY_EDGE: usize = 512;
/// [`looks_like`]: the share of a negative's pixels (all but its densest twentieth) that are orange or red (a scene's
/// greens and blues make a negative's dense parts magenta or brown on top of the mask), and the most its brightest
/// twentieth is brighter than its densest (film holds a scene in a narrow range of light; a positive's shadows are far
/// darker than its highlights).
const LOOKS_ORANGE: f64 = 0.8;
const LOOKS_RANGE: f32 = 40.0;
/// [`looks_like`]: the film's clear base shows as a ceiling of light (its rebate, the gap between frames, a scene's
/// deep shadows): its brightest pixels (the 99.5th percentile) at most this much brighter than its brightest
/// twentieth, and at least [`LOOKS_AT_BASE`] of its pixels near them. A positive's highlights trail off instead.
/// Measured on the 188 test photos (every test camera, the warm ones included) against simulated scans: no photo
/// passes, nor comes within one check.
const LOOKS_CEILING: f32 = 1.1;
const LOOKS_AT_BASE: f64 = 0.05;

/// Whether `s` converts anything: on, with the Negative section's eye on.
pub fn active(s: &DevelopSettings) -> bool {
    s.negative.enabled && s.section_enabled("negative")
}

/// The per-pixel constants of a conversion, made safe: the values come from files, pastes and agents.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    pub kind: NegativeKind,
    /// 1 / base per channel.
    pub inv_base: [f32; 3],
    /// The density drawn as white, per channel (after the highlight clip).
    pub high: [f32; 3],
    /// 1 / (high - low) per channel (after the highlight clip).
    pub inv_span: [f32; 3],
    /// Decades between the clip points (after Contrast).
    pub range: f32,
    /// The shadow clip's light: `L' = (L - floor) / (1 - floor)`, positive crushes, negative lifts.
    pub floor: f32,
    /// Filtration gains, brightness kept.
    pub gain: [f32; 3],
    /// A slide's exposure (2^(white / 100)) and contrast power (2^(contrast / 100)).
    pub slide_gain: f32,
    pub slide_power: f32,
}

fn finite_or(v: f64, d: f64) -> f64 {
    if v.is_finite() { v } else { d }
}

impl Params {
    pub fn new(n: &Negative) -> Params {
        let unit = |v: f64| (finite_or(v, 0.0) / 100.0).clamp(-1.0, 1.0);
        let inv_base = n.base.map(|b| if b.is_finite() && b > MIN_T as f64 { (1.0 / b) as f32 } else { 1.0 });
        let (mut low, mut high) = (n.low.map(|v| finite_or(v, 0.0).clamp(-1.0, 6.0)), n.high.map(|v| finite_or(v, 1.2).clamp(-1.0, 6.0)));
        if n.kind == NegativeKind::Bw {
            let mean = |a: [f64; 3]| (a[0] + a[1] + a[2]) / 3.0;
            (low, high) = ([mean(low); 3], [mean(high); 3]);
        }
        let w = unit(n.white);
        let mut hi = [0f32; 3];
        let mut inv_span = [1f32; 3];
        for c in 0..3 {
            let span = (high[c] - low[c]).max(0.02);
            let h = high[c] - WHITE_REACH as f64 * span * w;
            hi[c] = h as f32;
            inv_span[c] = (1.0 / (h - low[c]).max(0.02)) as f32;
        }
        let c = unit(n.contrast);
        let range = (finite_or(n.range, 2.0).clamp(RANGE_LIMITS[0], RANGE_LIMITS[1]) * 2f64.powf(c)) as f32;
        let floor = (unit(n.black) as f32 * BLACK_REACH * 10f32.powf(-range)).clamp(-0.5, 0.5);
        let cc = |v: f64| 10f32.powf(0.01 * finite_or(v, 0.0).clamp(-50.0, 50.0) as f32);
        let g = [cc(n.cyan_red), cc(n.magenta_green), cc(n.yellow_blue)];
        let y = g[0] * LUMA[0] + g[1] * LUMA[1] + g[2] * LUMA[2];
        let gain = if n.kind == NegativeKind::Bw { [1.0; 3] } else { g.map(|v| v / y) };
        Params { kind: n.kind, inv_base, high: hi, inv_span, range, floor, gain, slide_gain: 2f32.powf(w as f32), slide_power: 2f32.powf(c as f32) }
    }

    /// One pixel (linear Rec. 2020) converted.
    pub fn apply(&self, p: [f32; 3]) -> [f32; 3] {
        let t = [p[0] * self.inv_base[0], p[1] * self.inv_base[1], p[2] * self.inv_base[2]];
        let light = |d: f32, c: usize| 10f32.powf(self.range * (d - self.high[c]) * self.inv_span[c]).min(MAX_L);
        let density = |t: f32| -(t.max(MIN_T).log10());
        let l = match self.kind {
            NegativeKind::Color => [light(density(t[0]), 0), light(density(t[1]), 1), light(density(t[2]), 2)],
            NegativeKind::Bw => {
                let y = t[0] * LUMA[0] + t[1] * LUMA[1] + t[2] * LUMA[2];
                [light(density(y), 1); 3]
            }
            NegativeKind::Slide => t.map(|v| (v.max(0.0).powf(self.slide_power) * self.slide_gain).min(MAX_L)),
        };
        let k = 1.0 / (1.0 - self.floor);
        [0, 1, 2].map(|c| (((l[c] - self.floor) * k).max(0.0) * self.gain[c]).min(MAX_L))
    }
}

/// Convert `img` (linear Rec. 2020, the resampled source before White Balance) in place, when `s` asks for it.
pub fn apply(img: &mut Rgb32f, s: &DevelopSettings) {
    if !active(s) {
        return;
    }
    let p = Params::new(&s.negative);
    let w = img.width;
    for_rows(&mut img.data, w, |_, row| {
        for px in row.iter_mut() {
            *px = if px.iter().all(|v| v.is_finite()) { p.apply(*px) } else { [0.0; 3] };
        }
    });
}

/// What the analysis found: what `negative.auto` writes into [`Negative`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Analysis {
    pub base: [f64; 3],
    pub low: [f64; 3],
    pub high: [f64; 3],
    pub range: f64,
}

impl Analysis {
    /// A conversion of kind `kind` with these values, on, its sliders at 0 (they adjust what the analysis found).
    pub fn written(&self, kind: NegativeKind) -> Negative {
        Negative { enabled: true, kind, base: self.base, low: self.low, high: self.high, range: self.range, ..Negative::default() }
    }
}

/// The source's finite pixels on a proxy of at most [`PROXY_EDGE`], and whether each lies inside the frame (the
/// border left out).
fn proxy(src: &Rgb32f) -> Vec<([f32; 3], bool)> {
    let small = fit(src, PROXY_EDGE, PROXY_EDGE, Filter::Box);
    let (w, h) = (small.width, small.height);
    let inside = |x: usize, y: usize| {
        let (fx, fy) = ((x as f64 + 0.5) / w.max(1) as f64, (y as f64 + 0.5) / h.max(1) as f64);
        (BORDER..=1.0 - BORDER).contains(&fx) && (BORDER..=1.0 - BORDER).contains(&fy)
    };
    small
        .data
        .iter()
        .enumerate()
        .filter(|(_, p)| p.iter().all(|v| v.is_finite()))
        .map(|(i, p)| (p.map(|v| v.max(0.0)), inside(i % w.max(1), i / w.max(1))))
        .collect()
}

fn luma(p: [f32; 3]) -> f32 {
    p[0] * LUMA[0] + p[1] * LUMA[1] + p[2] * LUMA[2]
}

/// The value at quantile `q` (0..1) of `v` (reordered). `None` when empty.
fn quantile(v: &mut [f32], q: f64) -> Option<f32> {
    if v.is_empty() {
        return None;
    }
    let i = ((v.len() - 1) as f64 * q.clamp(0.0, 1.0)).round() as usize;
    let (_, m, _) = v.select_nth_unstable_by(i.min(v.len() - 1), f32::total_cmp);
    Some(*m)
}

/// The film base of `px`: the clearest film. For a negative, the median colour of the brightest 1 % of the pixels that
/// are not clipped (a colour negative's must also be orange: red over green over blue, so light around the film is not
/// taken for it); for a slide the brightest 0.5 %, clipped or not (its light). The rebate is the clearest film when the
/// scan shows it; without one, the thinnest shadows stand in.
fn base_of(px: &[([f32; 3], bool)], kind: NegativeKind) -> Option<[f64; 3]> {
    // (a channel at the format's white is clipped: its colour is not the film's)
    let unclipped = |p: &[f32; 3]| kind == NegativeKind::Slide || p[0].max(p[1]).max(p[2]) < CLIPPED;
    let orange = |p: &[f32; 3]| kind != NegativeKind::Color || (p[0] > p[1] && p[1] > p[2] && p[2] < 0.85 * p[0]);
    let mut pick: Vec<[f32; 3]> = px.iter().map(|(p, _)| *p).filter(|p| unclipped(p) && orange(p) && luma(*p) > 0.0).collect();
    if pick.len() < 16 {
        pick = px.iter().map(|(p, _)| *p).filter(|p| luma(*p) > 0.0).collect();
    }
    let share = if kind == NegativeKind::Slide { 0.995 } else { 0.99 };
    let mut l: Vec<f32> = pick.iter().map(|p| luma(*p)).collect();
    let cut = quantile(&mut l, share)?;
    let bright: Vec<[f32; 3]> = pick.into_iter().filter(|p| luma(*p) >= cut).collect();
    let mut out = [0f64; 3];
    for (c, o) in out.iter_mut().enumerate() {
        let mut ch: Vec<f32> = bright.iter().map(|p| p[c]).collect();
        *o = quantile(&mut ch, 0.5)? as f64;
    }
    out.iter().all(|v| v.is_finite() && *v > MIN_T as f64).then_some(out)
}

/// Densities above `base` of the pixels inside the frame: per channel, or (black and white) one, repeated.
fn densities(px: &[([f32; 3], bool)], kind: NegativeKind, base: [f64; 3]) -> [Vec<f32>; 3] {
    let inv = base.map(|b| (1.0 / b.max(MIN_T as f64)) as f32);
    let d = |t: f32| -(t.max(MIN_T).log10());
    let mut out: [Vec<f32>; 3] = Default::default();
    for (p, inside) in px {
        if !inside {
            continue;
        }
        let t = [p[0] * inv[0], p[1] * inv[1], p[2] * inv[2]];
        if kind == NegativeKind::Bw {
            out[0].push(d(luma(t)));
        } else {
            for c in 0..3 {
                out[c].push(d(t[c]));
            }
        }
    }
    if kind == NegativeKind::Bw {
        (out[1], out[2]) = (out[0].clone(), out[0].clone());
    }
    out
}

/// The clip points and range of a set of densities.
fn levels(mut d: [Vec<f32>; 3], kind: NegativeKind) -> Option<([f64; 3], [f64; 3], f64)> {
    let mut low = [0f64; 3];
    let mut high = [0f64; 3];
    for c in 0..3 {
        low[c] = quantile(&mut d[c], LOW_PERCENTILE)? as f64;
        high[c] = quantile(&mut d[c], HIGH_PERCENTILE)? as f64;
        if high[c] - low[c] < 0.05 {
            high[c] = low[c] + 0.05;
        }
    }
    let gamma = if kind == NegativeKind::Bw { BW_GAMMA } else { COLOR_GAMMA };
    let span = (0..3).map(|c| high[c] - low[c]).sum::<f64>() / 3.0;
    Some((low, high, (span / gamma).clamp(RANGE_LIMITS[0], RANGE_LIMITS[1])))
}

/// The analysis of one frame (`src`: the photo's linear source, Rec. 2020). `base`: the film base picked on the photo
/// ([`base_at`]); `None` finds it. A slide keeps the default clip points (only its light is taken out). `None` when
/// the source has no usable pixel.
pub fn analyse(src: &Rgb32f, kind: NegativeKind, base: Option<[f64; 3]>) -> Option<Analysis> {
    let px = proxy(src);
    let base = match base.filter(|b| b.iter().all(|v| v.is_finite() && *v > MIN_T as f64)) {
        Some(b) => b,
        None => base_of(&px, kind)?,
    };
    if kind == NegativeKind::Slide {
        let d = Negative::default();
        return Some(Analysis { base, low: d.low, high: d.high, range: d.range });
    }
    let (low, high, range) = levels(densities(&px, kind, base), kind)?;
    Some(Analysis { base, low, high, range })
}

/// The analysis of a roll: each frame keeps its own base's brightness (a scan's exposure may change from frame to
/// frame) with the roll's colour of it (the frames' median: one film, one mask), and every frame shares the clip
/// points of the roll's densities pooled, so a dark frame stays darker than a bright one and every frame has the same
/// balance. `None` for a frame that has no usable pixel (and for all, with none).
pub fn analyse_roll(frames: &[&Rgb32f], kind: NegativeKind) -> Vec<Option<Analysis>> {
    let px: Vec<Vec<([f32; 3], bool)>> = frames.iter().map(|f| proxy(f)).collect();
    let own: Vec<Option<[f64; 3]>> = px.iter().map(|p| base_of(p, kind)).collect();
    let found: Vec<[f64; 3]> = own.iter().flatten().copied().collect();
    if found.is_empty() {
        return vec![None; frames.len()];
    }
    // (the roll's base colour: each channel's median of the frames' bases as a share of their luminance)
    let lum = |b: [f64; 3]| b[0] * LUMA[0] as f64 + b[1] * LUMA[1] as f64 + b[2] * LUMA[2] as f64;
    let mut colour = [0f64; 3];
    for (c, o) in colour.iter_mut().enumerate() {
        let mut v: Vec<f32> = found.iter().map(|b| (b[c] / lum(*b).max(1e-9)) as f32).collect();
        *o = quantile(&mut v, 0.5).unwrap_or(1.0) as f64;
    }
    let bases: Vec<Option<[f64; 3]>> = own.iter().map(|b| b.map(|b| colour.map(|c| c * lum(b)))).collect();
    // (the roll's densities: every frame's, pooled, each frame weighed alike)
    let mut pooled: [Vec<f32>; 3] = Default::default();
    for (p, b) in px.iter().zip(&bases) {
        let Some(b) = b else { continue };
        let d = densities(p, kind, *b);
        let step = (d[0].len() / 20_000).max(1);
        for c in 0..3 {
            pooled[c].extend(d[c].iter().step_by(step));
        }
    }
    let shared = if kind == NegativeKind::Slide {
        let d = Negative::default();
        Some((d.low, d.high, d.range))
    } else {
        levels(pooled, kind)
    };
    bases.into_iter().map(|b| Some(Analysis { base: b?, low: shared?.0, high: shared?.1, range: shared?.2 })).collect()
}

/// The film base at normalized point (`x`, `y`) of the oriented source: the median of a small square around it
/// (a speck of dust on the rebate does not count). `None` outside the picture or on no usable pixel.
pub fn base_at(src: &Rgb32f, x: f64, y: f64) -> Option<[f64; 3]> {
    if !(x.is_finite() && y.is_finite()) || src.width == 0 || src.height == 0 {
        return None;
    }
    let (cx, cy) = ((x.clamp(0.0, 1.0) * src.width as f64) as usize, (y.clamp(0.0, 1.0) * src.height as f64) as usize);
    let r = (src.width.max(src.height) / 200).max(2);
    let mut ch: [Vec<f32>; 3] = Default::default();
    for yy in cy.saturating_sub(r)..=(cy + r).min(src.height - 1) {
        for xx in cx.saturating_sub(r)..=(cx + r).min(src.width - 1) {
            let Some(p) = src.data.get(yy * src.width + xx) else { continue };
            if p.iter().all(|v| v.is_finite()) {
                for c in 0..3 {
                    ch[c].push(p[c].max(0.0));
                }
            }
        }
    }
    let mut out = [0f64; 3];
    for c in 0..3 {
        out[c] = quantile(&mut ch[c], 0.5)? as f64;
    }
    out.iter().all(|v| *v > MIN_T as f64).then_some(out)
}

/// Whether `src` looks like a colour negative (the photo of one, not yet converted), as a scan shows one and a warm
/// positive (a lamp-lit room, a sunset) does not:
/// - orange from its clearest parts to its densest, as a mask makes it, and its clearest as orange as a film base
///   (green under 0.8 of red: a lamp-lit wall is paler);
/// - orange or red nearly all over ([`LOOKS_ORANGE`]): a positive has greens, blues or neutrals;
/// - in film's narrow range of light ([`LOOKS_RANGE`]);
/// - with its clear base in view ([`LOOKS_CEILING`]): a scan cropped inside the frame is not offered (it converts the
///   same from the Negative group).
///
/// Clipped pixels (light around the film, a sprocket hole) are left out. `None` when it does not, or the source has no
/// usable pixel.
pub fn looks_like(src: &Rgb32f) -> Option<NegativeKind> {
    let px: Vec<[f32; 3]> = proxy(src).into_iter().map(|(p, _)| p).filter(|p| p[0].max(p[1]).max(p[2]) < CLIPPED).collect();
    let mut l: Vec<f32> = px.iter().map(|p| luma(*p)).collect();
    let (lo, hi, top) = (quantile(&mut l, 0.05)?, quantile(&mut l, 0.95)?, quantile(&mut l, 0.995)?);
    let mean_of = |keep: &dyn Fn(f32) -> bool| {
        let (mut s, mut n) = ([0f64; 3], 0usize);
        for p in px.iter().filter(|p| keep(luma(**p))) {
            for c in 0..3 {
                s[c] += p[c] as f64;
            }
            n += 1;
        }
        (n > 0).then(|| s.map(|v| v / n as f64))
    };
    let orange = |c: [f64; 3]| c[0] > 0.0 && c[0] > c[1] * 1.15 && c[1] > c[2] * 1.15 && c[2] < 0.6 * c[0];
    let (dark, bright) = (mean_of(&|v| v <= lo)?, mean_of(&|v| v >= hi)?);
    let body: Vec<&[f32; 3]> = px.iter().filter(|p| luma(**p) >= lo).collect();
    let warm = body.iter().filter(|p| p[0] >= 0.95 * p[1] && p[2] < 0.9 * p[0]).count();
    let all_over = !body.is_empty() && warm as f64 >= LOOKS_ORANGE * body.len() as f64;
    let film_range = hi > lo * 1.5 && hi <= lo * LOOKS_RANGE;
    let at_base = l.iter().filter(|v| **v >= 0.85 * top).count();
    let base_shows = top <= hi * LOOKS_CEILING && at_base as f64 >= LOOKS_AT_BASE * l.len() as f64;
    (orange(dark) && orange(bright) && bright[1] < 0.8 * bright[0] && all_over && film_range && base_shows).then_some(NegativeKind::Color)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn neg(kind: NegativeKind) -> Negative {
        Negative { enabled: true, kind, base: [0.8, 0.5, 0.3], low: [0.1, 0.12, 0.15], high: [1.1, 1.2, 1.3], range: 2.0, ..Negative::default() }
    }

    /// A forward film model: scene light `e` (linear, white at about 1) to what a scanner reads through the negative.
    fn expose(e: [f32; 3], gamma: [f32; 3], mask: [f32; 3], light: [f32; 3]) -> [f32; 3] {
        const FLARE: f32 = 0.004;
        [0, 1, 2].map(|c| {
            let d = gamma[c] * ((e[c].max(0.0) + FLARE) / FLARE).log10();
            light[c] * mask[c] * 10f32.powf(-d)
        })
    }

    /// A scene in linear light: colour patches over a smooth lighting gradient, with a margin of unexposed film
    /// (the rebate, scene light 0) around the frame.
    fn scene(w: usize, h: usize) -> (Rgb32f, Vec<bool>) {
        let patches: [[f32; 3]; 8] = [
            [0.18, 0.18, 0.18],
            [0.45, 0.30, 0.20],
            [0.12, 0.25, 0.10],
            [0.10, 0.15, 0.40],
            [0.70, 0.68, 0.62],
            [0.04, 0.04, 0.05],
            [0.55, 0.12, 0.08],
            [0.30, 0.45, 0.55],
        ];
        let mut img = Rgb32f::new(w, h);
        let mut frame = vec![false; w * h];
        for y in 0..h {
            for x in 0..w {
                let (fx, fy) = (x as f32 / w as f32, y as f32 / h as f32);
                let i = y * w + x;
                if !(0.05..0.95).contains(&fx) || !(0.05..0.95).contains(&fy) {
                    continue;
                }
                frame[i] = true;
                let p = patches[((fx * 4.0) as usize).min(3) + 4 * usize::from(fy > 0.5)];
                let light = 0.25 + 1.2 * fx * fy;
                img.data[i] = p.map(|v| v * light);
            }
        }
        (img, frame)
    }

    /// CIE Lab (D65, white at 1) of linear Rec. 2020.
    fn lab(p: [f32; 3]) -> [f32; 3] {
        let m = lightcraft_color::REC2020.to_xyz();
        let (xyz, white) = (m.apply(p.map(f64::from)), m.apply([1.0; 3]));
        let f = |t: f64| if t > 0.008856 { t.cbrt() } else { 7.787 * t + 16.0 / 116.0 };
        let [fx, fy, fz] = [0, 1, 2].map(|c| f(xyz[c] / white[c]));
        [(116.0 * fy - 16.0) as f32, (500.0 * (fx - fy)) as f32, (200.0 * (fy - fz)) as f32]
    }

    #[test]
    fn a_film_round_trip_comes_back() {
        let (w, h) = (240, 160);
        let (scene, frame) = scene(w, h);
        let (gamma, mask, light) = ([0.62, 0.58, 0.55], [0.85, 0.48, 0.26], [1.0, 0.96, 0.9]);
        let mut negative = Rgb32f::new(w, h);
        for (o, e) in negative.data.iter_mut().zip(&scene.data) {
            *o = expose(*e, gamma, mask, light);
        }
        let a = analyse(&negative, NegativeKind::Color, None).unwrap();
        // the base found is the rebate's: the light through the mask
        for c in 0..3 {
            assert!((a.base[c] / (light[c] * mask[c]) as f64 - 1.0).abs() < 0.02, "base {:?}", a.base);
        }
        let s = DevelopSettings { negative: a.written(NegativeKind::Color), ..DevelopSettings::default() };
        let mut out = negative.clone();
        apply(&mut out, &s);
        // matched to the scene by one exposure and one balance (a gain per channel), as a print is
        let (mut num, mut den) = ([0f64; 3], [0f64; 3]);
        for i in (0..w * h).filter(|i| frame[*i]) {
            for c in 0..3 {
                num[c] += (scene.data[i][c] as f64).ln();
                den[c] += (out.data[i][c].max(1e-6) as f64).ln();
            }
        }
        let n = frame.iter().filter(|f| **f).count() as f64;
        let gain = [0, 1, 2].map(|c| ((num[c] - den[c]) / n).exp() as f32);
        let mut de = Vec::new();
        for i in (0..w * h).filter(|i| frame[*i]) {
            let (a, b) = (lab(scene.data[i]), lab([0, 1, 2].map(|c| out.data[i][c] * gain[c])));
            de.push(((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt());
        }
        de.sort_by(f32::total_cmp);
        let (median, p95) = (de[de.len() / 2], de[de.len() * 95 / 100]);
        eprintln!("negative round trip: dE76 median {median:.2}, 95th percentile {p95:.2}");
        assert!(median < 3.0 && p95 < 8.0, "median {median}, p95 {p95}");
    }

    #[test]
    fn a_roll_shares_its_clip_points_and_keeps_each_frames_exposure() {
        let (w, h) = (200, 140);
        let (scene, _) = scene(w, h);
        let (gamma, mask) = ([0.6, 0.6, 0.6], [0.85, 0.48, 0.26]);
        let frame = |scan: f32| {
            let mut img = Rgb32f::new(w, h);
            for (o, e) in img.data.iter_mut().zip(&scene.data) {
                *o = expose(e.map(|v| v * scan), gamma, mask, [1.0; 3]);
            }
            img
        };
        // the same scene, the second frame shot a stop darker
        let (a, b) = (frame(1.0), frame(0.5));
        let roll = analyse_roll(&[&a, &b], NegativeKind::Color);
        let (ra, rb) = (roll[0].unwrap(), roll[1].unwrap());
        assert_eq!((ra.low, ra.high, ra.range), (rb.low, rb.high, rb.range));
        let convert = |img: &Rgb32f, an: Analysis| {
            let s = DevelopSettings { negative: an.written(NegativeKind::Color), ..DevelopSettings::default() };
            let mut out = img.clone();
            apply(&mut out, &s);
            out
        };
        let (pa, pb) = (convert(&a, ra), convert(&b, rb));
        let mid = (h / 2 - 20) * w + w / 2;
        // the darker frame stays darker, by about a stop
        let ratio = luma(pa.data[mid]) / luma(pb.data[mid]);
        assert!((1.6..2.5).contains(&ratio), "ratio {ratio}");
        // each frame alone is brought to the same levels
        let (sa, sb) = (analyse(&a, NegativeKind::Color, None).unwrap(), analyse(&b, NegativeKind::Color, None).unwrap());
        let (oa, ob) = (convert(&a, sa), convert(&b, sb));
        let own = luma(oa.data[mid]) / luma(ob.data[mid]);
        assert!((0.8..1.25).contains(&own), "own {own}");
    }

    #[test]
    fn black_and_white_is_grey_and_a_slide_takes_only_the_light_out() {
        let p = Params::new(&neg(NegativeKind::Bw));
        let o = p.apply([0.3, 0.2, 0.1]);
        assert!(o[0] == o[1] && o[1] == o[2] && o[0] > 0.0);
        let slide = Negative { base: [0.9, 0.8, 0.6], ..neg(NegativeKind::Slide) };
        let o = Params::new(&slide).apply([0.45, 0.4, 0.3]);
        for v in o {
            assert!((v - 0.5).abs() < 1e-4, "{o:?}");
        }
    }

    #[test]
    fn denser_film_is_brighter_and_the_sliders_work_forwards() {
        let n = neg(NegativeKind::Color);
        let p = Params::new(&n);
        let (thin, dense) = (p.apply([0.6, 0.35, 0.2]), p.apply([0.1, 0.05, 0.025]));
        assert!(luma(dense) > luma(thin));
        let grey = [0.2, 0.12, 0.07];
        let base = luma(p.apply(grey));
        assert!(luma(Params::new(&Negative { white: 50.0, ..n }).apply(grey)) > base);
        assert!(luma(Params::new(&Negative { black: 80.0, ..n }).apply(grey)) < base);
        let red = Params::new(&Negative { cyan_red: 20.0, ..n }).apply(grey);
        let plain = p.apply(grey);
        assert!(red[0] / red[1] > plain[0] / plain[1]);
        // brightness kept by filtration
        assert!((luma(red) / luma(plain) - 1.0).abs() < 0.05);
    }

    #[test]
    fn hostile_numbers_neither_panic_nor_poison() {
        let bad = Negative {
            enabled: true,
            base: [f64::NAN, 0.0, -1.0],
            low: [f64::INFINITY; 3],
            high: [f64::NEG_INFINITY; 3],
            range: f64::NAN,
            contrast: 1e9,
            black: f64::NAN,
            white: -1e9,
            cyan_red: f64::INFINITY,
            ..Negative::default()
        };
        let p = Params::new(&bad);
        for px in [[0.0; 3], [1.0; 3], [f32::MAX; 3], [-1.0; 3]] {
            assert!(p.apply(px).iter().all(|v| v.is_finite() && *v >= 0.0));
        }
        let mut img = Rgb32f::new(3, 1);
        img.data = vec![[f32::NAN, 0.0, 1.0], [f32::INFINITY; 3], [0.5; 3]];
        apply(&mut img, &DevelopSettings { negative: bad, ..DevelopSettings::default() });
        assert!(img.data.iter().flatten().all(|v| v.is_finite()));
        assert!(analyse(&Rgb32f::new(0, 0), NegativeKind::Color, None).is_none());
        assert!(analyse(&Rgb32f::new(4, 4), NegativeKind::Color, None).is_none());
        assert!(base_at(&Rgb32f::new(0, 0), 0.5, 0.5).is_none());
        assert!(base_at(&img, f64::NAN, 0.5).is_none());
    }

    #[test]
    fn an_orange_negative_is_recognised_and_a_warm_positive_is_not() {
        let (scene, frame) = scene(120, 80);
        let mut negative = Rgb32f::new(120, 80);
        for (o, e) in negative.data.iter_mut().zip(&scene.data) {
            *o = expose(*e, [0.6; 3], [0.85, 0.48, 0.26], [1.0; 3]);
        }
        assert_eq!(looks_like(&negative), Some(NegativeKind::Color));
        // on a light table whose light clipped around the film strip (its rebate still between that and the frame)
        let mut lit = negative.clone();
        for (i, p) in lit.data.iter_mut().enumerate() {
            let (fx, fy) = ((i % 120) as f32 / 120.0, (i / 120) as f32 / 80.0);
            if !(0.025..0.975).contains(&fx) || !(0.025..0.975).contains(&fy) {
                *p = [1.0; 3];
            }
        }
        assert_eq!(looks_like(&lit), Some(NegativeKind::Color));
        let mut warm = scene.clone();
        for p in warm.data.iter_mut() {
            *p = [p[0] * 1.3, p[1], p[2] * 0.5];
        }
        assert_eq!(looks_like(&warm), None);
        // a lamp-lit room: warm from its shadows to its wall, as every indoor photo was taken for a negative before
        let mut room = scene.clone();
        for (p, inside) in room.data.iter_mut().zip(&frame) {
            let wall = if *inside { *p } else { [0.5, 0.45, 0.4] };
            *p = [wall[0], wall[1] * 0.72, wall[2] * 0.45];
        }
        assert_eq!(looks_like(&room), None);
    }

    #[test]
    fn off_or_with_its_eye_off_nothing_changes() {
        let mut img = Rgb32f::new(2, 1);
        img.data = vec![[0.3, 0.2, 0.1], [0.6, 0.5, 0.4]];
        let before = img.clone();
        apply(&mut img, &DevelopSettings::default());
        assert_eq!(img.data, before.data);
        let mut s = DevelopSettings { negative: neg(NegativeKind::Color), ..DevelopSettings::default() };
        s.set_section_enabled("negative", false);
        apply(&mut img, &s);
        assert_eq!(img.data, before.data);
    }
}
