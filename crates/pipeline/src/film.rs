//! Film effects (`docs/film-effects.md`): a frame the photo sits in (a 35mm strip with its sprocket holes, a filed-out
//! negative carrier's black edge, an instant print's frame) and a stack of procedural film marks (light leaks and
//! streaks, a burnt-out edge, dust and hairs, scratches), drawn over the finished picture.
//!
//! Everything is placed in units of the whole output's long edge, from the pixel's place in the whole output, so a
//! window, a preview, a thumbnail and an export of the same photo draw the same marks; shapes smaller than a pixel fade
//! by their area, as they would in a downsized export. The maths works in linear light of the output's primaries
//! (SDR white = 1); the colours below are linear sRGB, taken to the output's primaries once.
//!
//! A native (non-Rust) frontend draws the same with its own kernel: the integer hash, the noise and every constant
//! here are its specification. On a clip's picture (a render with `SourceInfo::clip_time`) a clip's own kinds follow
//! (`FilmKind::CLIP`: weave, flicker, halation, a faded or bleach-bypassed print, a breathing vignette, a film gauge, a
//! letterbox), drawn by the picture's time as a native frontend's own clip pass draws them.

use std::f32::consts::{FRAC_1_SQRT_2, PI, TAU};

use lightcraft_develop::{DevelopSettings, FilmFrame, FilmKind, FrameTone, clip_wander};
use lightcraft_raster::Rgba8;
use rayon::prelude::*;

use crate::output::{DeepImage, DeepSamples, OutputSpace, OutputTrc};

// ---------- noise

/// A 32-bit integer hash of a lattice point and a seed (wrapping arithmetic: the native kernel's `uint` maths).
pub fn hash(x: i32, y: i32, seed: u32) -> u32 {
    let mut h = seed ^ (x as u32).wrapping_mul(0x8da6_b343) ^ (y as u32).wrapping_mul(0xd816_3841);
    h ^= h >> 16;
    h = h.wrapping_mul(0x7feb_352d);
    h ^= h >> 15;
    h = h.wrapping_mul(0x846c_a68b);
    h ^ (h >> 16)
}

/// `hash` as a number in 0..1.
fn rand(x: i32, y: i32, seed: u32) -> f32 {
    (hash(x, y, seed) >> 8) as f32 / 16_777_216.0
}

/// The `n`th random number of lattice point `(x, y)` (several per point: a speck's place, size, shape…).
fn rand_n(x: i32, y: i32, seed: u32, n: u32) -> f32 {
    rand(x, y, seed.wrapping_add(n.wrapping_mul(0x9e37_79b9)))
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = if e1 == e0 { if x < e0 { 0.0 } else { 1.0 } } else { ((x - e0) / (e1 - e0)).clamp(0.0, 1.0) };
    t * t * (3.0 - 2.0 * t)
}

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn mix3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [mix(a[0], b[0], t), mix(a[1], b[1], t), mix(a[2], b[2], t)]
}

/// Value noise in 0..1: random values on the integer lattice, joined by a quintic.
fn value_noise(x: f32, y: f32, seed: u32) -> f32 {
    let (fx, fy) = (x.floor(), y.floor());
    // (a lattice index past what an i32 holds would wrap: the noise repeats, it never fails)
    let (ix, iy) = (fx as i32, fy as i32);
    let (tx, ty) = (x - fx, y - fy);
    let fade = |t: f32| t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    let (ux, uy) = (fade(tx), fade(ty));
    let a = rand(ix, iy, seed);
    let b = rand(ix.wrapping_add(1), iy, seed);
    let c = rand(ix, iy.wrapping_add(1), seed);
    let d = rand(ix.wrapping_add(1), iy.wrapping_add(1), seed);
    mix(mix(a, b, ux), mix(c, d, ux), uy)
}

/// Fractal value noise in 0..1 (`octaves` doublings). `footprint` is a pixel's size in the noise's units: an octave
/// finer than a pixel fades to its mean, so a small render shows what a downsized large one would.
fn fbm(x: f32, y: f32, seed: u32, octaves: u32, footprint: f32) -> f32 {
    let (mut sum, mut norm, mut amp, mut freq) = (0.0, 0.0, 1.0, 1.0);
    for o in 0..octaves {
        let seen = 1.0 - smoothstep(0.25, 1.0, footprint * freq);
        let n = value_noise(x * freq, y * freq, seed.wrapping_add(o.wrapping_mul(0x632b_e5ab)));
        sum += amp * mix(0.5, n, seen);
        norm += amp;
        amp *= 0.5;
        freq *= 2.0;
    }
    if norm > 0.0 { sum / norm } else { 0.5 }
}

/// FNV-1a of a photo's id (the one sync uses): what a photo mixes into its film marks' seeds while they vary per photo.
pub fn salt_of(photo_id: &str) -> u32 {
    photo_id.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193))
}

/// A layer's seed as drawn: mixed with the photo's salt while the marks vary per photo.
pub fn effective_seed(seed: u32, salt: u32, vary: bool) -> u32 {
    if vary { hash(seed as i32, salt as i32, 0x68e3_1da4) } else { seed }
}

// ---------- colours (linear sRGB)

/// Film's response to leaked light per channel (`1 − e^(−I·k)`): the red layer fills first, so weak light reads deep
/// red, then orange and yellow, and white where it burns. Color turns it toward magenta red (−1) or yellow (1).
fn response_k(color: f32) -> [f32; 3] {
    const BASE: [f32; 3] = [1.0, 0.42, 0.15];
    const MAGENTA: [f32; 3] = [1.0, 0.18, 0.30];
    const YELLOW: [f32; 3] = [1.0, 0.85, 0.22];
    if color < 0.0 { mix3(BASE, MAGENTA, -color) } else { mix3(BASE, YELLOW, color) }
}

const DUST_LIGHT: [f32; 3] = [0.92, 0.92, 0.90];
const DUST_DARK: [f32; 3] = [0.006, 0.006, 0.006];
const BACKLIGHT: [f32; 3] = [0.95, 0.94, 0.90];
const SLIDE_BASE: [f32; 3] = [0.006, 0.006, 0.007];
const NEGATIVE_BASE: [f32; 3] = [0.70, 0.27, 0.09];
const SLIDE_PRINT: [f32; 3] = [0.85, 0.42, 0.06];
const NEGATIVE_PRINT: [f32; 3] = [0.12, 0.04, 0.015];
const FILED_BLACK: [f32; 3] = [0.004, 0.004, 0.004];
const PAPER_WHITE: [f32; 3] = [0.80, 0.79, 0.76];
const PAPER_BLACK: [f32; 3] = [0.010, 0.010, 0.011];

// ---------- the 35mm strip (millimetres, the public 35mm film dimensions)

const FILM_WIDTH: f32 = 35.0;
/// The frame's image area and its pitch along the film (8 perforations).
const IMAGE_W: f32 = 36.0;
const IMAGE_H: f32 = 24.0;
const FRAME_PITCH: f32 = 38.0;
const PERF_PITCH: f32 = 4.75;
/// A perforation: along the film × across it, its corner radius, and its outer edge's distance from the film's edge.
const PERF_ALONG: f32 = 1.98;
const PERF_ACROSS: f32 = 2.79;
const PERF_RADIUS: f32 = 0.5;
const PERF_MARGIN: f32 = 2.01;
const WINDOW_RADIUS: f32 = 0.3;
/// Edge print: a 5 × 7 dot matrix, dot pitch in mm.
const DOT_PITCH: f32 = 0.17;

