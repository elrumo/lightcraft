//! Auto: the Light and Vibrance values a photo needs, worked out from what it looks like
//! (`docs/auto.md`).
//!
//! A small copy is rendered with those sliders at 0 and read as lightness (CIE L*), then each slider is
//! chosen for something the picture shows and checked on another small render: Exposure for the faces, else
//! the whole frame; Highlights for tones about to blow out that still hold detail; Shadows for dark areas
//! that hold detail; Contrast for a flat or a harsh spread; Whites and Blacks for the ends of the range;
//! Vibrance for how colourful it already is. A tone that needs nothing leaves its slider at 0. Corrections go
//! part of the way, so a night stays dark and fog stays soft.

use std::cell::OnceCell;

use lightcraft_color::perceptual::{lab_to_lch, oklab_from_2020};
use lightcraft_color::transfer::decode_srgb8;
use lightcraft_color::{REC2020, SRGB};
use lightcraft_develop::{DevelopSettings, Light};
use lightcraft_geom::Point;
use lightcraft_raster::Rgb32f;
use lightcraft_raster::resample::{Filter, fit};

use crate::auto::AutoTone;
use crate::{RenderRequest, SourceInfo};

/// Long edge (px) of the renders that are measured: each takes a few milliseconds.
const EDGE: usize = 256;
/// Faces read at most (the largest are the subject).
const MAX_FACES: usize = 32;

/// A face as a detector gives it: `[x0, y0, x1, y1]`, 0..1 of the uncropped upright photo, y down.
pub type FaceBox = [f64; 4];

/// Exposures the photo is measured at; what lies between two of them is interpolated.
const EV_STEPS: [f64; 8] = [-1.5, -0.7, 0.0, 0.4, 0.8, 1.3, 2.0, 3.0];
/// Exposure 0 among them.
const UNEXPOSED: usize = 2;

/// A face darker than this (L*) is in the dark.
const DARK_FACE: f64 = 47.0;

