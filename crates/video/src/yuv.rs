//! Decoded 4:2:0 and 4:2:2 pictures → linear Rec.2020 (the develop working space).
//!
//! The conversion follows the picture's own colour description (ITU-T H.273 code points from the stream's VUI or the
//! container's `colr` box): the matrix and range that turn Y'CbCr into R'G'B', the transfer curve that linearises it,
//! the primaries that map it into the working space. Chroma is upsampled by nearest neighbour; a picture larger than the
//! caller needs is reduced during the conversion by averaging whole blocks of luma, so a 4K frame wanted at 512 px never
//! exists as a 4K float image.

use lightcraft_color::log::{LogProfile, hold_gamut};
use lightcraft_color::{DISPLAY_P3, REC2020, RgbSpace, SRGB, WORKING, transfer};
use lightcraft_raster::{Rgb32f, par_rows};

use crate::{Error, Result};

/// Largest picture accepted (width × height).
const MAX_PIXELS: usize = 1 << 26;
/// Largest side accepted.
const MAX_SIDE: usize = 16384;

/// One plane of samples: 8-bit streams give bytes, deeper ones 16-bit words.
pub(crate) enum Plane {
    U8(Vec<u8>),
    U16(Vec<u16>),
}

impl Plane {
    fn len(&self) -> usize {
        match self {
            Plane::U8(v) => v.len(),
            Plane::U16(v) => v.len(),
        }
    }

    #[inline]
    fn at(&self, i: usize) -> u32 {
        match self {
            Plane::U8(v) => v.get(i).map_or(0, |s| u32::from(*s)),
            Plane::U16(v) => v.get(i).map_or(0, |s| u32::from(*s)),
        }
    }

    /// The sum of `n` samples from `start` (0 when they are not all there).
    #[inline]
    fn sum(&self, start: usize, n: usize) -> u64 {
        let end = start.saturating_add(n);
        match self {
            Plane::U8(v) => v.get(start..end).map_or(0, |s| s.iter().map(|x| u64::from(*x)).sum()),
            Plane::U16(v) => v.get(start..end).map_or(0, |s| s.iter().map(|x| u64::from(*x)).sum()),
        }
    }
}

/// How a clip's pictures come into the working space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reading {
    /// As the picture a screen shows: its own transfer curve undone, an HDR one brought into the SDR range by this shoulder.
    Shown(Shoulder),
    /// As the light of the scene (0.18: a grey card, highlights above 1): recorded with this log profile, whatever curve and primaries the file
    /// names (a camera's file has no code points for its log, and names BT.709 or BT.2020 in their place).
    Scene(LogProfile),
}

/// How the samples are to be read (H.273 code points; 2 = unspecified).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Color {
    pub full_range: bool,
    pub primaries: u16,
    pub transfer: u16,
    pub matrix: u16,
}

impl Color {
    pub const UNSPECIFIED: Color = Color { full_range: false, primaries: 2, transfer: 2, matrix: 2 };

    /// This description with the unspecified parts taken from `other` (the container's, when the stream says nothing).
    pub fn or(self, other: Color) -> Color {
        let pick = |a: u16, b: u16| if a == 2 || a == 0 { b } else { a };
        Color {
            full_range: self.full_range || (self.matrix == 2 && other.full_range),
            primaries: pick(self.primaries, other.primaries),
            transfer: pick(self.transfer, other.transfer),
            matrix: pick(self.matrix, other.matrix),
        }
    }
}

/// A decoded picture: planar 4:2:0 or 4:2:2 (chroma as tall as the luma), cropped, `pts` as the caller gave it.
pub(crate) struct Frame {
    pub width: usize,
    pub height: usize,
    pub chroma_width: usize,
    pub chroma_height: usize,
    pub bit_depth: u8,
    pub y: Plane,
    pub u: Plane,
    pub v: Plane,
    pub y_stride: usize,
    pub uv_stride: usize,
    pub pts: i64,
    pub color: Color,
}

impl Frame {
    /// Is the picture's geometry sound, so that no sample read below can fall outside a plane?
    pub fn check(&self) -> Result<()> {
        let (w, h) = (self.width, self.height);
        let bad = |what: &str| Err(Error::Malformed(format!("the decoder returned a picture with {what}")));
        if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || w.saturating_mul(h) > MAX_PIXELS {
            return bad("an impossible size");
        }
        if !(8..=12).contains(&self.bit_depth) {
            return bad("an unsupported bit depth");
        }
        if self.chroma_width < w.div_ceil(2) || self.chroma_height < h.div_ceil(2) {
            return bad("chroma planes too small");
        }
        let need = |stride: usize, rows: usize, cols: usize| rows.saturating_sub(1).saturating_mul(stride).saturating_add(cols);
        if self.y_stride < w || self.uv_stride < self.chroma_width {
            return bad("short strides");
        }
        if self.y.len() < need(self.y_stride, h, w)
            || self.u.len() < need(self.uv_stride, self.chroma_height, self.chroma_width)
            || self.v.len() < need(self.uv_stride, self.chroma_height, self.chroma_width)
        {
            return bad("short planes");
        }
        Ok(())
    }