/// 5 × 7 dot glyphs (rows top to bottom, bit 4 the leftmost dot): 0–9, A, and an arrow.
const GLYPHS: [[u8; 7]; 12] = [
    [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
    [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
    [0x0e, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1f],
    [0x1f, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0e],
    [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
    [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
    [0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e],
    [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
    [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
    [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c],
    [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
    [0x10, 0x18, 0x1c, 0x1e, 0x1c, 0x18, 0x10],
];
// ---------- the Super 8 gate (millimetres, the public Super 8 camera aperture and pitch)

/// The frame's aperture (across the film × along it) and its pitch along the film: frame lines of 0.22 mm.
const S8_W: f32 = 5.79;
const S8_H: f32 = 4.01;
const S8_PITCH: f32 = 4.234;
/// What the scan shows past the frame across the film and along it (enough for the next frames' edges past the 0.22 mm
/// frame lines), and the window's corner radius.
const S8_MARGIN_X: f32 = 0.16;
const S8_MARGIN_Y: f32 = 0.36;
const S8_RADIUS: f32 = 0.12;
/// The perforation beside the frame's middle (across × along, corner radius), reaching into the frame's edge by
/// `S8_PERF_INTO`, and its lit rim's width.
const S8_PERF_ACROSS: f32 = 0.914;
const S8_PERF_ALONG: f32 = 1.143;
const S8_PERF_RADIUS: f32 = 0.18;
const S8_PERF_INTO: f32 = 0.07;
const S8_RIM: f32 = 0.035;
/// The next frames past the frame lines: their bright, washed-out picture.
const S8_NEIGHBOUR: [f32; 3] = [0.80, 0.74, 0.60];

const GLYPH_A: usize = 10;
const GLYPH_ARROW: usize = 11;

/// Signed distance to a rounded rectangle of half-size `(hx, hy)` and corner radius `r`, centred on the origin.
fn rounded_rect(x: f32, y: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let (qx, qy) = (x.abs() - hx + r, y.abs() - hy + r);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - r
}

// ---------- setup

/// One mark as drawn: the settings' numbers in their working units.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Layer {
    kind: FilmKind,
    seed: u32,
    /// 0..1 each, except angle (radians), offset, color and tone (−1..1).
    amount: f32,
    size: f32,
    angle: f32,
    offset: f32,
    color: f32,
    texture: f32,
    tone: f32,
    fibres: f32,
}

/// What a render draws for a photo's film settings.
#[derive(Clone, Debug, PartialEq)]
pub struct Setup {
    frame: FilmFrame,
    tone: FrameTone,
    border: f32,
    markings: bool,
    /// The strip's frame number, 1..36.
    number: u32,
    layers: Vec<Layer>,
    /// Linear sRGB → linear output RGB.
    to_out: [[f32; 3]; 3],
    /// A clip's own kinds for the picture's time, when it is a clip's picture and has any.
    clip: Option<Clip>,
}

/// Where the photo goes in a frame: its window in the whole output's pixels, `[x0, y0, x1, y1)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

fn unit(v: f64) -> f32 {
    unit64(v) as f32
}

fn signed(v: f64) -> f32 {
    signed64(v) as f32
}

/// A slider's 0..100 as 0..1 (0 for what is not a number), in double precision: a clip's kinds work their plan out in it.
fn unit64(v: f64) -> f64 {
    if v.is_finite() { (v / 100.0).clamp(0.0, 1.0) } else { 0.0 }
}

fn signed64(v: f64) -> f64 {
    if v.is_finite() { (v / 100.0).clamp(-1.0, 1.0) } else { 0.0 }
}

impl Setup {
    /// The film effects of `s` for a photo whose id hashes to `salt` ([`salt_of`]), drawn into `space`; `None` when
    /// there is nothing to draw (no frame and no visible mark, or the Film eye off). A photo's: a clip's own kinds are
    /// drawn only by a picture's time ([`Setup::new_at`]).
    /// `frame`: whether the frame is drawn (not in an uncropped view, nor for a screen that maps taps onto the photo).
    pub fn new(s: &DevelopSettings, salt: u32, space: OutputSpace, frame: bool) -> Option<Setup> {
        Self::new_at(s, salt, None, space, frame)
    }

    /// [`Setup::new`] for a clip's picture `clip_time` seconds in (`None`: a photo): a clip's own kinds (`FilmKind::CLIP`)
    /// are drawn by that time.
    pub fn new_at(s: &DevelopSettings, salt: u32, clip_time: Option<f64>, space: OutputSpace, frame: bool) -> Option<Setup> {
        if !s.section_enabled("film") {
            return None;
        }
        let f = &s.film;
        let layers: Vec<Layer> = f
            .layers
            .iter()
            .take(lightcraft_develop::MAX_FILM_LAYERS)
            .filter(|l| l.kind.is_mark() && l.visible && l.amount.is_finite() && l.amount > 0.0)
            .map(|l| Layer {
                kind: l.kind,
                seed: effective_seed(l.seed, salt, f.vary),
                amount: unit(l.amount),
                size: unit(l.size),
                angle: if l.angle.is_finite() { (l.angle.clamp(-180.0, 180.0) as f32).to_radians() } else { 0.0 },
                offset: signed(l.offset),
                color: signed(l.color),
                texture: unit(l.texture),
                tone: signed(l.tone),
                fibres: unit(l.fibres),
            })
            .collect();
        let frame = if frame { f.frame } else { FilmFrame::None };
        let clip = clip_time.and_then(|t| Clip::new(s, t));
        if frame == FilmFrame::None && layers.is_empty() && clip.is_none() {
            return None;
        }
        let number = 1 + effective_seed(0x2545_f491, salt, f.vary) % 36;
        let to_out = OutputSpace::Srgb.rgb_space().to_space(&space.rgb_space()).to_f32();
        Some(Setup { frame, tone: f.frame_tone, border: unit(f.border), markings: f.markings, number, layers, to_out, clip })
    }

    /// Whether a render needs the whole output: a frame shrinks the photo into its window, and a clip's halation, film gauge
    /// and weave read or move the whole picture.
    pub fn needs_whole(&self) -> bool {
        self.frame != FilmFrame::None || self.clip.as_ref().is_some_and(Clip::needs_whole)
    }

    fn out(&self, c: [f32; 3]) -> [f32; 3] {
        let m = &self.to_out;
        std::array::from_fn(|i| m[i][0] * c[0] + m[i][1] * c[1] + m[i][2] * c[2])
    }

    /// The long-edge units per millimetre of film of a 35mm strip in a `w × h` output (long edge 1): the film's width
    /// fills the short side, unless the frame and its gaps would not fit along the long side.
    fn strip_scale(w: usize, h: usize) -> f32 {
        let long = w.max(h).max(1) as f32;
        let short = w.min(h).max(1) as f32 / long;
        (short / FILM_WIDTH).min(1.0 / FRAME_PITCH)
    }

    /// The frame's window in a `w × h` output (pixels), `None` without a frame.
    pub fn window(&self, w: usize, h: usize) -> Option<Window> {
        let (wf, hf) = (w.max(1) as f32, h.max(1) as f32);
        let long = wf.max(hf);
        // a rectangle in long-edge units → whole pixels (rounded half up, as the native kernel does), at least one
        let rect = |x0: f32, y0: f32, x1: f32, y1: f32| {
            let px = |v: f32, max: f32| (v * long + 0.5).floor().clamp(0.0, max) as usize;
            let (x0, y0) = (px(x0, wf - 1.0), px(y0, hf - 1.0));
            let (x1, y1) = (px(x1, wf).max(x0 + 1), px(y1, hf).max(y0 + 1));
            Window { x0, y0, x1, y1 }
        };
        let (uw, uh) = (wf / long, hf / long);
        match self.frame {
            FilmFrame::None => None,
            FilmFrame::Strip => {
                let k = Self::strip_scale(w, h);
                let (ha, hc) = (IMAGE_W / 2.0 * k, IMAGE_H / 2.0 * k);
                let (hx, hy) = if w >= h { (ha, hc) } else { (hc, ha) };
                Some(rect(uw / 2.0 - hx, uh / 2.0 - hy, uw / 2.0 + hx, uh / 2.0 + hy))
            }
            FilmFrame::Filed => {
                let b = self.filed_border();
                Some(rect(b, b, uw - b, uh - b))
            }
            FilmFrame::Instant => {
                let (side, bottom) = self.instant_borders(uh);
                Some(rect(side, side, uw - side, uh - bottom))
            }
            FilmFrame::Super8 => {
                let k = Self::super8_scale(w, h);
                let (ha, hc) = (S8_W / 2.0 * k, S8_H / 2.0 * k);
                let (hx, hy) = if w >= h { (ha, hc) } else { (hc, ha) };
                Some(rect(uw / 2.0 - hx, uh / 2.0 - hy, uw / 2.0 + hx, uh / 2.0 + hy))
            }
        }
    }

    /// The long-edge units per millimetre of film of a Super 8 frame in a `w × h` output (long edge 1): the frame and
    /// its margins fill the output on the side they reach first. The frame's width lies along the long edge.
    fn super8_scale(w: usize, h: usize) -> f32 {
        let long = w.max(h).max(1) as f32;
        let short = w.min(h).max(1) as f32 / long;
        (1.0 / (S8_W + 2.0 * S8_MARGIN_X)).min(short / (S8_H + 2.0 * S8_MARGIN_Y))
    }

    fn filed_border(&self) -> f32 {
        0.012 + 0.10 * self.border
    }

    /// An instant frame's side (and top) border and its bottom, long-edge units; the window keeps at least 30 % of the
    /// output's height.
    fn instant_borders(&self, uh: f32) -> (f32, f32) {
        let side = 0.02 + 0.07 * self.border;
        let bottom = (side * 3.5).min((uh * 0.7 - side).max(side));
        (side, bottom)
    }

    // ---------- drawing

    /// Draw onto an 8-bit picture (display-encoded with `trc`) that is the window at `origin` of a `full` output.
    pub fn apply_rgba8(&self, img: &mut Rgba8, origin: [usize; 2], full: [usize; 2], trc: OutputTrc) {
        let lut: Vec<f32> = (0..256).map(|i| trc.decode(i as f32 / 255.0)).collect();
        let mut lin: Vec<[f32; 3]> = img.data.iter().map(|p| [p[0], p[1], p[2]].map(|v| lut.get(v as usize).copied().unwrap_or(0.0))).collect();
        self.apply_linear(&mut lin, img.width, img.height, origin, full);
        for (p, c) in img.data.iter_mut().zip(&lin) {
            let e = c.map(|v| (trc.encode(v) * 255.0 + 0.5) as u8);
            *p = [e[0], e[1], e[2], p[3]];
        }
    }

    /// Draw onto a high-bit-depth picture (16-bit display-encoded, or linear float) at `origin` of a `full` output.
    pub fn apply_deep(&self, img: &mut DeepImage, origin: [usize; 2], full: [usize; 2]) {
        let trc = img.space.trc();
        let (w, h) = (img.width, img.height);
        match &mut img.samples {
            DeepSamples::U16(v) => {
                let mut lin: Vec<[f32; 3]> = v.as_chunks::<3>().0.iter().map(|c| c.map(|x| trc.decode(x as f32 / 65535.0))).collect();
                self.apply_linear(&mut lin, w, h, origin, full);
                for (o, c) in v.as_chunks_mut::<3>().0.iter_mut().zip(&lin) {
                    *o = c.map(|x| (trc.encode(x) * 65535.0 + 0.5) as u16);
                }
            }
            DeepSamples::F32(v) => {
                let mut lin: Vec<[f32; 3]> = v.as_chunks::<3>().0.to_vec();
                self.apply_linear(&mut lin, w, h, origin, full);
                for (o, c) in v.as_chunks_mut::<3>().0.iter_mut().zip(&lin) {
                    *o = *c;
                }
            }
        }
    }

    /// Draw onto linear pixels (`w × h`, row-major) that sit at `origin` of a `full` output. With a frame the photo is
    /// first shrunk into the frame's window, which needs the whole output (`origin` 0 and `full` the picture's size): a
    /// window of a framed render is cut from the whole one ([`crate::Plan`] grows it).
    pub fn apply_linear(&self, px: &mut [[f32; 3]], w: usize, h: usize, origin: [usize; 2], full: [usize; 2]) {
        if w == 0 || h == 0 || px.len() < w.saturating_mul(h) {
            return;
        }
        let whole = origin == [0, 0] && full == [w, h];
        let window = if whole { self.window(w, h) } else { None };
        if let Some(win) = window {
            let inset = inset(px, w, h, win);
            for (d, s) in px.iter_mut().zip(&inset) {
                *d = *s;
            }
        }
        let long = full[0].max(full[1]).max(1) as f32;
        let ctx = Ctx {
            uw: full[0].max(1) as f32 / long,
            uh: full[1].max(1) as f32 / long,
            pu: 1.0 / long,
            window: window.map(|r| [r.x0 as f32 / long, r.y0 as f32 / long, r.x1 as f32 / long, r.y1 as f32 / long]),
            landscape: full[0] >= full[1],
            strip_k: if self.frame == FilmFrame::Super8 { Self::super8_scale(full[0], full[1]) } else { Self::strip_scale(full[0], full[1]) },
        };
        px.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
            let v = (origin[1] + y) as f32 + 0.5;
            for (x, c) in row.iter_mut().enumerate() {
                let u = (origin[0] + x) as f32 + 0.5;
                *c = self.shade(&ctx, u / long, v / long, *c);
            }
        });
        if let Some(clip) = &self.clip {
            self.draw_clip(clip, px, [w, h], origin, full);
        }
    }

    /// A clip's own kinds over linear pixels (`w × h`) at `origin` of a `full` output, after the frame and the marks:
    /// halation, then the picture's pass, the film gauge round the picture and last the gate's weave, which moves the film,
    /// gauge and all. Halation, the gauge and the weave read or move the whole picture: they are drawn on a whole output
    /// only (a render that has them is never a window, [`Setup::needs_whole`]).
    fn draw_clip(&self, clip: &Clip, px: &mut [[f32; 3]], [w, h]: [usize; 2], origin: [usize; 2], full: [usize; 2]) {
        let whole = origin == [0, 0] && full == [w, h];
        let long = w.max(h).max(1) as f32;
        if whole && let Some(hl) = &clip.halation {
            let add = self.out(hl.tint.map(|t| (t * hl.amount) as f32));
            halation(px, [w, h], (hl.reach as f32 * long).max(0.5), hl.threshold as f32, add);
        }
        if clip.colours() {
            let size = [full[0].max(1) as f32, full[1].max(1) as f32];
            px.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
                let v = (origin[1] + y) as f32 + 0.5;
                for (x, c) in row.iter_mut().enumerate() {
                    *c = clip.picture(*c, (origin[0] + x) as f32 + 0.5, v, size);
                }
            });
        }
        if whole && let Some(f) = &clip.format {
            if let Some(canvas) = gauge_canvas(px, w, h, f) {
                for (d, s) in px.iter_mut().zip(canvas) {
                    *d = s;
                }
            }
            let pass = GaugePass::new(f, w, h, self);
            px.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
                for (x, c) in row.iter_mut().enumerate() {
                    *c = pass.shade(*c, x as f32 + 0.5, y as f32 + 0.5);
                }
            });
        }
        if whole && let Some(wv) = clip.weave {
            weave(px, [w, h], wv, clip.format.is_some());
        }
    }

    /// One pixel at `(u, v)` (long-edge units from the output's top-left) over the photo's colour `c`.
    fn shade(&self, ctx: &Ctx, u: f32, v: f32, c: [f32; 3]) -> [f32; 3] {
        let mut c = match self.frame {
            FilmFrame::None => c,
            FilmFrame::Strip => self.strip(ctx, u, v, c),
            FilmFrame::Filed => self.filed(ctx, u, v, c),
            FilmFrame::Instant => self.instant(ctx, u, v, c),
            FilmFrame::Super8 => self.super8(ctx, u, v, c),
        };
        let q = [u - ctx.uw / 2.0, v - ctx.uh / 2.0];
        for l in &self.layers {
            c = match l.kind {
                FilmKind::Leak => self.light(c, leak(ctx, l, q), l.color),
                FilmKind::Streak => self.light(c, streak(ctx, l, q), l.color),
                FilmKind::Burn => self.light(c, burn(ctx, l, q, u, v), l.color),
                FilmKind::Dust => self.marks(c, dust(ctx, l, q)),
                FilmKind::Scratches => self.marks(c, scratches(ctx, l, q)),
                FilmKind::Negative => negative(c, l),
                // (a gallery shader is a native frontend's to draw and a clip's kinds are `Clip`'s: `FilmKind::is_mark` keeps
                // them out of the stack `Setup::new` makes)
                FilmKind::Shader
                | FilmKind::Unknown
                | FilmKind::Weave
                | FilmKind::Flicker
                | FilmKind::Halation
                | FilmKind::Fade
                | FilmKind::Bleach
                | FilmKind::Breathe
                | FilmKind::Gauge8
                | FilmKind::Gauge16
                | FilmKind::Gauge35
                | FilmKind::Gauge70
                | FilmKind::Letterbox => c,
            };
        }
        c
    }

    /// Leaked light of intensity `i` over `c`: a screen in SDR, nothing added over white in an HDR render.
    fn light(&self, c: [f32; 3], i: f32, color: f32) -> [f32; 3] {
        if i.is_nan() || i <= 1e-4 {
            return c;
        }
        let k = response_k(color);
        let l = self.out([0, 1, 2].map(|j| 1.0 - (-i * k[j]).exp()));
        std::array::from_fn(|j| c[j] + l[j] * (1.0 - c[j].clamp(0.0, 1.0)))
    }

    /// Light and dark marks (coverage 0..1 each) over `c`.
    fn marks(&self, c: [f32; 3], (light, dark): (f32, f32)) -> [f32; 3] {
        let c = if light > 0.0 { mix3(c, self.out(DUST_LIGHT), light) } else { c };
        if dark > 0.0 { mix3(c, self.out(DUST_DARK), dark) } else { c }
    }

    fn strip(&self, ctx: &Ctx, u: f32, v: f32, c: [f32; 3]) -> [f32; 3] {
        let k = ctx.strip_k;
        let (du, dv) = (u - ctx.uw / 2.0, v - ctx.uh / 2.0);
        // along and across the film, millimetres from the frame's centre
        let (a, x) = if ctx.landscape { (du / k, dv / k) } else { (dv / k, du / k) };
        // (a scan is never quite sharp: edges soften over at least 0.06 mm)
        let aa = (ctx.pu / k * 0.75).max(0.06);
        let (base, print) = match self.tone {
            FrameTone::Dark => (SLIDE_BASE, SLIDE_PRINT),
            FrameTone::Light => (NEGATIVE_BASE, NEGATIVE_PRINT),
        };
        // the base is never quite even
        let density = fbm(a / 30.0, x / 30.0, 0x7f4a_7c15, 2, ctx.pu / k / 30.0) - 0.5;
        let mut f = base.map(|b| b * (1.0 + 0.12 * density));
        // past the film's edges: the scanner's light
        let edge = x.abs() - FILM_WIDTH / 2.0;
        f = mix3(f, BACKLIGHT, smoothstep(-aa, aa, edge));
        // the perforations, backlit
        let j = (a / PERF_PITCH - 0.5).round();
        let pa = a - (j + 0.5) * PERF_PITCH;
        let pc = x.abs() - (FILM_WIDTH / 2.0 - PERF_MARGIN - PERF_ACROSS / 2.0);
        let hole = rounded_rect(pa, pc, PERF_ALONG / 2.0, PERF_ACROSS / 2.0, PERF_RADIUS);
        // the backlight glows a little into the base round each hole
        f = mix3(f, BACKLIGHT, 0.1 * (-hole.max(0.0) / 0.25).exp());
        f = mix3(f, BACKLIGHT, smoothstep(aa, -aa, hole));
        // the edge print, between the holes and the film's edge on one side
        if self.markings && x > 0.0 {
            let dot = self.edge_print(a, x, aa);
            f = mix3(f, print, dot * 0.9);
        }
        let window = rounded_rect(a, x, IMAGE_W / 2.0, IMAGE_H / 2.0, WINDOW_RADIUS);
        let inside = smoothstep(aa, -aa, window) * self.in_window(ctx, u, v);
        mix3(self.out(f), c, inside)
    }

    /// The dot coverage of the strip's edge print at `(a, x)` mm: an arrow and the frame number, then the number and "A"
    /// half a frame on.
    fn edge_print(&self, a: f32, x: f32, aa: f32) -> f32 {
        let top = FILM_WIDTH / 2.0 - PERF_MARGIN / 2.0 - 3.5 * DOT_PITCH;
        let row = ((x - top) / DOT_PITCH).floor();
        if !(0.0..7.0).contains(&row) {
            return 0.0;
        }
        let n = self.number;
        let mut digits = [0usize; 2];
        let len = if n >= 10 {
            digits = [(n / 10) as usize, (n % 10) as usize];
            2
        } else {
            digits[0] = n as usize;
            1
        };
        let first: Vec<usize> = std::iter::once(GLYPH_ARROW).chain(digits.iter().take(len).copied()).collect();
        let second: Vec<usize> = digits.iter().take(len).copied().chain(std::iter::once(GLYPH_A)).collect();
        let mut cov = 0.0f32;
        for (start, text) in [(-15.0f32, &first), (4.0f32, &second)] {
            let col_f = (a - start) / DOT_PITCH;
            if col_f < 0.0 {
                continue;
            }
            let col = col_f.floor();
            let (g, dx) = ((col / 6.0).floor() as usize, (col % 6.0) as usize);
            let Some(&glyph) = text.get(g) else { continue };
            let bits = GLYPHS.get(glyph).and_then(|rows| rows.get(row as usize)).copied().unwrap_or(0);
            if dx < 5 && bits & (0x10 >> dx) != 0 {
                let (cx, cy) = (start + (col + 0.5) * DOT_PITCH, top + (row + 0.5) * DOT_PITCH);
                let d = ((a - cx).powi(2) + (x - cy).powi(2)).sqrt();
                let r = 0.42 * DOT_PITCH;
                // (a dot smaller than a pixel fades by its area)
                let area = (r / aa).min(1.0).powi(2);
                cov = cov.max(smoothstep(r + aa, r - aa, d) * area);
            }
        }
        cov
    }

    /// 1 inside the frame's window (in whole pixels, where the photo was put), 0 outside.
    fn in_window(&self, ctx: &Ctx, u: f32, v: f32) -> f32 {
        match ctx.window {
            Some([x0, y0, x1, y1]) => {
                let d = (u - x0).min(x1 - u).min(v - y0).min(y1 - v);
                smoothstep(-ctx.pu * 0.5, ctx.pu * 0.5, d)
            }
            None => 1.0,
        }
    }

    fn filed(&self, ctx: &Ctx, u: f32, v: f32, c: [f32; 3]) -> [f32; 3] {
        let b = self.filed_border();
        let Some([x0, y0, x1, y1]) = ctx.window else { return c };
        let seed = 0x51ed_270b;
        // each side's edge, filed by hand: a slow wander and fine teeth, into the photo by up to a third of the border
        let side = |d: f32, along: f32, n: u32| {
            let wander = fbm(along / (b * 4.0), n as f32 * 7.1, seed ^ n, 3, ctx.pu / (b * 4.0)) - 0.5;
            let teeth = fbm(along / (b * 0.18), n as f32 * 3.7, seed.wrapping_add(n), 3, ctx.pu / (b * 0.18)) - 0.5;
            d - b * (0.2 + 0.45 * wander + 0.03 * teeth)
        };
        let d = side(u - x0, v, 1).min(side(x1 - u, v, 2)).min(side(v - y0, u, 3)).min(side(y1 - v, u, 4));
        let inside = smoothstep(-ctx.pu * 0.75, ctx.pu * 0.75, d);
        mix3(self.out(FILED_BLACK), c, inside)
    }

    /// A Super 8 frame in its gate (`S8_*`): the frame's window with rounded, slightly uneven edges in the black film,
    /// the bright edges of the frames before and after it past the frame lines, and the perforation beside its middle,
    /// its rim lit, reaching a little into the frame.
    fn super8(&self, ctx: &Ctx, u: f32, v: f32, c: [f32; 3]) -> [f32; 3] {
        let k = ctx.strip_k;
        let (du, dv) = (u - ctx.uw / 2.0, v - ctx.uh / 2.0);
        // across the film (the frame's width, along the output's long edge) and along it, millimetres from the frame's centre
        let (x, a) = if ctx.landscape { (du / k, dv / k) } else { (dv / k, du / k) };
        let aa = (ctx.pu / k * 0.75).max(0.03);
        let base = match self.tone {
            FrameTone::Dark => SLIDE_BASE,
            FrameTone::Light => NEGATIVE_BASE,
        };
        let density = fbm(x / 3.0, a / 3.0, 0x2c1b_3c6d, 2, ctx.pu / k / 3.0) - 0.5;
        let mut f = base.map(|b| b * (1.0 + 0.12 * density));
        // the gate's edges are never quite straight
        let wobble = |along: f32, n: u32| 0.02 * (fbm(along / 0.8, n as f32 * 5.3, 0x297a_2d39 ^ n, 2, ctx.pu / k / 0.8) - 0.5);
        // the next frames, before and after this one
        let next = a.abs() - S8_PITCH;
        let neighbour = rounded_rect(x, next, S8_W / 2.0, S8_H / 2.0, S8_RADIUS) + wobble(x, 2);
        let light = S8_NEIGHBOUR.map(|n| n * (0.9 + 0.2 * fbm(x / 1.5, a / 1.5, 0x3d4d_51c3, 2, ctx.pu / k / 1.5)));
        f = mix3(f, light, smoothstep(aa, -aa, neighbour));
        let window = rounded_rect(x, a, S8_W / 2.0, S8_H / 2.0, S8_RADIUS) + wobble(if x.abs() > a.abs() { a } else { x }, 1);
        let inside = smoothstep(aa, -aa, window) * self.in_window(ctx, u, v);
        let mut out = mix3(self.out(f), c, inside);
        // the perforation, over the frame's edge: dark inside, its rim lit
        let px = x + S8_W / 2.0 - S8_PERF_INTO + S8_PERF_ACROSS / 2.0;
        let hole = rounded_rect(px, a, S8_PERF_ACROSS / 2.0, S8_PERF_ALONG / 2.0, S8_PERF_RADIUS);
        let rim = smoothstep(S8_RIM + aa, S8_RIM - aa, hole.abs() * 2.0) * 0.85;
        out = mix3(out, self.out(base), smoothstep(aa, -aa, hole));
        mix3(out, self.out(S8_NEIGHBOUR), rim)
    }

    fn instant(&self, ctx: &Ctx, u: f32, v: f32, c: [f32; 3]) -> [f32; 3] {
        let Some([x0, y0, x1, y1]) = ctx.window else { return c };
        let paper = match self.tone {
            FrameTone::Light => PAPER_WHITE,
            FrameTone::Dark => PAPER_BLACK,
        };
        // a faint paper texture
        let grain = fbm(u * 300.0, v * 300.0, 0x1b87_3593, 3, ctx.pu * 300.0) - 0.5;
        let paper = paper.map(|p| p * (1.0 + 0.06 * grain));
        let d = (u - x0).min(x1 - u).min(v - y0).min(y1 - v);
        let inside = smoothstep(-ctx.pu * 0.5, ctx.pu * 0.5, d);
        // the picture sits a little below the frame: a soft shadow along its top and left edges
        let shade = 1.0 - 0.22 * (-((u - x0).min(v - y0).max(0.0)) / 0.003).exp();
        let c = c.map(|x| x * shade);
        mix3(self.out(paper), c, inside)
    }
}