/// 0 at `lo`, 1 at `hi` (which may be the smaller one), smooth in between.
fn ramp(lo: f64, hi: f64, v: f64) -> f64 {
    let t = ((v - lo) / (hi - lo)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// One small render, read as lightness.
struct Reading {
    /// L* of each pixel, 0..100.
    l: Vec<f32>,
    /// The largest 8-bit channel of each pixel.
    top: Vec<u8>,
    sorted: Vec<f32>,
}

impl Reading {
    /// The lightness `q` (0..1) of the pixels lie below.
    fn at(&self, q: f64) -> f64 {
        let last = self.sorted.len().saturating_sub(1);
        self.sorted.get((q * last as f64).round() as usize).map_or(0.0, |v| f64::from(*v))
    }

    fn share(&self, keep: impl Fn(f32, u8) -> bool) -> f64 {
        let n = self.l.iter().zip(&self.top).filter(|(l, t)| keep(**l, **t)).count();
        n as f64 / self.l.len().max(1) as f64
    }

    /// Share of the frame that is white or about to be.
    fn near_white(&self) -> f64 {
        self.share(|l, top| top >= 250 && l > 80.0)
    }

    /// Share of the frame that is black or about to be.
    fn near_black(&self) -> f64 {
        self.share(|l, _| l < 3.0)
    }
}

/// A photo ready to be rendered small, with everything but its tone left out.
struct Meter {
    src: Rgb32f,
    info: SourceInfo,
    base: DevelopSettings,
    /// Each main face as output pixels `x0, y0, x1, y1`, and its share of the frame.
    faces: Vec<([usize; 4], f64)>,
    size: (usize, usize),
    colour: Colour,
    /// Readings with only Exposure set, one per step of [`EV_STEPS`], made when first asked for.
    steps: [OnceCell<Reading>; EV_STEPS.len()],
}

/// How colourful the photo is, of its unedited render.
#[derive(Clone, Copy, Default)]
struct Colour {
    /// Mean OkLab chroma of the tones between black and white.
    mean: f64,
    /// The chroma 95 % of them stay below.
    high: f64,
    /// Share of them with the hue and chroma of skin.
    skin: f64,
}

/// The settings the photo is measured with: its white balance, profile, colour matrices, treatment, crop and
/// orientation. The tone sliders are what Auto sets, and a look on top (curves, grading, effects, masks) stays
/// a look, so neither is measured.
fn measured_settings(s: &DevelopSettings) -> DevelopSettings {
    let e = s.effective();
    let mut m = crate::before_settings(&e);
    m.wb = e.wb;
    m.profile = e.profile.clone();
    m.treatment = e.treatment;
    m.bw_mix = e.bw_mix;
    m.channel_mixer = e.channel_mixer;
    m.calibration = e.calibration;
    m.disabled_sections = e.disabled_sections.clone();
    // (the picture is far too small to show noise or sharpening)
    m.detail.sharpen_amount = 0.0;
    m.detail.nr_luminance = 0.0;
    m.detail.nr_color = 0.0;
    m
}

/// A small copy of `src`, and whether it still has the photo's shape. Pixels that aren't finite (a damaged
/// decode) get no weight; where only such pixels lie the copy has a hole, so its valid pixels are packed into
/// full rows instead, which keeps their tones but not the picture. `None` when no pixel is valid.
fn small_copy(src: &Rgb32f) -> Option<(Rgb32f, bool)> {
    if src.data.is_empty() {
        return None;
    }
    let img = fit(src, EDGE, EDGE, Filter::Box);
    if img.data.iter().flatten().all(|v| v.is_finite()) {
        return Some((img, true));
    }
    let weighted = src.map(|[r, g, b]| if r.is_finite() && g.is_finite() && b.is_finite() { [r, g, b, 1.0] } else { [0.0; 4] });
    let cells = fit(&weighted, EDGE, EDGE, Filter::Box);
    let mut data: Vec<[f32; 3]> = cells.data.iter().filter(|c| c[3] > 1e-6).map(|&[r, g, b, w]| [r / w, g / w, b / w]).collect();
    if data.is_empty() {
        return None;
    }
    let whole = data.len() == cells.data.len();
    let width = if whole { cells.width } else { cells.width.min(data.len()) };
    let height = data.len() / width.max(1);
    data.truncate(width * height);
    Some((Rgb32f { width, height, data }, whole))
}

impl Meter {
    /// `src` is the photo's positive ([`crate::negative::positive`]). `None` when it has no valid pixel.
    fn new(src: &Rgb32f, info: &SourceInfo, s: &DevelopSettings, faces: &[FaceBox]) -> Option<Meter> {
        let (small, whole) = small_copy(src)?;
        let mut base = measured_settings(s);
        if !whole {
            base.crop = Default::default();
            base.orientation = Default::default();
        }
        let info = SourceInfo { native_long: None, native_size: None, ..info.clone() };
        let mut m = Meter { src: small, info, base, faces: Vec::new(), size: (0, 0), colour: Colour::default(), steps: Default::default() };
        let image = m.render(&Light::default());
        m.size = (image.width, image.height);
        m.colour = colour_of(&image.data);
        if whole {
            m.faces = m.main_faces(faces);
        }
        Some(m)
    }

    fn render(&self, light: &Light) -> lightcraft_raster::Rgba8 {
        let mut s = self.base.clone();
        s.light = *light;
        crate::render(&self.src, &self.info, &s, &RenderRequest::fit(EDGE, EDGE)).image
    }

    fn read(&self, light: &Light) -> Reading {
        let image = self.render(light);
        let y = SRGB.to_xyz().0[1];
        let l: Vec<f32> = image
            .data
            .iter()
            .map(|p| {
                let y: f64 = (0..3).map(|i| y[i] * f64::from(decode_srgb8(p[i]))).sum();
                (116.0 * lab_f(y) - 16.0) as f32
            })
            .collect();
        let top = image.data.iter().map(|p| p[0].max(p[1]).max(p[2])).collect();
        let mut sorted = l.clone();
        sorted.sort_unstable_by(f32::total_cmp);
        Reading { l, top, sorted }
    }

    /// The faces the crop shows, without the ones much smaller than the largest (people in the background).
    fn main_faces(&self, faces: &[FaceBox]) -> Vec<([usize; 4], f64)> {
        let (w, h) = self.size;
        let map = crate::frame_for(&self.src, &self.info, &self.base, true).norm_to_out(w, h);
        let mut out: Vec<([usize; 4], f64)> = faces
            .iter()
            .filter(|f| f.iter().all(|v| v.is_finite() && (-1.0..=2.0).contains(v)))
            .take(4 * MAX_FACES)
            .filter_map(|&[x0, y0, x1, y1]| {
                // (the middle of the box: its corners are hair and background)
                let (cx, cy, rx, ry) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0, (x1 - x0).abs() * 0.32, (y1 - y0).abs() * 0.32);
                let corners =
                    [(cx - rx, cy - ry), (cx + rx, cy - ry), (cx - rx, cy + ry), (cx + rx, cy + ry)].map(|(x, y)| map.apply(Point::new(x, y)));
                let span = |v: [f64; 4], max: usize| {
                    let lo = v.iter().copied().fold(f64::INFINITY, f64::min).clamp(0.0, max as f64);
                    let hi = v.iter().copied().fold(f64::NEG_INFINITY, f64::max).clamp(0.0, max as f64);
                    (lo.floor() as usize, hi.ceil() as usize)
                };
                let (px0, px1) = span(corners.map(|p| p.x), w);
                let (py0, py1) = span(corners.map(|p| p.y), h);
                let area = px1.saturating_sub(px0) * py1.saturating_sub(py0);
                (area >= 4).then(|| ([px0, py0, px1, py1], area as f64 / (w * h).max(1) as f64))
            })
            .collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        let largest = out.first().map_or(0.0, |f| f.1);
        out.retain(|f| f.1 >= 0.25 * largest);
        out.truncate(MAX_FACES);
        out
    }

    /// How much the faces are what the photo is about, 0..1: ones in the distance count less than the scene they are in.
    fn subject(&self) -> f64 {
        ramp(0.0004, 0.004, self.faces.first().map_or(0.0, |f| f.1))
    }

    /// The faces' lightness: the median of each, averaged by size.
    fn face_lightness(&self, r: &Reading) -> Option<f64> {
        let (mut sum, mut weight) = (0.0, 0.0);
        for &([x0, y0, x1, y1], area) in &self.faces {
            let mut l: Vec<f32> = (y0..y1).filter_map(|y| r.l.get(y * self.size.0 + x0..y * self.size.0 + x1)).flatten().copied().collect();
            if l.is_empty() {
                continue;
            }
            let mid = l.len() / 2;
            let (_, median, _) = l.select_nth_unstable_by(mid, f32::total_cmp);
            sum += f64::from(*median) * area;
            weight += area;
        }
        (weight > 0.0).then_some(sum / weight)
    }

    /// The frame's mean lightness, the middle counting more than the edges.
    fn frame_lightness(&self, r: &Reading) -> f64 {
        let (w, h) = self.size;
        let (mut sum, mut weight) = (0.0, 0.0);
        for (i, l) in r.l.iter().enumerate() {
            let (x, y) = ((i % w.max(1)) as f64 / w.max(1) as f64 - 0.5, (i / w.max(1)) as f64 / h.max(1) as f64 - 0.5);
            let k = 1.0 - 1.3 * (x * x + y * y);
            sum += f64::from(*l) * k;
            weight += k;
        }
        if weight > 0.0 { sum / weight } else { 0.0 }
    }

    /// The reading at step `i` of [`EV_STEPS`].
    fn step(&self, i: usize) -> Option<(f64, &Reading)> {
        let ev = *EV_STEPS.get(i)?;
        Some((ev, self.steps.get(i)?.get_or_init(|| self.read(&Light { exposure: ev, ..Light::default() }))))
    }

    /// The Exposure at which `of` a render, which rises with it, reaches `target`: searched upwards from 0 when it is not
    /// reached there, downwards when it is passed. The last step when nothing gets there.
    fn exposure_for(&self, target: f64, of: impl Fn(&Reading) -> f64) -> f64 {
        let Some((mut ev, r)) = self.step(UNEXPOSED) else { return 0.0 };
        let mut value = of(r);
        let up = value < target;
        let mut i = UNEXPOSED;
        loop {
            let next = if up { Some(i + 1) } else { i.checked_sub(1) };
            let Some((next_ev, r)) = next.and_then(|n| self.step(n)) else { return ev };
            let next_value = of(r);
            if (next_value >= target) == up {
                let part = if next_value == value { 0.0 } else { ((target - value) / (next_value - value)).clamp(0.0, 1.0) };
                return ev + (next_ev - ev) * part;
            }
            (ev, value, i) = (next_ev, next_value, if up { i + 1 } else { i - 1 });
        }
    }
}

/// CIE 1976 L* helper.
fn lab_f(t: f64) -> f64 {
    let e: f64 = 6.0 / 29.0;
    if t > e.powi(3) { t.cbrt() } else { t / (3.0 * e * e) + 4.0 / 29.0 }
}

fn colour_of(pixels: &[[u8; 4]]) -> Colour {
    let to_2020 = SRGB.to_space(&REC2020);
    let mut chroma: Vec<f32> = Vec::with_capacity(pixels.len());
    let mut skin = 0usize;
    for p in pixels {
        let lin = to_2020.apply_f32([p[0], p[1], p[2]].map(decode_srgb8));
        let [l, c, hue] = lab_to_lch(oklab_from_2020(lin.map(|v| v.max(0.0))));
        // (near black and near white hold too little colour to say anything)
        if !(0.25..=0.97).contains(&l) {
            continue;
        }
        chroma.push(c);
        if (0.03..0.16).contains(&c) && (20.0..80.0).contains(&hue.to_degrees()) {
            skin += 1;
        }
    }
    if chroma.is_empty() {
        return Colour::default();
    }
    chroma.sort_unstable_by(f32::total_cmp);
    let n = chroma.len();
    Colour {
        mean: chroma.iter().map(|c| f64::from(*c)).sum::<f64>() / n as f64,
        high: chroma.get(n * 95 / 100).map_or(0.0, |c| f64::from(*c)),
        skin: skin as f64 / n as f64,
    }
}

/// Exposure: the frame's own need, then the faces' when there are some.
fn exposure(m: &Meter, plain: &Reading) -> f64 {
    let frame = frame_exposure(m, plain);
    let Some(face) = m.face_lightness(plain) else { return frame };
    let lightness = |r: &Reading| m.face_lightness(r).unwrap_or(50.0);
    let wanted = if face < DARK_FACE {
        // a face in the dark: most of the way to a normal one, the background may go brighter than it would alone
        let up = m.exposure_for(face + 0.7 * (52.0 - face), lightness);
        up.min(white_room(m, plain) + 0.9).max(frame)
    } else if face > 76.0 {
        m.exposure_for(face - 0.7 * (face - 71.0), lightness).min(frame)
    } else if frame > 0.0 {
        // a face that is lit well stays that way, whatever is behind it
        (0.6 * frame).min(m.exposure_for(face.max(69.0), lightness))
    } else {
        frame.max(m.exposure_for(face.min(52.0), lightness))
    };
    frame + (wanted - frame) * m.subject()
}

/// How much Exposure the brightest tones take before they are white.
fn white_room(m: &Meter, plain: &Reading) -> f64 {
    if plain.at(0.99) >= 94.0 { 0.0 } else { m.exposure_for(94.0, |r| r.at(0.99)) }
}

fn frame_exposure(m: &Meter, plain: &Reading) -> f64 {
    let mean = m.frame_lightness(plain);
    if mean < 46.0 {
        let up = m.exposure_for(mean + 0.65 * (50.0 - mean), |r| m.frame_lightness(r));
        let up = up.min(white_room(m, plain) + 0.35);
        // (a photo this dark was mostly taken in the dark: it gets lighter, not turned into day)
        if up > 0.8 { 0.8 + 0.55 * (up - 0.8) } else { up }
    } else if mean > 64.0 && plain.near_white() > 0.01 {
        m.exposure_for(mean - 0.5 * (mean - 62.0), |r| m.frame_lightness(r))
    } else {
        0.0
    }
}

/// Mean step between neighbours among the pixels `inside`: how much picture an area holds.
fn detail(m: &Meter, r: &Reading, inside: &[bool]) -> f64 {
    let w = m.size.0;
    let (mut sum, mut n) = (0.0, 0usize);
    for (i, _) in inside.iter().enumerate().filter(|(_, on)| **on) {
        let beside = if (i + 1) % w.max(1) == 0 { None } else { Some(i + 1) };
        for j in [beside, Some(i + w)].into_iter().flatten() {
            if let (Some(a), Some(b), Some(true)) = (r.l.get(i), r.l.get(j), inside.get(j)) {
                sum += f64::from((a - b).abs());
                n += 1;
            }
        }
    }
    if n == 0 { 0.0 } else { sum / n as f64 }
}

/// Highlights: as much as nearly blown out tones need, if pulling them down shows something.
fn highlights(m: &Meter, light: &Light) -> f64 {
    let r = m.read(light);
    let near = r.share(|l, top| l > 93.0 || (top >= 250 && l > 70.0));
    let want = 75.0 * ramp(0.0, 0.16, near).sqrt() * ramp(0.002, 0.012, near);
    if want < 1.0 {
        return 0.0;
    }
    let inside: Vec<bool> = r.l.iter().zip(&r.top).map(|(l, t)| *l > 93.0 || (*t >= 250 && *l > 70.0)).collect();
    let pulled = m.read(&Light { highlights: -80.0, ..*light });
    let found = detail(m, &pulled, &inside);
    -want * (0.2 + 0.8 * ramp(0.25, 1.2, found))
}

/// Shadows: as much as the dark areas need, if lifting them shows something, or a face still in the dark needs. A lit subject
/// on black keeps its black.
fn shadows(m: &Meter, light: &Light) -> f64 {
    let r = m.read(light);
    let for_face = m.face_lightness(&r).map_or(0.0, |face| 45.0 * ramp(46.0, 26.0, face) * m.subject());
    for_face.max(shadows_of_frame(m, light, &r))
}

fn shadows_of_frame(m: &Meter, light: &Light, r: &Reading) -> f64 {
    let dark = r.share(|l, _| l < 24.0);
    let want = 48.0 * ramp(0.0, 0.45, dark).sqrt() * ramp(0.01, 0.06, dark);
    if want < 1.0 {
        return 0.0;
    }
    let inside: Vec<bool> = r.l.iter().map(|l| *l < 24.0).collect();
    let lifted = m.read(&Light { shadows: 70.0, ..*light });
    let found = ramp(0.5, 2.0, detail(m, &lifted, &inside));
    // a mostly black frame is meant to be dark
    let black = r.share(|l, _| l < 6.0);
    want * found * (1.0 - 0.75 * ramp(0.3, 0.7, black))
}

/// Contrast: towards an ordinary spread between the dark and the light tones.
fn contrast(m: &Meter, light: &Light) -> f64 {
    let r = m.read(light);
    let spread = r.at(0.9) - r.at(0.1);
    if spread < 64.0 { (0.7 * (64.0 - spread)).min(24.0) } else { -(0.6 * (spread - 82.0)).clamp(0.0, 12.0) }
}

/// Whites and Blacks: the ends of the range most of the way to white and black.
fn ends(m: &Meter, light: &Light) -> (f64, f64) {
    let r = m.read(light);
    let (hi, lo) = (r.at(0.995), r.at(0.005));
    let step = |goal: f64, from: f64, set: &dyn Fn(f64) -> Light, of: &dyn Fn(&Reading) -> f64, max: f64| {
        let moved = (of(&m.read(&set(max))) - from).abs();
        if moved < 0.5 { 0.0 } else { max * ((goal - from).abs() / moved).min(1.0) }
    };
    // (part of the way only: a scene without a white or a black, like fog, is not to be given a hard one)
    let whites = if hi < 93.0 { step(hi + 0.6 * (95.0 - hi), hi, &|v| Light { whites: v, ..*light }, &|r| r.at(0.995), 35.0) } else { 0.0 };
    let blacks = if lo > 5.0 { step(lo - 0.6 * (lo - 3.0), lo, &|v| Light { blacks: v, ..*light }, &|r| r.at(0.005), -40.0) } else { 0.0 };
    (whites, blacks)
}

/// Vibrance: less the more colourful the photo is, less on skin, none on a photo without colour.
fn vibrance(m: &Meter) -> f64 {
    let c = m.colour;
    let grey = ramp(0.012, 0.035, c.high);
    let skin = if m.faces.is_empty() { 0.35 * ramp(0.2, 0.6, c.skin) } else { 0.5 };
    26.0 * (1.0 - ramp(0.03, 0.13, c.mean)) * grey * (1.0 - skin)
}

/// Auto's Light and Vibrance for `src`, the photo's positive ([`crate::negative::positive`]), under the white
/// balance, profile and crop of `s`; the values these sliders have now don't matter. `faces` are the ones a
/// detector found, or empty. A source without a valid pixel gets zeros.
pub fn measured_tone(src: &Rgb32f, info: &SourceInfo, s: &DevelopSettings, faces: &[FaceBox]) -> AutoTone {
    let Some(m) = Meter::new(src, info, s, faces) else { return AutoTone::default() };
    let Some((_, plain)) = m.step(UNEXPOSED) else { return AutoTone::default() };
    let mut light = Light { exposure: exposure(&m, plain).clamp(-2.0, 3.0), ..Light::default() };
    light.highlights = highlights(&m, &light);
    light.shadows = shadows(&m, &light);
    // (a face in the dark that Exposure and Shadows brought out)
    let lifted = m.face_lightness(plain).filter(|face| *face < DARK_FACE).and_then(|_| m.face_lightness(&m.read(&light)));
    light.contrast = contrast(&m, &light);
    (light.whites, light.blacks) = ends(&m, &light);
    let after = m.read(&light);
    // whatever was chosen, nothing much more than before may end up white or black
    if after.near_white() > plain.near_white().max(0.004) * 1.6 {
        light.whites = light.whites.min(0.0);
        light.contrast *= 0.5;
    }
    if after.near_black() > plain.near_black() + 0.03 {
        light.blacks = light.blacks.max(0.0);
        light.contrast *= 0.5;
    }
    // nor a face that was brought out of the dark be pushed back into it
    if let (Some(lifted), Some(is)) = (lifted, m.face_lightness(&after)) {
        // (Contrast and Blacks as far as they darken it by 2 L*)
        let keep = 1.0 - (1.0 - 2.0 / (lifted - is).max(2.0)) * m.subject();
        light.blacks *= keep;
        light.contrast *= if light.contrast > 0.0 { keep } else { 1.0 };
    }
    // nor one that was light enough get brighter still
    if let (Some(was), Some(is)) = (m.face_lightness(plain), m.face_lightness(&after))
        && is > was.max(70.0) + 1.5
    {
        light.whites = light.whites.min(0.0);
        light.shadows *= 0.6;
    }
    let whole = |v: f64| if v.is_finite() { v.round() + 0.0 } else { 0.0 };
    AutoTone {
        exposure: if light.exposure.is_finite() { (light.exposure * 20.0).round() / 20.0 + 0.0 } else { 0.0 },
        contrast: whole(light.contrast),
        highlights: whole(light.highlights),
        shadows: whole(light.shadows),
        whites: whole(light.whites),
        blacks: whole(light.blacks),
        vibrance: whole(vibrance(&m)),
        saturation: 0.0,
    }
}

/// Cells per side of the colour plane [`clear_cast`] counts pixels in, and a cell's size in OkLab a/L and b/L (which
/// don't change with exposure).
const CELLS: usize = 41;
const CELL: f64 = 0.01;

/// The cell of a colour offset, if it is on the plane.
fn cell_of(v: f64) -> Option<usize> {
    let i = (v / CELL).round() + (CELLS / 2) as f64;
    (i >= 0.0 && i < CELLS as f64).then_some(i as usize)
}

/// Where each share of the pixels `ab` lies on the colour plane, every cell with its neighbours two away.
fn colour_plane(ab: &[[f64; 2]]) -> Vec<f64> {
    let mut plane = vec![0.0; CELLS * CELLS];
    let one = 1.0 / ab.len().max(1) as f64;
    for &[a, b] in ab {
        let (Some(x), Some(y)) = (cell_of(a), cell_of(b)) else { continue };
        for yy in y.saturating_sub(2)..(y + 3).min(CELLS) {
            for xx in x.saturating_sub(2)..(x + 3).min(CELLS) {
                if let Some(v) = plane.get_mut(yy * CELLS + xx) {
                    *v += one;
                }
            }
        }
    }
    plane
}

/// The white balance `(temp, tint)` that takes a clear colour cast out of `src` (the positive, developed for its as-shot
/// white), or `None` when there is none, or the colour looks wanted.
///
/// A cast tints the greys of a scene alike in its dark, middle and light tones, so one shade that is a little off
/// neutral has many pixels in all three and neutral itself has hardly any. A sunset, stage light or an aurora is
/// stronger than that or differs between dark and light, a photo of one coloured thing has nearly all its pixels in one
/// shade, and a balanced photo has its greys at neutral: all are left as they are. Only part of a cast is taken out, and
/// the least of a warm one, which is often liked.
pub fn clear_cast(src: &Rgb32f, info: &SourceInfo) -> Option<(f64, f64)> {
    let (small, _) = small_copy(src)?;
    // (lightness, a/L, b/L) of the pixels that hold a colour: not black, not clipped
    let mut px: Vec<([f64; 3], [f32; 3])> = Vec::with_capacity(small.data.len());
    for &p in &small.data {
        if p[0].max(p[1]).max(p[2]) >= 0.95 {
            continue;
        }
        let [l, a, b] = oklab_from_2020(p.map(|v| v.max(0.0))).map(f64::from);
        if l > 0.1 {
            px.push(([l, a / l, b / l], p));
        }
    }
    if px.len() < 256 || px.len() * 4 < small.data.len() {
        return None;
    }
    px.sort_unstable_by(|a, b| a.0[0].total_cmp(&b.0[0]));
    let third = px.len().div_ceil(3);
    let planes: Vec<Vec<f64>> = px.chunks(third).map(|c| colour_plane(&c.iter().map(|p| [p.0[1], p.0[2]]).collect::<Vec<_>>())).collect();
    // each shade counts for as much as it has in the tones that have the least of it
    let support = |i: usize| planes.iter().filter_map(|p| p.get(i)).copied().fold(f64::INFINITY, f64::min);
    let (best, share) = (0..CELLS * CELLS).map(|i| (i, support(i))).max_by(|a, b| a.1.total_cmp(&b.1))?;
    let middle = (CELLS / 2) as f64;
    let (a, b) = (((best % CELLS) as f64 - middle) * CELL, ((best / CELLS) as f64 - middle) * CELL);
    // (every cell around a shade counts all of it, so the best cell may lie beside it: the mean of what it counted doesn't)
    let counted = px.iter().filter(|p| (p.0[1] - a).abs() <= 2.5 * CELL && (p.0[2] - b).abs() <= 2.5 * CELL);
    let (sa, sb, n) = counted.fold((0.0, 0.0, 0.0f64), |(sa, sb, n), p| (sa + p.0[1], sb + p.0[2], n + 1.0));
    let (a, b) = (sa / n.max(1.0), sb / n.max(1.0));
    let size = a.hypot(b);
    let opposite = px.iter().filter(|p| p.0[1] * a + p.0[2] * b < 0.0).count() as f64 / px.len() as f64;
    // the light tones carry the same tint: a white wall, a cloud or paper does under a coloured light, while foliage or
    // earth, which also fill dark, middle and light alike, stand beside highlights of another colour
    let light = px.get(px.len() - px.len() / 12..).unwrap_or_default();
    let away = |p: &([f64; 3], [f32; 3])| (p.0[1] - a).hypot(p.0[2] - b);
    let middle_of = |of: usize| {
        let mut v: Vec<f64> = light.iter().filter_map(|p| p.0.get(of).copied()).collect();
        v.sort_unstable_by(f64::total_cmp);
        v.get(v.len() / 2).copied().unwrap_or(0.0)
    };
    let tinted_light =
        (middle_of(1) - a).hypot(middle_of(2) - b) < 0.4 * size && light.iter().filter(|p| away(p) < 0.6 * size).count() * 2 >= light.len();
    let clear =
        tinted_light && (0.028..0.105).contains(&size) && (0.1..0.7).contains(&share) && support(CELLS * CELLS / 2) < 0.15 * share && opposite < 0.3;
    if !clear {
        return None;
    }
    let (mut sum, mut n) = ([0.0f64; 3], 0.0);
    for (lab, p) in &px {
        let y = f64::from(lightcraft_color::luminance_2020(*p));
        if (lab[1] - a).hypot(lab[2] - b) < 0.03 && y > 0.0 {
            // (each pixel's colour counts the same, however light it is)
            sum = std::array::from_fn(|i| sum[i] + f64::from(p[i]) / y);
            n += 1.0;
        }
    }
    if n < 1.0 {
        return None;
    }
    let (temp, tint) = crate::auto::neutral_wb(sum.map(|v| v / n), info);
    // (in mireds, where equal steps look equal)
    let mired = |t: f64| 1.0e6 / t.max(1.0);
    let (from, to) = (mired(info.as_shot_temp), mired(temp));
    // (wood, earth and dry grass pass for warm light: a small step at most)
    let step = if to > from { (0.4 * (to - from)).min(22.0) } else { 0.65 * (to - from) };
    let temp = 1.0e6 / (from + step).max(1.0);
    let tint = info.as_shot_tint + (tint - info.as_shot_tint) * 0.65;
    (temp.is_finite() && tint.is_finite()).then(|| (temp.clamp(2000.0, 50000.0).round(), tint.clamp(-150.0, 150.0).round()))
}

/// Auto for `src` (as decoded, a negative still a negative): `s` with a clear colour cast taken out ([`clear_cast`]) and the
/// Light and Vibrance the photo needs under that white balance ([`measured_tone`]). Only a photo still on its as-shot white
/// balance gets another one: a white balance somebody chose stays. Applied again it changes nothing.
pub fn measured(src: &Rgb32f, info: &SourceInfo, s: &DevelopSettings, faces: &[FaceBox]) -> DevelopSettings {
    use lightcraft_develop::WbMode;
    let src = &*crate::negative::positive(src, s);
    let mut d = s.clone();
    if s.wb.mode == WbMode::AsShot
        && !crate::is_bw(s)
        && let Some((temp, tint)) = clear_cast(src, info)
    {
        crate::local::normalize_wb(&mut d, info);
        // (numbers of its own, not the Auto mode, whose numbers are `auto_wb`'s)
        d.wb.mode = WbMode::Custom;
        d.wb.temp = temp;
        d.wb.tint = tint;
    }
    measured_tone(src, info, &d, faces).apply(&mut d);
    d
}