    /// Mean luma from black 0 to white 1, read with the picture's range (every 4th sample each way: a black-frame
    /// test, not a measurement).
    pub fn mean_luma(&self) -> f32 {
        let (mut sum, mut n) = (0u64, 0u64);
        for y in (0..self.height).step_by(4) {
            for x in (0..self.width).step_by(4) {
                sum += u64::from(self.y.at(y * self.y_stride + x));
                n += 1;
            }
        }
        if n == 0 {
            return 0.0;
        }
        let mean = sum as f32 / n as f32;
        let scale = (1u32 << self.bit_depth.saturating_sub(8)) as f32;
        let (off, rng) = if self.color.full_range { (0.0, ((1u32 << self.bit_depth) - 1) as f32) } else { (16.0 * scale, 219.0 * scale) };
        ((mean - off) / rng).clamp(0.0, 1.0)
    }
}

/// Kr, Kb of a matrix code point; unspecified follows the usual size rule (HD is BT.709).
fn coefficients(matrix: u16, height: usize) -> (f32, f32) {
    match matrix {
        1 => (0.2126, 0.0722),
        9 | 10 => (0.2627, 0.0593),
        4 => (0.30, 0.11),
        5 | 6 => (0.299, 0.114),
        7 => (0.212, 0.087),
        _ if height >= 720 => (0.2126, 0.0722),
        _ => (0.299, 0.114),
    }
}

fn primaries(code: u16) -> &'static RgbSpace {
    match code {
        9 => &REC2020,
        12 => &DISPLAY_P3,
        _ => &SRGB,
    }
}

/// The soft shoulder that brings an HDR highlight into the SDR range a poster is shown in: linear up to 0.8, then
/// approaching 1.
fn knee(x: f32) -> f32 {
    if x <= 0.8 { x } else { 0.8 + 0.2 * (1.0 - (-(x - 0.8) / 0.4).exp()) }
}

/// The brightest light [`roll_off`] tells apart, as a multiple of SDR white: 1000 nits over HLG's and PQ's reference white
/// (203 nits), about what a full HLG signal is.
const BRIGHTEST: f32 = 1000.0 / 203.0;

/// The longer shoulder of a clip written again for an SDR screen ([`Shoulder::Long`]): linear up to 0.6, so shadows, mid-tones and faces
/// are as they were, then the highlights spread over what is left (`c * u / (1 + c * u)` of how far they are over it, with the `c` that
/// starts it without a bend), reaching 1 at [`BRIGHTEST`]. SDR white comes out at 0.81 (232 of 255 in sRGB), twice that at 0.94
/// (248), three times at 0.97 (252): a bright sky keeps its clouds, where [`knee`] leaves nothing above 2.
fn roll_off(x: f32) -> f32 {
    const FROM: f32 = 0.6;
    const MOST: f32 = BRIGHTEST / FROM - 1.0;
    const C: f32 = FROM / (1.0 - FROM) - 1.0 / MOST;
    let part = |over: f32| C * over / (1.0 + C * over);
    if x <= FROM {
        x
    } else if x < BRIGHTEST {
        FROM + (1.0 - FROM) * part(x / FROM - 1.0) / part(MOST)
    } else {
        1.0
    }
}

/// How the highlights of an HDR picture come into the SDR range (an SDR one has none, and is the same either way).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shoulder {
    /// A poster's ([`knee`]): as bright as can be, highlights well above SDR white are white.
    Short,
    /// A clip's written again ([`roll_off`]): its highlights keep their detail.
    Long,
}

/// R'G'B' signal 0..1 → linear light, 1.0 = SDR white. SDR curves are read as sRGB (what a phone's own gallery does);
/// PQ and HLG get a plain mapping to SDR white with a soft shoulder.
fn linear(transfer_code: u16, shoulder: Shoulder, v: f32) -> f32 {
    let bring = |x: f64| match shoulder {
        Shoulder::Short => knee(x as f32),
        Shoulder::Long => roll_off(x as f32),
    };
    match transfer_code {
        16 => bring(transfer::pq_decode(f64::from(v)) * 10000.0 / 203.0),
        // HLG: scene light normalised so that the 75 % signal (reference white) is 1.0
        18 => bring(transfer::hlg_decode(f64::from(v)) / transfer::hlg_decode(0.75)),
        8 => v,
        _ => transfer::srgb_to_linear(v),
    }
}