/// What the orange mask of a colour negative leaves of each channel (a tint of the inverted picture).
const NEGATIVE_MASK: [f32; 3] = [1.0, 0.52, 0.26];

/// `c` as a negative: each channel inverted in a display gamma of 2.2 (film inverts densities: inverted in linear
/// light the picture is washed out), tinted by the orange mask (Texture) and mixed in by the layer's amount. What is
/// drawn under the layer is inverted with the photo; what is over it is not.
fn negative(c: [f32; 3], l: &Layer) -> [f32; 3] {
    std::array::from_fn(|j| {
        // (a NaN reads as black, and what is not a number is not mixed back in)
        let v = if c[j].is_nan() { 0.0 } else { c[j].clamp(0.0, 1.0) };
        let base = if c[j].is_finite() { c[j] } else { v };
        let inverted = (1.0 - v.powf(1.0 / 2.2)).powf(2.2) * (1.0 + l.texture * (NEGATIVE_MASK[j] - 1.0));
        base + (inverted - base) * l.amount
    })
}

/// Where a pixel is: the whole output's size in long-edge units, a pixel's size, the frame's window.
struct Ctx {
    uw: f32,
    uh: f32,
    pu: f32,
    window: Option<[f32; 4]>,
    landscape: bool,
    strip_k: f32,
}

/// The direction light comes from (a unit vector, image axes, y down) for an angle counter-clockwise from the right.
fn direction(angle: f32) -> [f32; 2] {
    [angle.cos(), -angle.sin()]
}

/// Depth `t` into the frame from the edge (or corner) light at `dir` comes from, and the place `s` along that edge.
fn from_edge(ctx: &Ctx, dir: [f32; 2], q: [f32; 2]) -> (f32, f32) {
    let ext = dir[0].abs() * ctx.uw / 2.0 + dir[1].abs() * ctx.uh / 2.0;
    (ext - (q[0] * dir[0] + q[1] * dir[1]), -q[0] * dir[1] + q[1] * dir[0])
}

fn texture_mod(texture: f32, n: f32) -> f32 {
    1.0 - texture + texture * 1.6 * smoothstep(0.2, 0.8, n)
}

/// A light leak's intensity: light fogging the film from an edge, strongest at the edge with a long tail, uneven
/// along the edge and in bands along its path.
fn leak(ctx: &Ctx, l: &Layer, q: [f32; 2]) -> f32 {
    let dir = direction(l.angle);
    let (t, s) = from_edge(ctx, dir, q);
    let reach = 0.05 + 0.6 * l.size;
    let edge_len = dir[1].abs() * ctx.uw + dir[0].abs() * ctx.uh;
    let centre = ((rand_n(0, 0, l.seed, 1) - 0.5) * 0.9 + l.offset * 0.5) * edge_len;
    let spread = reach * (0.6 + 0.8 * rand_n(0, 0, l.seed, 2)) + 0.08;
    // (the light spreads as it goes in: the patch widens away from the edge)
    let width = spread * (1.0 + 0.8 * t / reach);
    let envelope = (-((s - centre) / width).powi(2)).exp();
    let falloff = 0.65 * (-t / (0.25 * reach)).exp() + 0.35 * (-2.0 * (t / reach).powi(2)).exp();
    // soft bands along the light's path, bent by a slower warp
    let warp = fbm(s * 1.5 / reach, t * 0.8 / reach, l.seed ^ 0x1111, 2, ctx.pu * 1.5 / reach) - 0.5;
    let n = fbm((s + 0.6 * reach * warp) * 1.8 / reach, t * 0.5 / reach, l.seed, 2, ctx.pu * 1.8 / reach);
    l.amount * 3.0 * falloff * envelope * texture_mod(l.texture, n)
}