/// Steps of a curve table: the curves are smooth, so interpolating between 4096 of them is exact to about 1e-7.
const CURVE_STEPS: usize = 4096;

/// [`linear`] for a curve over 0..=1 as `CURVE_STEPS + 1` values, made once per curve: a `powf` for each of the three
/// channels of every pixel was most of a poster's cost.
fn curve_table(transfer_code: u16, shoulder: Shoulder) -> &'static [f32] {
    use std::sync::OnceLock;
    static TABLES: [OnceLock<Vec<f32>>; 6] = [const { OnceLock::new() }; 6];
    let slot = match (transfer_code, shoulder) {
        (16, Shoulder::Short) => 0,
        (18, Shoulder::Short) => 1,
        (8, _) => 2,
        (16, Shoulder::Long) => 4,
        (18, Shoulder::Long) => 5,
        _ => 3,
    };
    let Some(table) = TABLES.get(slot) else { return &[] };
    table.get_or_init(|| (0..=CURVE_STEPS).map(|i| linear(transfer_code, shoulder, i as f32 / CURVE_STEPS as f32)).collect())
}

/// `profile`'s curve over the code values 0..=1 as `CURVE_STEPS + 1` values.
fn log_table(profile: LogProfile) -> Vec<f32> {
    (0..=CURVE_STEPS).map(|i| profile.decode(i as f64 / CURVE_STEPS as f64) as f32).collect()
}

/// The scene of a picture whose samples are the signal as recorded (R'G'B', 0 to 1 in its own range; a frontend's decoder gives a log
/// clip's so, [`crate::HostAsk::signal`]), read with `profile`.
pub(crate) fn scene_from_signal(mut picture: Rgb32f, profile: LogProfile, full_range: bool) -> Rgb32f {
    let m = profile.to_working().to_f32();
    let table = log_table(profile);
    let width = picture.width;
    par_rows(&mut picture.data, width, |_, row| {
        for px in row {
            let c = px.map(|v| lookup(&table, LogProfile::signal_to_code(f64::from(v), full_range) as f32));
            *px = hold_gamut(m.map(|r| r[0] * c[0] + r[1] * c[1] + r[2] * c[2]));
        }
    });
    picture
}

/// `table` (from [`curve_table`]) at `v` in 0..=1, interpolated.
#[inline]
fn lookup(table: &[f32], v: f32) -> f32 {
    let x = v.clamp(0.0, 1.0) * CURVE_STEPS as f32;
    let i = (x as usize).min(CURVE_STEPS - 1);
    match (table.get(i), table.get(i + 1)) {
        (Some(a), Some(b)) => a + (b - a) * (x - i as f32),
        _ => v,
    }
}

/// `f` as linear Rec.2020 in display orientation, reduced by the largest whole factor that leaves its larger side at
/// least `2 * max_edge` (the whole picture when it is smaller): the caller finishes with a proper resize.
pub(crate) fn to_working(f: &Frame, max_edge: usize, rotation: u8, reading: Reading) -> Result<Rgb32f> {
    let long = f.width.max(f.height);
    to_working_by(f, (long / max_edge.max(1).saturating_mul(2)).max(1), rotation, reading)
}

/// [`to_working`] reduced by the smallest whole factor that brings the larger side to at most `2 * max_edge` (never
/// smaller than `max_edge`, unless the picture is): fewer pixels to convert, and to resize after, for a picture only a
/// thumbnail is made of.
pub(crate) fn to_working_within(f: &Frame, max_edge: usize, rotation: u8, reading: Reading) -> Result<Rgb32f> {
    let long = f.width.max(f.height);
    to_working_by(f, long.div_ceil(max_edge.max(1).saturating_mul(2)).max(1), rotation, reading)
}

/// Where [`smooth_chroma`] looks round a sample, in chroma samples: near ones for the noise of a flat place, far ones for a slow gradient's
/// steps.
const CHROMA_TAPS: [(isize, isize); 12] = [(-3, -3), (0, -3), (3, -3), (-3, 0), (3, 0), (-3, 3), (0, 3), (3, 3), (-8, 0), (8, 0), (0, -8), (0, 8)];

/// The colour (Cb, Cr) at a chroma sample, averaged with those round it that differ by no more than one step of its codes in either: what
/// the codes' rounding did is taken back, and an edge or a real change of colour, which is further away, is left as it is.
fn smooth_chroma(f: &Frame, cx: usize, cy: usize) -> (f32, f32) {
    let (w, h) = (f.chroma_width, f.chroma_height);
    let at = |x: usize, y: usize| (f.u.at(y * f.uv_stride + x), f.v.at(y * f.uv_stride + x));
    let (u, v) = at(cx, cy);
    let (mut su, mut sv, mut n) = (u, v, 1u32);
    for (dx, dy) in CHROMA_TAPS {
        let (Some(x), Some(y)) = (cx.checked_add_signed(dx), cy.checked_add_signed(dy)) else { continue };
        if x >= w || y >= h {
            continue;
        }
        let (a, b) = at(x, y);
        if a.abs_diff(u) <= 1 && b.abs_diff(v) <= 1 {
            (su, sv, n) = (su + a, sv + b, n + 1);
        }
    }
    (su as f32 / n as f32, sv as f32 / n as f32)
}