/// A light streak's intensity: a band across the frame with a hot core, uneven along its length.
fn streak(ctx: &Ctx, l: &Layer, q: [f32; 2]) -> f32 {
    let d = direction(l.angle);
    let n = [-d[1], d[0]];
    let ext = n[0].abs() * ctx.uw / 2.0 + n[1].abs() * ctx.uh / 2.0;
    let dist = q[0] * n[0] + q[1] * n[1] - l.offset * ext;
    let along = q[0] * d[0] + q[1] * d[1];
    let width = 0.01 + 0.3 * l.size.powf(1.5);
    let band = (-2.0 * (dist / width).powi(2)).exp() + 0.6 * (-2.0 * (dist / (0.25 * width)).powi(2)).exp();
    let noise = fbm(along / (3.0 * width), dist / width, l.seed, 4, ctx.pu / width);
    l.amount * 2.4 * band * texture_mod(l.texture, noise)
}

/// An edge burn's intensity: the film blown out from an edge to a ragged, speckled boundary, with a glow past it.
fn burn(ctx: &Ctx, l: &Layer, q: [f32; 2], u: f32, v: f32) -> f32 {
    let dir = direction(l.angle);
    let (t, s) = from_edge(ctx, dir, q);
    let depth = 0.006 + 0.22 * l.size.powf(1.6);
    let rough = l.texture;
    // tongues of light reaching in, uneven along the edge
    let scale = 1.5 * depth + 0.01;
    let jag = fbm(s / scale, 0.5, l.seed, 3, ctx.pu / scale) - 0.5;
    let edge = depth * (1.0 + rough * 1.6 * jag).max(0.15);
    // and a fine, grainy boundary
    let speck = (fbm(u / 0.0015, v / 0.0015, l.seed ^ 0x2222, 2, ctx.pu / 0.0015) - 0.5) * rough;
    let soft = (ctx.pu * 0.75).max(0.12 * depth);
    let inside = smoothstep(edge + soft, edge - soft, t + speck * 0.6 * depth);
    let glow = (-(t - edge).max(0.0) / (0.8 * depth + 0.015)).exp();
    l.amount * (5.0 * inside + 1.2 * glow * (1.0 - inside))
}

/// Dust: light and dark coverage of the specks and hairs at `q`.
fn dust(ctx: &Ctx, l: &Layer, q: [f32; 2]) -> (f32, f32) {
    let (u, v) = (q[0] + ctx.uw / 2.0, q[1] + ctx.uh / 2.0);
    let scale = 0.45 + 1.4 * l.size;
    let light_share = (l.tone + 1.0) / 2.0;
    let (mut light, mut dark) = (0.0f32, 0.0f32);
    let mut add = |cov: f32, pick: f32| {
        if pick < light_share {
            light = light.max(cov);
        } else {
            dark = dark.max(cov);
        }
    };
    // three sizes of speck: (cell, chance per cell at Amount 100, smallest and largest radius in cells)
    const OCTAVES: [(f32, f32, f32, f32); 3] = [(1.0 / 10.0, 0.06, 0.03, 0.10), (1.0 / 28.0, 0.10, 0.03, 0.10), (1.0 / 75.0, 0.12, 0.04, 0.12)];
    for (o, &(cell, chance, rmin, rmax)) in OCTAVES.iter().enumerate() {
        let p = chance * l.amount;
        let seed = l.seed.wrapping_add((o as u32 + 1).wrapping_mul(0x27d4_eb2f));
        let (cx, cy) = ((u / cell).floor() as i32, (v / cell).floor() as i32);
        for jy in -1..=1 {
            for jx in -1..=1 {
                let (ix, iy) = (cx.wrapping_add(jx), cy.wrapping_add(jy));
                if rand_n(ix, iy, seed, 0) > p {
                    continue;
                }
                let r = |n| rand_n(ix, iy, seed, n);
                let centre = [(ix as f32 + 0.2 + 0.6 * r(1)) * cell, (iy as f32 + 0.2 + 0.6 * r(2)) * cell];
                // (most specks are small: the radius leans to its smallest)
                let radius = cell * (rmin + (rmax - rmin) * r(3).powi(3)) * scale;
                // a fleck: turned, squashed, with an irregular outline (noise read round a circle)
                let (sin, cos) = (r(4) * TAU).sin_cos();
                let (dx, dy) = (u - centre[0], v - centre[1]);
                let (px, py) = (dx * cos + dy * sin, (-dx * sin + dy * cos) * (1.0 + 2.0 * r(5).powi(2)));
                let phi = py.atan2(px);
                let ring = value_noise(1.4 * phi.cos() + 9.0 * r(6), 1.4 * phi.sin() + 9.0 * r(7), seed ^ 0x0bad_5eed);
                let rr = radius * (0.65 + 0.7 * ring);
                let aa = (ctx.pu * 0.75).max(l.texture * radius * 0.8);
                let area = (rr / (ctx.pu * 0.75)).min(1.0).powi(2);
                let cov = smoothstep(rr + aa, rr - aa, (px * px + py * py).sqrt()) * area * (0.55 + 0.45 * r(8));
                if cov > 0.0 {
                    add(cov, r(9));
                }
            }
        }
    }
    // hairs: thin curves, each shorter than its cell
    let p = (0.6 * l.amount * l.fibres).min(1.0);
    if p > 0.0 {
        let cell = 1.0 / 6.0;
        let seed = l.seed ^ 0x6c8e_9cf5;
        let (cx, cy) = ((u / cell).floor() as i32, (v / cell).floor() as i32);
        for jy in -1..=1 {
            for jx in -1..=1 {
                let (ix, iy) = (cx.wrapping_add(jx), cy.wrapping_add(jy));
                if rand_n(ix, iy, seed, 0) > p {
                    continue;
                }
                let r = |n| rand_n(ix, iy, seed, n);
                let centre = [(ix as f32 + r(1)) * cell, (iy as f32 + r(2)) * cell];
                let len = cell * (0.35 + 0.6 * r(3));
                let (sin, cos) = (r(4) * PI).sin_cos();
                // a cubic through two bends: a hair curls, it is not an arc
                let (b1, b2) = ((r(5) - 0.5) * 0.9 * len, (r(9) - 0.5) * 0.9 * len);
                let at = |a: f32, b: f32| [centre[0] + cos * a - sin * b, centre[1] + sin * a + cos * b];
                let pts = [at(-len / 2.0, 0.0), at(-len / 6.0, b1), at(len / 6.0, b2), at(len / 2.0, 0.0)];
                let width = (0.00025 + 0.0006 * r(6)) * scale;
                let (dist, t) = cubic_distance(pts, [u, v]);
                // thinner toward its ends
                let width = width * (0.35 + 0.65 * smoothstep(0.0, 0.25, t) * smoothstep(1.0, 0.75, t));
                let aa = (ctx.pu * 0.75).max(l.texture * width * 1.5);
                let thin = (width / (ctx.pu * 0.5)).min(1.0);
                let cov = smoothstep(width + aa, width - aa, dist) * thin * (0.6 + 0.4 * r(7));
                if cov > 0.0 {
                    add(cov, r(8));
                }
            }
        }
    }
    (light, dark)
}

/// Distance from `p` to the cubic Bézier through `c`, along 16 straight pieces, and where along it (0..1) it is nearest.
fn cubic_distance(c: [[f32; 2]; 4], p: [f32; 2]) -> (f32, f32) {
    let at = |t: f32| {
        let s = 1.0 - t;
        let (a, b, cc, d) = (s * s * s, 3.0 * s * s * t, 3.0 * s * t * t, t * t * t);
        [a * c[0][0] + b * c[1][0] + cc * c[2][0] + d * c[3][0], a * c[0][1] + b * c[1][1] + cc * c[2][1] + d * c[3][1]]
    };
    const PIECES: usize = 16;
    let (mut best, mut best_t) = (f32::MAX, 0.0);
    let mut prev = c[0];
    for i in 1..=PIECES {
        let next = at(i as f32 / PIECES as f32);
        let (ex, ey) = (next[0] - prev[0], next[1] - prev[1]);
        let len2 = ex * ex + ey * ey;
        let k = if len2 > 0.0 { (((p[0] - prev[0]) * ex + (p[1] - prev[1]) * ey) / len2).clamp(0.0, 1.0) } else { 0.0 };
        let (dx, dy) = (p[0] - prev[0] - k * ex, p[1] - prev[1] - k * ey);
        let d = (dx * dx + dy * dy).sqrt();
        if d < best {
            (best, best_t) = (d, (i as f32 - 1.0 + k) / PIECES as f32);
        }
        prev = next;
    }
    (best, best_t)
}

/// Scratches: light and dark coverage of long, wavering lines along the angle, broken in places.
fn scratches(ctx: &Ctx, l: &Layer, q: [f32; 2]) -> (f32, f32) {
    let d = direction(l.angle);
    let n = [-d[1], d[0]];
    let ext = n[0].abs() * ctx.uw / 2.0 + n[1].abs() * ctx.uh / 2.0;
    let across = q[0] * n[0] + q[1] * n[1];
    let along = q[0] * d[0] + q[1] * d[1];
    const SLOT: f32 = 0.025;
    let p = 0.5 * l.amount;
    let light_share = (l.tone + 1.0) / 2.0;
    let (mut light, mut dark) = (0.0f32, 0.0f32);
    let j0 = ((across + ext) / SLOT).floor() as i32;
    for j in [j0.wrapping_sub(1), j0, j0.wrapping_add(1)] {
        if rand_n(j, 0, l.seed, 0) > p {
            continue;
        }
        let r = |k| rand_n(j, 0, l.seed, k);
        let wobble = 0.006 * (value_noise(along * 2.5, j as f32 * 7.3, l.seed ^ 0x33) - 0.5)
            + 0.0015 * (value_noise(along * 14.0, j as f32 * 1.9, l.seed ^ 0x44) - 0.5);
        let centre = -ext + (j as f32 + r(1)) * SLOT + wobble;
        let width = (0.0002 + 0.0022 * l.size.powf(1.5)) * (0.5 + r(2));
        let dist = (across - centre).abs();
        let aa = ctx.pu * 0.75;
        let thin = (width / (ctx.pu * 0.5)).min(1.0);
        let line = smoothstep(width + aa, width - aa, dist) * thin;
        let glow = 0.25 * (-(dist / (4.0 * width + ctx.pu)).powi(2)).exp() * thin;
        let gate = l.texture * 0.75;
        let present = smoothstep(gate, gate + 0.08, value_noise(along * 3.0 + j as f32 * 17.0, 0.5, l.seed ^ 0x55));
        // a scratch runs part of the way (most of it, often), fading at its ends
        let reach = d[0].abs() * ctx.uw / 2.0 + d[1].abs() * ctx.uh / 2.0;
        let (mid, half) = ((r(5) - 0.5) * 2.0 * reach, reach * (0.3 + 1.2 * r(6)));
        let span = smoothstep(half, half * 0.85, (along - mid).abs());
        let cov = line.max(glow) * present * span * (0.5 + 0.5 * r(3));
        if cov > 0.0 {
            if r(4) < light_share {
                light = light.max(cov);
            } else {
                dark = dark.max(cov);
            }
        }
    }
    (light, dark)
}

/// The photo `px` (`w × h`) shrunk into `win`, covering it (centred): an area-weighted resample, in linear light. Pixels
/// outside the window repeat its nearest edge (the frame covers them).
fn inset(px: &[[f32; 3]], w: usize, h: usize, win: Window) -> Vec<[f32; 3]> {
    let (ww, wh) = (win.x1.saturating_sub(win.x0).max(1), win.y1.saturating_sub(win.y0).max(1));
    let pic = scaled(px, w, h, ww, wh);
    // out to the whole frame
    let mut out = vec![[0.0f32; 3]; w * h];
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let wy = y.clamp(win.y0, win.y1.saturating_sub(1)) - win.y0;
        for (x, o) in row.iter_mut().enumerate() {
            let wx = x.clamp(win.x0, win.x1.saturating_sub(1)) - win.x0;
            *o = pic.get(wy * ww + wx).copied().unwrap_or([0.0; 3]);
        }
    });
    out
}

/// The photo `px` (`w × h`) resampled to cover a `ww × wh` window, centred: an area-weighted resample, in linear light.
fn scaled(px: &[[f32; 3]], w: usize, h: usize, ww: usize, wh: usize) -> Vec<[f32; 3]> {
    let s = (ww as f64 / w as f64).max(wh as f64 / h as f64);
    let (sw, sh) = (ww as f64 / s, wh as f64 / s);
    let (sx0, sy0) = ((w as f64 - sw) / 2.0, (h as f64 - sh) / 2.0);
    let cols = area_weights(sx0, sw / ww as f64, ww, w);
    let rows = area_weights(sy0, sh / wh as f64, wh, h);
    // horizontally: every source row into the window's width
    let mut tmp = vec![[0.0f32; 3]; ww * h];
    tmp.par_chunks_mut(ww).enumerate().for_each(|(y, out)| {
        let Some(src) = px.get(y * w..(y + 1) * w) else { return };
        for (o, taps) in out.iter_mut().zip(&cols) {
            *o = taps.iter().fold([0.0; 3], |acc, &(i, k)| {
                let c = src.get(i).copied().unwrap_or([0.0; 3]);
                [acc[0] + c[0] * k, acc[1] + c[1] * k, acc[2] + c[2] * k]
            });
        }
    });
    // vertically into the window
    let mut out = vec![[0.0f32; 3]; ww * wh];
    out.par_chunks_mut(ww).enumerate().for_each(|(wy, row)| {
        let Some(taps) = rows.get(wy) else { return };
        for (wx, o) in row.iter_mut().enumerate() {
            *o = taps.iter().fold([0.0; 3], |acc, &(j, k)| {
                let c = tmp.get(j * ww + wx).copied().unwrap_or([0.0; 3]);
                [acc[0] + c[0] * k, acc[1] + c[1] * k, acc[2] + c[2] * k]
            });
        }
    });
    out
}

/// Source taps and weights for `n` destination pixels, each covering `step` source pixels from `start` (`len` source
/// pixels in all): the overlap of each source pixel with the destination pixel's span (at least one pixel wide).
fn area_weights(start: f64, step: f64, n: usize, len: usize) -> Vec<Vec<(usize, f32)>> {
    (0..n)
        .map(|i| {
            let (mut a, mut b) = (start + i as f64 * step, start + (i + 1) as f64 * step);
            if b - a < 1.0 {
                let m = (a + b) / 2.0;
                (a, b) = (m - 0.5, m + 0.5);
            }
            let (a, b) = (a.max(0.0), b.min(len as f64));
            let mut taps = Vec::new();
            let mut k = a.floor().max(0.0) as usize;
            while (k as f64) < b && k < len {
                let o = (b.min(k as f64 + 1.0) - a.max(k as f64)).max(0.0);
                if o > 0.0 {
                    taps.push((k, o as f32));
                }
                k += 1;
            }
            let sum: f32 = taps.iter().map(|t| t.1).sum();
            if sum > 0.0 {
                for t in &mut taps {
                    t.1 /= sum;
                }
            } else {
                taps.push((len.saturating_sub(1).min(a.max(0.0) as usize), 1.0));
            }
            taps
        })
        .collect()
}

// ---------- a clip's own kinds (`FilmKind::CLIP`, `docs/film-effects.md` → *On a clip*)
//
// Worked out for a clip picture's time (`SourceInfo::clip_time`) and drawn after the frame and the marks. A native frontend's
// clip pass draws the same (its `VideoFilmPlan`, `VideoFilmKernel` and `VideoFilmStage`): the numbers here are those.

/// The film round a clip's picture: a print's black base, a negative's orange one, the light through a perforation, what is
/// past the film, and the edge markings' ink on each base (linear sRGB).
const PRINT_BASE: [f32; 3] = [0.012, 0.010, 0.009];
const SURROUND: [f32; 3] = [0.004, 0.004, 0.004];
const PRINT_INK: [f32; 3] = [0.60, 0.50, 0.25];
const NEGATIVE_INK: [f32; 3] = [0.05, 0.02, 0.01];

/// A film gauge's geometry, millimetres: the perforations as the standards have them, the picture as its camera aperture.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Gauge {
    film_w: f64,
    /// The picture's centre across the film from its left edge, its width and its height.
    image_x: f64,
    image_w: f64,
    image_h: f64,
    /// One frame's length along the film.
    pitch: f64,
    /// A perforation's size across and along the film, its corners' radius, and its left edge on the film's left side and on
    /// its right (`None`: one row only).
    perf_w: f64,
    perf_h: f64,
    perf_r: f64,
    perf_left: f64,
    perf_right: Option<f64>,
    /// The perforations' step along the film and the first one's centre from the frame's.
    perf_step: f64,
    perf_phase: f64,
}

impl Gauge {
    fn of(kind: FilmKind) -> Option<Gauge> {
        Some(match kind {
            FilmKind::Gauge8 => Gauge {
                film_w: 8.0,
                image_x: 4.6,
                image_w: 5.79,
                image_h: 4.01,
                pitch: 4.234,
                perf_w: 0.914,
                perf_h: 1.143,
                perf_r: 0.13,
                perf_left: 0.51,
                perf_right: None,
                perf_step: 4.234,
                perf_phase: 2.117,
            },
            FilmKind::Gauge16 => Gauge {
                film_w: 16.0,
                image_x: 8.0,
                image_w: 10.26,
                image_h: 7.49,
                pitch: 7.62,
                perf_w: 1.83,
                perf_h: 1.27,
                perf_r: 0.25,
                perf_left: 0.91,
                perf_right: Some(13.26),
                perf_step: 7.62,
                perf_phase: 3.81,
            },
            FilmKind::Gauge35 => Gauge {
                film_w: 35.0,
                image_x: 17.5,
                image_w: 24.89,
                image_h: 18.67,
                pitch: 19.0,
                perf_w: 2.79,
                perf_h: 1.98,
                perf_r: 0.5,
                perf_left: 2.01,
                perf_right: Some(30.2),
                perf_step: 4.75,
                perf_phase: 2.375,
            },
            FilmKind::Gauge70 => Gauge {
                film_w: 65.0,
                image_x: 32.5,
                image_w: 52.48,
                image_h: 23.01,
                pitch: 23.75,
                perf_w: 2.79,
                perf_h: 1.98,
                perf_r: 0.5,
                perf_left: 2.03,
                perf_right: Some(60.18),
                perf_step: 4.75,
                perf_phase: 0.0,
            },
            _ => return None,
        })
    }
}

/// A gauge as drawn: its geometry, how much of the film shows (the film's width over the picture's, 1.5 at Size 0 .. 0.7 at
/// 100), the base from a print's black (0) to a negative's orange (1), the edge markings' strength, the gate's wear, the first
/// frame's number and how far the picture drifts in the gate (long-edge units, y down).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Format {
    gauge: Gauge,
    zoom: f64,
    base: f64,
    markings: f64,
    wear: f64,
    number: u32,
    drift: [f64; 2],
}