/// `f` as linear Rec.2020 in display orientation, each output pixel the mean of a `factor` × `factor` block of luma.
fn to_working_by(f: &Frame, factor: usize, rotation: u8, reading: Reading) -> Result<Rgb32f> {
    f.check()?;
    let factor = factor.max(1);
    let (ow, oh) = ((f.width / factor).max(1), (f.height / factor).max(1));
    let (kr, kb) = coefficients(f.color.matrix, f.height);
    let kg = 1.0 - kr - kb;
    let (cr_r, cb_b) = (2.0 * (1.0 - kr), 2.0 * (1.0 - kb));
    let (cr_g, cb_g) = (cr_r * kr / kg, cb_b * kb / kg);
    let (m, own) = match reading {
        Reading::Shown(_) => (primaries(f.color.primaries).to_space(&WORKING).to_f32(), Vec::new()),
        Reading::Scene(profile) => (profile.to_working().to_f32(), log_table(profile)),
    };
    let scale = (1u32 << (f.bit_depth - 8)) as f32;
    let (y_off, y_rng, c_mid, c_rng) = if f.color.full_range {
        (0.0, ((1u32 << f.bit_depth) - 1) as f32, 128.0 * scale, ((1u32 << f.bit_depth) - 1) as f32)
    } else {
        (16.0 * scale, 219.0 * scale, 128.0 * scale, 224.0 * scale)
    };
    let curve = match reading {
        Reading::Shown(shoulder) => curve_table(f.color.transfer, shoulder),
        Reading::Scene(_) => own.as_slice(),
    };
    let scene = matches!(reading, Reading::Scene(_));
    let (floor, ceiling) = if scene { (-0.08, 1.1) } else { (-0.07, 1.09) };
    // (a log clip's colour lies within a few dozen codes of grey and is spread far apart again here: one 8-bit step of it shows as blocks in a sky)
    let smooth = scene && f.bit_depth == 8;
    // (a log curve is over the whole container: a video-range picture's signal runs past its 0 and 1 there, where a camera keeps highlights)
    let code = |v: f32| if scene && !f.color.full_range { (v * 876.0 + 64.0) / 1023.0 } else { v };
    // (4:2:2 has a chroma row for every row of luma, 4:2:0 one for every two)
    let rows_per_chroma = if f.chroma_height >= f.height { 1 } else { 2 };
    let mut out = Rgb32f::new(ow, oh);
    par_rows(&mut out.data, ow, |oy, row| {
        for (ox, px) in row.iter_mut().enumerate() {
            // the block of luma this output pixel covers
            let (x0, y0) = (ox * factor, oy * factor);
            let (x1, y1) = ((x0 + factor).min(f.width), (y0 + factor).min(f.height));
            let mut sum = 0u64;
            for sy in y0..y1 {
                sum += f.y.sum(sy * f.y_stride + x0, x1 - x0);
            }
            let n = ((y1 - y0) * (x1 - x0)) as u64;
            let luma = if n == 0 { 0.0 } else { sum as f32 / n as f32 };
            let (cx, cy) = (((x0 + x1) / 2) / 2, ((y0 + y1) / 2) / rows_per_chroma);
            let ci = cy * f.uv_stride + cx;
            let (cb, cr) = if smooth { smooth_chroma(f, cx, cy) } else { (f.u.at(ci) as f32, f.v.at(ci) as f32) };
            let yn = ((luma - y_off) / y_rng).clamp(floor, ceiling);
            let (pb, pr) = ((cb - c_mid) / c_rng, (cr - c_mid) / c_rng);
            // (the curve's ends hold what is past them)
            let lin = [yn + cr_r * pr, yn - cb_g * pb - cr_g * pr, yn + cb_b * pb].map(|v| lookup(curve, code(v)));
            let out = [
                m[0][0] * lin[0] + m[0][1] * lin[1] + m[0][2] * lin[2],
                m[1][0] * lin[0] + m[1][1] * lin[1] + m[1][2] * lin[2],
                m[2][0] * lin[0] + m[2][1] * lin[1] + m[2][2] * lin[2],
            ];
            *px = if scene { hold_gamut(out) } else { out };
        }
    });
    for _ in 0..(rotation % 4) {
        out = out.rotate_cw();
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests;