impl Format {
    /// The gauge's picture window in a `w × h` picture, `[x0, y0, x1, y1]` pixels from the top left (past the picture's edges
    /// when the film shows little), and its pixels per millimetre: the film's width is the picture's times `zoom`, centred.
    fn window(&self, w: usize, h: usize) -> ([i64; 4], f64) {
        let g = &self.gauge;
        let scale = w as f64 * self.zoom / g.film_w;
        let (cx, cy) = (w as f64 / 2.0 + (g.image_x - g.film_w / 2.0) * scale, h as f64 / 2.0);
        let (hw, hh) = (g.image_w * scale / 2.0, g.image_h * scale / 2.0);
        ([cx - hw, cy - hh, cx + hw, cy + hh].map(|v| v.round() as i64), scale)
    }
}

/// Halation as drawn: its strength, reach (long-edge units), tint (linear sRGB) and the brightness it starts at.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Halation {
    amount: f64,
    reach: f64,
    tint: [f64; 3],
    threshold: f64,
}

/// A clip's own kinds for one of its pictures, worked out for the picture's time. One of each kind: the top one wins.
#[derive(Clone, Debug, PartialEq)]
struct Clip {
    /// Where the gate's weave puts the picture (long-edge units, y down) and the furthest it can go.
    weave: Option<[f64; 3]>,
    /// The projector's light per colour (flicker), 1 for none.
    gain: [f32; 3],
    halation: Option<Halation>,
    /// A faded print: amount, cast (−1 magenta red .. 1 cyan), lifted blacks (0..1), colour lost (0..1).
    fade: Option<[f32; 4]>,
    /// Bleach bypass: amount and the contrast it adds (0..1).
    bleach: Option<[f32; 2]>,
    /// A breathing vignette: depth and the radius (0 the centre, 1 a corner) it starts at, this picture.
    breathe: Option<[f32; 2]>,
    /// Letterbox: the width over the height kept and the bars' opacity.
    letterbox: Option<[f32; 2]>,
    format: Option<Format>,
}

/// The tints halation's Color runs through: red at −100, orange at 0, yellow at 100.
const HALATION_RED: [f64; 3] = [1.0, 0.12, 0.04];
const HALATION_ORANGE: [f64; 3] = [1.0, 0.3, 0.08];
const HALATION_YELLOW: [f64; 3] = [1.0, 0.55, 0.15];

impl Clip {
    /// `s`'s visible clip kinds at `t` seconds into the clip; `None` when there are none.
    fn new(s: &DevelopSettings, t: f64) -> Option<Clip> {
        if !t.is_finite() {
            return None;
        }
        let mut c = Clip { weave: None, gain: [1.0; 3], halation: None, fade: None, bleach: None, breathe: None, letterbox: None, format: None };
        let mut found = false;
        for l in s.film.layers.iter().take(lightcraft_develop::MAX_FILM_LAYERS) {
            let amount = unit64(l.amount);
            if l.visible && l.kind.is_clip() && amount > 0.0 {
                found = true;
                c.add(l, amount, t);
            }
        }
        found.then_some(c)
    }

    /// Layer `l` (of a clip's kinds, at `amount` 0..1) at `t` seconds.
    fn add(&mut self, l: &lightcraft_develop::FilmLayer, amount: f64, t: f64) {
        let (size, texture, seed) = (unit64(l.size), unit64(l.texture), l.seed);
        let (color, tone) = (signed64(l.color), signed64(l.tone));
        match l.kind {
            FilmKind::Weave => {
                let (reach, rate) = (amount * 0.004, 1.0 + size * 7.0);
                let along = 1.5 * reach * clip_wander(seed ^ 0x9e37_79b9, t, rate, texture);
                self.weave = Some([reach * clip_wander(seed, t, rate, texture), along, 1.5 * reach]);
            }
            FilmKind::Flicker => {
                let rate = 2.0 + size * 14.0;
                let all = amount * 0.5 * clip_wander(seed, t, rate, texture);
                let channel = |salt: u32| (all + color.abs() * amount * 0.3 * clip_wander(seed ^ salt, t, rate, texture)).exp2() as f32;
                self.gain = [channel(0x1111_1111), channel(0x2222_2222), channel(0x3333_3333)];
            }
            FilmKind::Halation => {
                let (to, k) = if color < 0.0 { (HALATION_RED, -color) } else { (HALATION_YELLOW, color) };
                let tint = std::array::from_fn(|j| HALATION_ORANGE[j] + (to[j] - HALATION_ORANGE[j]) * k);
                self.halation = Some(Halation { amount: amount * 1.2, reach: 0.002 + 0.02 * size, tint, threshold: 0.6 + 0.35 * tone });
            }
            FilmKind::Fade => self.fade = Some([amount as f32, color as f32, (tone * 0.5 + 0.5) as f32, texture as f32]),
            FilmKind::Bleach => self.bleach = Some([amount as f32, texture as f32]),
            FilmKind::Breathe => {
                let start = (0.9 - 0.6 * size) * (1.0 + 0.25 * texture * clip_wander(seed, t, 0.8, 0.1));
                self.breathe = Some([(amount * 0.6) as f32, start as f32]);
            }
            FilmKind::Letterbox => self.letterbox = Some([FilmKind::letterbox_ratio(l.size) as f32, amount as f32]),
            kind => {
                let Some(gauge) = Gauge::of(kind) else { return };
                let shown = if l.size.is_finite() { l.size.clamp(0.0, 100.0) / 100.0 } else { 0.5 };
                let zoom = if shown <= 0.5 { 1.5 - shown } else { 1.0 - (shown - 0.5) * 0.6 };
                let drift = 0.0012 * (0.5 + texture);
                let drift = [drift * clip_wander(seed, t, 3.0, 0.3), drift * clip_wander(seed ^ 0x51ed_270b, t, 3.0, 0.3)];
                let (base, markings) = (tone * 0.5 + 0.5, unit64(l.fibres));
                self.format = Some(Format { gauge, zoom, base, markings, wear: texture, number: 10 + seed % 890, drift });
            }
        }
    }

    /// Whether the picture's pass has anything to do (flicker, fade, bleach bypass, vignette, letterbox).
    fn colours(&self) -> bool {
        self.gain != [1.0; 3] || self.fade.is_some() || self.bleach.is_some() || self.breathe.is_some() || self.letterbox.is_some()
    }

    /// Whether a kind reads or moves the whole picture (halation, a gauge, the weave).
    fn needs_whole(&self) -> bool {
        self.halation.is_some() || self.format.is_some() || self.weave.is_some()
    }

    /// The picture's pass on `c` at `(u, v)` pixels of a `full` output (`[w, h]`): flicker, bleach bypass, a faded print, the
    /// breathing vignette and the letterbox's bars.
    fn picture(&self, c: [f32; 3], u: f32, v: f32, full: [f32; 2]) -> [f32; 3] {
        let luma = |c: [f32; 3]| 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
        // (contrast round a middle grey)
        let contrast = |c: [f32; 3], gamma: f32| c.map(|x| 0.18 * (x.max(0.0) / 0.18).powf(gamma));
        let mut c: [f32; 3] = std::array::from_fn(|j| c[j] * self.gain[j]);
        if let Some([amount, more]) = self.bleach {
            c = mix3(c, [luma(c); 3], 0.6 * amount);
            c = contrast(c, 1.0 + amount * (0.25 + 0.5 * more));
        }
        if let Some([k, color, lift, loss]) = self.fade {
            c = mix3(c, [luma(c); 3], 0.6 * k * loss);
            c = contrast(c, 1.0 - 0.3 * k);
            let cast = if color < 0.0 { [1.0, -0.45, 0.15].map(|x| x * -color) } else { [-0.5, 0.15, 0.35].map(|x| x * color) };
            let lift = 0.06 * k * lift;
            c = std::array::from_fn(|j| c[j] * (1.0 + 0.25 * k * cast[j]).max(0.0) * (1.0 - lift) + lift * (0.9 + 0.3 * cast[j]).max(0.0));
        }
        let [fw, fh] = full;
        if let Some([depth, start]) = self.breathe {
            let (qx, qy) = ((u - fw * 0.5) / (fw * 0.5), (v - fh * 0.5) / (fh * 0.5));
            let k = 1.0 - depth * smoothstep(start, start + 0.6, (qx * qx + qy * qy).sqrt() * FRAC_1_SQRT_2);
            c = c.map(|x| x * k);
        }
        if let Some([ratio, opacity]) = self.letterbox {
            let bar = if ratio > fw / fh.max(1.0) {
                v < (fh - fw / ratio) * 0.5 || v > (fh + fw / ratio) * 0.5
            } else {
                u < (fw - fh * ratio) * 0.5 || u > (fw + fh * ratio) * 0.5
            };
            if bar {
                c = c.map(|x| x * (1.0 - opacity));
            }
        }
        c
    }
}

/// Light past `threshold` in `px` (`[w, h]`) blurred out over `sigma` pixels and added back as `add` (the tint at its
/// strength, output RGB): film's halation.
fn halation(px: &mut [[f32; 3]], [w, h]: [usize; 2], sigma: f32, threshold: f32, add: [f32; 3]) {
    let bright: Vec<f32> = px
        .iter()
        .take(w.saturating_mul(h))
        .map(|c| {
            let over = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2] - threshold;
            if over.is_nan() { 0.0 } else { over.clamp(0.0, 64.0) }
        })
        .collect();
    let glow = lightcraft_raster::blur::gaussian(&lightcraft_raster::Image { width: w, height: h, data: bright }, sigma);
    for (c, g) in px.iter_mut().zip(&glow.data) {
        *c = std::array::from_fn(|j| c[j] + g * add[j]);
    }
}

/// The picture laid in the gauge's window, drifting a little in the gate, and in the windows of the frames before and after
/// it (the same picture, as the next frames of a shot are), over black: what the gauge's pass draws the film round. `None`
/// when the window is empty (the gauge is drawn over the picture as it is).
fn gauge_canvas(px: &[[f32; 3]], w: usize, h: usize, f: &Format) -> Option<Vec<[f32; 3]>> {
    let ([x0, y0, x1, y1], scale) = f.window(w, h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let (ww, wh) = ((x1 - x0) as usize, (y1 - y0) as usize);
    let pic = scaled(px, w, h, ww, wh);
    let long = w.max(h) as f64;
    let (dx, dy) = (f.drift[0] * long, f.drift[1] * long);
    let step = f.gauge.pitch * scale;
    // (frames past the picture's edges are not drawn: at most as many as fit, and 8 each way)
    let reach = if step.is_finite() && step >= 1.0 { ((h as f64 / step).ceil() / 2.0).floor() + 1.0 } else { 0.0 };
    let reach = reach.min(8.0);
    let mut out = vec![[0.0f32; 3]; w * h];
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let py = y as f64 + 0.5;
        // (the frame whose window this row may fall in: a window is shorter than the step, so one at most)
        let k = if reach > 0.0 { ((py - y0 as f64) / step).floor().clamp(-reach, reach) } else { 0.0 };
        let ly = py - k * step - y0 as f64;
        if !(0.0..wh as f64).contains(&ly) {
            return;
        }
        for (x, o) in row.iter_mut().enumerate() {
            let lx = x as f64 + 0.5 - x0 as f64;
            if (0.0..ww as f64).contains(&lx) {
                *o = sample(&pic, [ww, wh], [lx - dx - 0.5, ly - dy - 0.5], true);
            }
        }
    });
    Some(out)
}

/// A gauge's numbers for its pass over each pixel, in single precision as the native kernel's, with its colours in the output's RGB.
struct GaugePass {
    /// Pixels per millimetre and the film's centre, pixels.
    s: f32,
    cx: f32,
    cy: f32,
    film_w: f32,
    img_x: f32,
    img_w: f32,
    img_h: f32,
    pitch: f32,
    perf_w: f32,
    perf_h: f32,
    perf_r: f32,
    perf_left: f32,
    /// −1: no right row.
    perf_right: f32,
    perf_step: f32,
    perf_phase: f32,
    marks: f32,
    wear: f32,
    number: f32,
    base: [f32; 3],
    backlight: [f32; 3],
    ink: [f32; 3],
    surround: [f32; 3],
}

impl GaugePass {
    fn new(f: &Format, w: usize, h: usize, film: &Setup) -> GaugePass {
        let g = &f.gauge;
        let base = f.base as f32;
        GaugePass {
            s: (f.window(w, h).1 as f32).max(1e-3),
            cx: w as f32 / 2.0,
            cy: h as f32 / 2.0,
            film_w: g.film_w as f32,
            img_x: g.image_x as f32,
            img_w: g.image_w as f32,
            img_h: g.image_h as f32,
            pitch: g.pitch as f32,
            perf_w: g.perf_w as f32,
            perf_h: g.perf_h as f32,
            perf_r: g.perf_r as f32,
            perf_left: g.perf_left as f32,
            perf_right: g.perf_right.map_or(-1.0, |r| r as f32),
            perf_step: g.perf_step as f32,
            perf_phase: g.perf_phase as f32,
            marks: f.markings as f32,
            wear: f.wear as f32,
            number: f.number as f32,
            base: film.out(mix3(PRINT_BASE, NEGATIVE_BASE, base)),
            backlight: film.out(BACKLIGHT),
            ink: film.out(mix3(PRINT_INK, NEGATIVE_INK, base)),
            surround: film.out(SURROUND),
        }
    }

    /// The film round the picture at `(px, py)` pixels over the canvas's `c`: its base, the perforations' light, the edge
    /// markings, and the window with the gate's soft corners and a little shadow inside its edge.
    fn shade(&self, c: [f32; 3], px: f32, py: f32) -> [f32; 3] {
        // across the film from its left edge and along it from the frame's centre, millimetres
        let fx = (px - self.cx) / self.s + self.film_w * 0.5;
        let fy = (py - self.cy) / self.s;
        let aa = 1.0 / self.s;
        let on_film = smoothstep(-aa, aa, fx) * (1.0 - smoothstep(self.film_w - aa, self.film_w + aa, fx));
        let k = (fy / self.pitch).round();
        let ly = fy - k * self.pitch;
        let pc = fy - self.perf_phase;
        let dy = pc - (pc / self.perf_step).round() * self.perf_step;
        let (hx, hy) = (self.perf_w * 0.5, self.perf_h * 0.5);
        let hole = |left: f32| 1.0 - smoothstep(-aa, aa, rounded_rect(fx - left - hx, dy, hx, hy, self.perf_r));
        let perf = if self.perf_right >= 0.0 { hole(self.perf_left).max(hole(self.perf_right)) } else { hole(self.perf_left) };
        let mut film = mix3(self.base, self.backlight, perf);
        if self.marks > 0.0 {
            film = mix3(film, self.ink, self.marks * self.markings(fx, ly, k));
        }
        let r = self.img_h * (0.02 + 0.08 * self.wear);
        let d = rounded_rect(fx - self.img_x, ly, self.img_w * 0.5, self.img_h * 0.5, r);
        let soft = aa + self.wear * 0.015 * self.img_h;
        let inside = 1.0 - smoothstep(-soft, aa, d);
        let shade = 1.0 - 0.35 * self.wear * smoothstep(-0.08 * self.img_h, 0.0, d);
        mix3(self.surround, mix3(film, c.map(|x| x * shade), inside), on_film)
    }

    /// The edge markings at `fx` across the film, `ly` along frame `k` from its centre: the frame's number and an arrow along
    /// the film in the margin past the right perforations (past the picture on Super 8), 5 × 7 dots.
    fn markings(&self, fx: f32, ly: f32, k: f32) -> f32 {
        let x0 = if self.perf_right >= 0.0 { self.perf_right + self.perf_w } else { self.img_x + self.img_w * 0.5 };
        let margin = self.film_w - x0;
        let cell = margin * 0.6 / 7.0;
        if cell.is_nan() || cell <= 0.0 {
            return 0.0;
        }
        let row = ((fx - (x0 + margin * 0.2)) / cell).floor();
        let along = ly + 12.0 * cell;
        if !(0.0..=6.0).contains(&row) || !(0.0..24.0 * cell).contains(&along) {
            return 0.0;
        }
        let i = (along / (6.0 * cell)).floor() as i32;
        let col = (along / cell).floor() as i32 - i * 6;
        if !(0..=4).contains(&col) {
            return 0.0;
        }
        let n = ((self.number + k).max(0.0) % 1000.0) as u32;
        let glyph = match i {
            3 => GLYPH_ARROW,
            0 => (n / 100) as usize,
            1 => (n / 10 % 10) as usize,
            _ => (n % 10) as usize,
        };
        let bits = GLYPHS.get(glyph).and_then(|rows| rows.get(row as usize)).copied().unwrap_or(0);
        f32::from((bits >> (4 - col)) & 1)
    }
}

/// The gate's weave: the picture in `px` (`[w, h]`) moved by `wv` (long-edge units, y down). A bare picture is enlarged just
/// enough that its edges never show; a gauge's film moves whole over the black it sits on (`framed`).
fn weave(px: &mut [[f32; 3]], [w, h]: [usize; 2], wv: [f64; 3], framed: bool) {
    let long = w.max(h).max(1) as f64;
    let (sx, sy) = (wv[0] * long, wv[1] * long);
    let zoom = if framed { 1.0 } else { 1.0 + 2.0 * wv[2] * long / w.min(h).max(1) as f64 };
    let (cx, cy) = (w as f64 / 2.0, h as f64 / 2.0);
    let src: Vec<[f32; 3]> = px.iter().take(w.saturating_mul(h)).copied().collect();
    px.par_chunks_mut(w.max(1)).enumerate().for_each(|(y, row)| {
        let v = cy + (y as f64 + 0.5 - sy - cy) / zoom;
        for (x, o) in row.iter_mut().enumerate() {
            let u = cx + (x as f64 + 0.5 - sx - cx) / zoom;
            *o = sample(&src, [w, h], [u - 0.5, v - 0.5], !framed);
        }
    });
}

/// `px` (`[w, h]`) at `at` pixels (a pixel's centre at its index), joined linearly; past its edges the nearest edge pixel
/// (`clamp`) or black.
fn sample(px: &[[f32; 3]], [w, h]: [usize; 2], at: [f64; 2], clamp: bool) -> [f32; 3] {
    if w == 0 || h == 0 || !at[0].is_finite() || !at[1].is_finite() {
        return [0.0; 3];
    }
    let (fx, fy) = (at[0].floor(), at[1].floor());
    let (tx, ty) = ((at[0] - fx) as f32, (at[1] - fy) as f32);
    let (wf, hf) = (w as f64, h as f64);
    let get = |x: f64, y: f64| {
        if !clamp && !((0.0..wf).contains(&x) && (0.0..hf).contains(&y)) {
            return [0.0; 3];
        }
        let (x, y) = (x.clamp(0.0, wf - 1.0) as usize, y.clamp(0.0, hf - 1.0) as usize);
        px.get(y * w + x).copied().unwrap_or([0.0; 3])
    };
    mix3(mix3(get(fx, fy), get(fx + 1.0, fy), tx), mix3(get(fx, fy + 1.0), get(fx + 1.0, fy + 1.0), tx), ty)
}

#[cfg(test)]
mod tests;
