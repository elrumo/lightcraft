//! Hot pixels on sensors that don't list their defects.
//!
//! A hot pixel is a single photosite that reads far too bright: a leaky or stuck cell, most visible
//! at high ISO and in dark areas. Demosaicing turns it into a small saturated dot of its colour
//! (red, green or blue), and colour noise reduction can only make that dot fainter, since the photosite
//! is too bright, not just the wrong colour. DNGs list such pixels in their opcodes and Panasonic marks
//! them in the data (both repaired elsewhere); other raws, such as Sony ARWs, carry no list.
//!
//! [`RawImage::suppress_hot_pixels`] finds them in the mosaic, before demosaicing:
//!
//! 1. **Noise model.** On a sparse sample of the image, each photosite is compared with the median of
//!    its same-colour neighbours. The spread of that difference, per brightness, gives the noise
//!    σ(level) as `σ² = a · level + b` (shot noise plus read noise), fitted to the image itself.
//! 2. **Candidates.** A photosite more than [`K_HOT`] σ above *every* same-colour neighbour (the
//!    nearest eight, two photosites away on a Bayer grid, the nearest greens for green).
//! 3. **Real light is kept.** A star, a spark or a specular point lights more than one photosite: its
//!    direct neighbours are raised too. A candidate with at least [`MIN_LIT`] neighbours more than
//!    [`K_SPOT`] σ above their own surroundings is left alone. Hot photosites also come in adjacent
//!    pairs, so a single lit neighbour doesn't count.
//! 4. The rest are replaced by the median of their same-colour neighbours.
//!
//! If more than a share of the photosites would be replaced (by default [`HOT_PIXEL_MAX_SHARE`]; the caller may
//! choose another), the image doesn't fit the model (a synthetic pattern, a star field shot through a pinhole) and
//! nothing is changed. Real light kept in step 3 doesn't count: a dense star field still has its hot pixels removed.

use crate::{RawData, RawImage};
use rayon::prelude::*;

/// A candidate stands more than this many σ above the brightest of its same-colour neighbours (pure noise
/// hardly reaches 4.5 σ above the brightest of eight; measured on two ILCE-7M4 files at ISO 3200 and 25600).
const K_HOT: f32 = 5.0;
/// A direct neighbour this many σ above its own surroundings means the light is real.
const K_SPOT: f32 = 4.0;
/// ...and it takes this many lit neighbours (a hot pair has one).
const MIN_LIT: usize = 2;
/// Every this many rows and columns are sampled for the noise model.
const SAMPLE_STEP: usize = 5;
/// Brightness bins of the noise model (on a square-root scale), and the samples a bin needs.
const BINS: usize = 32;
const MIN_BIN_SAMPLES: usize = 64;
/// Photosites this close to the active area's edge are left alone (their neighbourhood is cut).
const MARGIN: usize = 4;
/// More replaced than this share of the photosites and the result is discarded (unless the caller chooses another).
pub const HOT_PIXEL_MAX_SHARE: f64 = 2e-3;

/// For one position in the CFA pattern: the offsets of the nearest same-colour photosites (at most 8,
/// within two photosites) and of the 8 direct neighbours.
#[derive(Clone)]
struct Phase {
    same: Vec<(isize, isize)>,
    around: [(isize, isize); 8],
}

fn phases(cfa: &crate::Cfa) -> Vec<Phase> {
    let around = [(-1, -1), (0, -1), (1, -1), (-1, 0), (1, 0), (-1, 1), (0, 1), (1, 1)];
    let (pw, ph) = (cfa.width, cfa.height);
    (0..ph)
        .flat_map(|j| (0..pw).map(move |i| (i, j)))
        .map(|(i, j)| {
            // anchored far enough from 0 that i + dx stays positive
            let (x0, y0) = (i + 2 * pw, j + 2 * ph);
            let c = cfa.color_at(x0, y0);
            let mut same: Vec<(isize, isize)> = (-2isize..=2)
                .flat_map(|dy| (-2isize..=2).map(move |dx| (dx, dy)))
                .filter(|&(dx, dy)| (dx, dy) != (0, 0) && cfa.color_at((x0 as isize + dx) as usize, (y0 as isize + dy) as usize) == c)
                .collect();
            same.sort_by_key(|&(dx, dy)| dx * dx + dy * dy);
            same.truncate(8);
            Phase { same, around }
        })
        .collect()
}

/// The noise σ at a brightness (in raw counts above black): `sqrt(a · level + b)`.
#[derive(Clone, Copy, Debug)]
struct Noise {
    a: f32,
    b: f32,
}

impl Noise {
    fn sigma(&self, level: f32) -> f32 {
        (self.a * level.max(0.0) + self.b).max(1.0).sqrt()
    }
}

/// The median, by selection rather than a sort: the noise model takes it of bins of 100 000 deviations and more.
/// Eight values (a photosite's same-colour neighbours) go through [`median8`] instead, which gives the same.
fn median(v: &mut [f32]) -> f32 {
    if let Ok(eight) = <&[f32; 8]>::try_from(&*v) {
        return median8(*eight);
    }
    median_by_selection(v)
}

fn median_by_selection(v: &mut [f32]) -> f32 {
    let n = v.len();
    if n == 0 {
        return 0.0;
    }
    let (lower, mid, _) = v.select_nth_unstable_by(n / 2, f32::total_cmp);
    let mid = *mid;
    if n % 2 == 1 {
        return mid;
    }
    // (what a sort puts just before the middle: the largest of the lower part)
    let below = lower.iter().copied().max_by(f32::total_cmp).unwrap_or(mid);
    0.5 * (below + mid)
}

/// A sorting network for eight (19 compare-exchanges in 6 layers).
const NET8: [(usize, usize); 19] = [
    (0, 2),
    (1, 3),
    (4, 6),
    (5, 7),
    (0, 4),
    (1, 5),
    (2, 6),
    (3, 7),
    (0, 1),
    (2, 3),
    (4, 5),
    (6, 7),
    (2, 4),
    (3, 5),
    (1, 4),
    (3, 6),
    (1, 2),
    (3, 4),
    (5, 6),
];

/// [`median_by_selection`] of eight values, bit for bit, with no branches: the values sorted by [`NET8`] in
/// `f32::total_cmp`'s order (as the integers that function compares), the mean of the fourth and fifth. The noise
/// model takes one per sampled photosite, which with the selection's insertion sort was most of its time.
fn median8(v: [f32; 8]) -> f32 {
    // total_cmp's key; applied twice it gives the bits back
    let key = |b: i32| b ^ ((((b >> 31) as u32) >> 1) as i32);
    let mut k = v.map(|f| key(f.to_bits() as i32));
    for (i, j) in NET8 {
        let (a, b) = (k[i], k[j]);
        k[i] = a.min(b);
        k[j] = a.max(b);
    }
    let back = |b: i32| f32::from_bits(key(b) as u32);
    0.5 * (back(k[3]) + back(k[4]))
}

/// The sample view the passes work on: the u16 mosaic, its width, the active area, the CFA phases.
struct View<'a> {
    d: &'a [u16],
    w: usize,
    pw: usize,
    ph: usize,
    phases: &'a [Phase],
}

impl View<'_> {
    /// Value at full-image `(x, y)`; callers keep `(x, y)` inside the image.
    #[inline]
    fn at(&self, x: isize, y: isize) -> f32 {
        self.d[y as usize * self.w + x as usize] as f32
    }
    #[inline]
    fn phase(&self, x: usize, y: usize) -> &Phase {
        &self.phases[(y % self.ph) * self.pw + (x % self.pw)]
    }
    /// The same-colour neighbours' values around `(x, y)` into `buf`, and their maximum.
    #[inline]
    fn neighbours(&self, x: usize, y: usize, buf: &mut Vec<f32>) -> f32 {
        buf.clear();
        let mut max = f32::MIN;
        for &(dx, dy) in &self.phase(x, y).same {
            let v = self.at(x as isize + dx, y as isize + dy);
            max = max.max(v);
            buf.push(v);
        }
        max
    }
    /// The `n` photosites of row `y` from column `x` on, if they are all in the mosaic.
    fn run(&self, x: isize, y: isize, n: usize) -> Option<&[u16]> {
        let start = usize::try_from(y.checked_mul(self.w as isize)?.checked_add(x)?).ok()?;
        self.d.get(start..start.checked_add(n)?)
    }
    /// Every phase's same-colour neighbours as offsets in the mosaic, in the order of `phases`.
    fn near(&self) -> Vec<Near> {
        self.phases
            .iter()
            .map(|p| {
                let mut off = [0isize; 8];
                for (o, &(dx, dy)) in off.iter_mut().zip(&p.same) {
                    *o = dy * self.w as isize + dx;
                }
                Near { off, n: p.same.len().min(8) }
            })
            .collect()
    }
    /// The values [`Self::neighbours`] gives, in the same order, for the photosite at index `i` (`y · w + x`)
    /// whose phase is `near`.
    #[inline]
    fn near_values<'b>(&self, near: &Near, i: usize, buf: &'b mut [f32; 8]) -> &'b mut [f32] {
        for (b, &o) in buf.iter_mut().zip(&near.off[..near.n]) {
            *b = self.d[i.wrapping_add_signed(o)] as f32;
        }
        &mut buf[..near.n]
    }
}

/// One phase's same-colour neighbours as offsets in the mosaic (`dy · w + dx`, at most 8), for the passes
/// that visit every photosite: no modulo per photosite and no list to fill.
#[derive(Clone, Copy)]
struct Near {
    off: [isize; 8],
    n: usize,
}

impl RawImage {
    /// Replace isolated hot photosites by the median of their same-colour neighbours (see the module docs).
    /// Returns how many were replaced. Only single-plane integer CFA data is examined.
    pub fn suppress_hot_pixels(&mut self) -> usize {
        self.suppress_hot_pixels_with(HOT_PIXEL_MAX_SHARE)
    }

    /// [`Self::suppress_hot_pixels`], giving up when more than `max_share` of the photosites (0..1) would be replaced.
    pub fn suppress_hot_pixels_with(&mut self, max_share: f64) -> usize {
        let Some(cfa) = self.cfa.clone() else { return 0 };
        let (w, h, a) = (self.width, self.height, self.active_area);
        let black = self.black.mean();
        let RawData::U16(d) = &mut self.data else { return 0 };
        if self.cpp != 1
            || !crate::cfa_valid(&cfa)
            || w.checked_mul(h) != Some(d.len())
            || a.width < 4 * MARGIN
            || a.height < 4 * MARGIN
            || a.x + a.width > w
            || a.y + a.height > h
            || !black.is_finite()
        {
            return 0;
        }
        let phases = phases(&cfa);
        if phases.iter().any(|p| p.same.len() < 4) {
            return 0;
        }
        let (x0, x1, y0, y1) = (a.x + MARGIN, a.x + a.width - MARGIN, a.y + MARGIN, a.y + a.height - MARGIN);
        let range = (self.white.iter().copied().fold(0.0f32, f32::max) - black).max(1.0);
        let fixes = {
            let v = View { d: d.as_slice(), w, pw: cfa.width, ph: cfa.height, phases: &phases };
            let Some(noise) = noise_model(&v, (x0, x1, y0, y1), black, range) else { return 0 };
            let candidates = candidates(&v, (x0, x1, y0, y1), black, noise);
            let mut buf = Vec::with_capacity(8);
            let n_cand = candidates.len();
            let kept: Vec<_> = candidates.into_iter().filter(|&(x, y, _)| !lit_around(&v, x, y, black, noise, &mut buf)).collect();
            // (real light kept above doesn't count against the limit)
            let sites = (x1 - x0) * (y1 - y0);
            let limit = max_share * sites as f64;
            if limit.is_nan() || kept.len() as f64 > limit {
                return 0;
            }
            if std::env::var_os("LIGHTCRAFT_PROFILE").is_some() {
                eprintln!(
                    "  hot pixels: noise σ² = {:.3}·L + {:.1} (σ at 0: {:.1}, at 1 %: {:.1}), {n_cand} candidates, {} real light",
                    noise.a,
                    noise.b,
                    noise.sigma(0.0),
                    noise.sigma(0.01 * range),
                    n_cand - kept.len()
                );
                // the strongest excesses below the threshold, to see how far the dots are
                let mut hist = [0usize; 12];
                let mut buf2 = Vec::with_capacity(8);
                for y in (y0..y1).step_by(1) {
                    for x in x0..x1 {
                        let s = v.at(x as isize, y as isize);
                        let max = v.neighbours(x, y, &mut buf2);
                        if s <= max {
                            continue;
                        }
                        let m = median(&mut buf2);
                        let k = ((s - max) / noise.sigma(m - black)) as usize;
                        hist[k.min(11)] += 1;
                    }
                }
                eprintln!("  hot pixels: photosites by (s - max neighbour) / σ, 0..11+: {hist:?}");
                // very bright photosites in dark surroundings, whatever the verdict
                let mut bright = 0;
                let mut buf4 = Vec::with_capacity(8);
                for y in y0..y1 {
                    for x in x0..x1 {
                        let s = v.at(x as isize, y as isize) - black;
                        if s < 1500.0 {
                            continue;
                        }
                        v.neighbours(x, y, &mut buf4);
                        let m = median(&mut buf4) - black;
                        if m > 300.0 {
                            continue;
                        }
                        bright += 1;
                        if bright <= 4 {
                            eprintln!(
                                "  bright at ({x}, {y}), colour {}, s {s:.0}, median {m:.0}, lit {}:",
                                cfa.color_at(x, y),
                                lit_around(&v, x, y, black, noise, &mut buf4)
                            );
                            for dy in -3isize..=3 {
                                let row: Vec<String> =
                                    (-3isize..=3).map(|dx| format!("{:6.0}", v.at(x as isize + dx, y as isize + dy) - black)).collect();
                                eprintln!("    {}", row.join(" "));
                            }
                        }
                    }
                }
                eprintln!("  bright photosites in dark surroundings: {bright}");
                // a few candidates rejected as real light: their 5 × 5 neighbourhood above black
                let mut shown = 0;
                let mut buf3 = Vec::with_capacity(8);
                for y in y0..y1 {
                    for x in x0..x1 {
                        if shown >= 6 {
                            break;
                        }
                        let s = v.at(x as isize, y as isize);
                        let max = v.neighbours(x, y, &mut buf3);
                        if s <= max {
                            continue;
                        }
                        let m = median(&mut buf3);
                        if s - max > 8.0 * noise.sigma(m - black) && lit_around(&v, x, y, black, noise, &mut buf3) {
                            shown += 1;
                            eprintln!("  rejected at ({x}, {y}), colour {}:", cfa.color_at(x, y));
                            for dy in -2isize..=2 {
                                let row: Vec<String> =
                                    (-2isize..=2).map(|dx| format!("{:6.0}", v.at(x as isize + dx, y as isize + dy) - black)).collect();
                                eprintln!("    {}", row.join(" "));
                            }
                        }
                    }
                }
            }
            kept
        };
        for &(x, y, r) in &fixes {
            d[y * w + x] = r;
        }
        fixes.len()
    }
}

/// Fit `σ² = a · level + b` to the spread of (photosite − median of its same-colour neighbours) on a sample.
fn noise_model(v: &View<'_>, (x0, x1, y0, y1): (usize, usize, usize, usize), black: f32, range: f32) -> Option<Noise> {
    let bin_of = |level: f32| (((level.max(0.0) / range).sqrt() * BINS as f32) as usize).min(BINS - 1);
    let rows: Vec<usize> = (y0..y1).step_by(SAMPLE_STEP).collect();
    let near = v.near();
    let per_row: Vec<Vec<(usize, f32, f32)>> = rows
        .par_iter()
        .map(|&y| {
            let mut buf = [0f32; 8];
            let row = &near[(y % v.ph) * v.pw..][..v.pw];
            (x0..x1)
                .step_by(SAMPLE_STEP)
                .map(|x| {
                    let m = median(v.near_values(&row[x % v.pw], y * v.w + x, &mut buf));
                    let level = m - black;
                    (bin_of(level), level, (v.at(x as isize, y as isize) - m).abs())
                })
                .collect()
        })
        .collect();
    let mut bins: Vec<(Vec<f32>, f64, usize)> = vec![(Vec::new(), 0.0, 0); BINS];
    for (b, level, dev) in per_row.into_iter().flatten() {
        bins[b].0.push(dev);
        bins[b].1 += level as f64;
        bins[b].2 += 1;
    }
    // per bin: mean level and σ from the median absolute deviation (robust to the hot pixels themselves)
    let pts: Vec<(f64, f64, f64)> = bins
        .into_iter()
        .filter(|(dev, _, n)| *n >= MIN_BIN_SAMPLES && !dev.is_empty())
        .map(|(mut dev, sum, n)| {
            let s = 1.4826 * median(&mut dev) as f64;
            (sum / n as f64, s * s, n as f64)
        })
        .collect();
    if pts.is_empty() {
        return None;
    }
    // weighted least squares for σ² = a·L + b, both kept ≥ 0
    let (sw, sl, sv) = pts.iter().fold((0.0, 0.0, 0.0), |(w, l, s), &(lv, var, n)| (w + n, l + n * lv, s + n * var));
    let (ml, mv) = (sl / sw, sv / sw);
    let (cov, varl) = pts.iter().fold((0.0, 0.0), |(c, vl), &(lv, var, n)| (c + n * (lv - ml) * (var - mv), vl + n * (lv - ml) * (lv - ml)));
    let a = if varl > 0.0 { (cov / varl).max(0.0) } else { 0.0 };
    let b = (mv - a * ml).max(0.0);
    (a.is_finite() && b.is_finite()).then_some(Noise { a: a as f32, b: b as f32 })
}

/// Photosites far above every same-colour neighbour, with the value to replace them by.
///
/// σ never falls as the level rises, and the median is at least the smallest neighbour: a photosite no more than
/// [`K_HOT`] σ(smallest) above the brightest can't pass the test below, so its median (a sort, for one site in nine
/// in plain noise) isn't taken. That was most of the time a thumbnail of a raw without a usable preview took (HB-512).
///
/// The smallest and largest neighbours are taken a whole row at a time, in integers (exact, and in the same order
/// as their values), so the compiler vectorises it: for each phase of the row, the eight neighbour runs are folded
/// over every photosite, and the photosites of that phase keep theirs (HB-936).
fn candidates(v: &View<'_>, (x0, x1, y0, y1): (usize, usize, usize, usize), black: f32, noise: Noise) -> Vec<(usize, usize, u16)> {
    // each phase's same-colour neighbours, made eight by repeating the first (a repeat changes neither the smallest
    // nor the largest; a phase with none, which the caller turns away, compares a photosite with itself: no candidate)
    let sets: Vec<[(isize, isize); 8]> =
        v.phases.iter().map(|p| std::array::from_fn(|k| p.same.get(k).or(p.same.first()).copied().unwrap_or((0, 0)))).collect();
    let n = x1.saturating_sub(x0);
    // each photosite's column in the CFA pattern
    let phase_of: Vec<usize> = (x0..x1).map(|x| x % v.pw.max(1)).collect();
    let near = v.near();
    (y0..y1)
        .into_par_iter()
        .flat_map_iter(|y| {
            let mut buf = [0f32; 8];
            let mut out = Vec::new();
            // (a photosite no phase reached keeps a largest neighbour no value exceeds: no candidate)
            let (mut lo, mut hi) = (vec![0u16; n], vec![u16::MAX; n]);
            let (mut mn, mut mx) = (vec![0u16; n], vec![0u16; n]);
            for c in 0..v.pw {
                let Some(set) = sets.get((y % v.ph.max(1)) * v.pw + c) else { return out };
                let mut first = true;
                for &(dx, dy) in set {
                    let Some(r) = v.run(x0 as isize + dx, y as isize + dy, n) else { return out };
                    if first {
                        mn.copy_from_slice(r);
                        mx.copy_from_slice(r);
                        first = false;
                    } else {
                        for ((a, b), &s) in mn.iter_mut().zip(mx.iter_mut()).zip(r) {
                            *a = (*a).min(s);
                            *b = (*b).max(s);
                        }
                    }
                }
                for (((l, h), (&a, &b)), &p) in lo.iter_mut().zip(hi.iter_mut()).zip(mn.iter().zip(&mx)).zip(&phase_of) {
                    if p == c {
                        *l = a;
                        *h = b;
                    }
                }
            }
            let Some(row) = v.run(x0 as isize, y as isize, n) else { return out };
            for (x, ((&s, &min), &max)) in (x0..).zip(row.iter().zip(&lo).zip(&hi)) {
                if s <= max {
                    continue;
                }
                let (s, min, max) = (f32::from(s), f32::from(min), f32::from(max));
                if s - max <= K_HOT * noise.sigma(min - black) {
                    continue;
                }
                let Some(nb) = near.get((y % v.ph.max(1)) * v.pw + x % v.pw.max(1)) else { continue };
                let m = median(v.near_values(nb, y * v.w + x, &mut buf));
                if s - max > K_HOT * noise.sigma(m - black) {
                    out.push((x, y, m.round().clamp(0.0, u16::MAX as f32) as u16));
                }
            }
            out
        })
        .collect()
}

/// Are at least [`MIN_LIT`] direct neighbours of `(x, y)` clearly above their own same-colour surroundings
/// (real light)? A single one is not enough: hot photosites also come in adjacent pairs.
fn lit_around(v: &View<'_>, x: usize, y: usize, black: f32, noise: Noise, buf: &mut Vec<f32>) -> bool {
    v.phase(x, y)
        .around
        .iter()
        .filter(|&&(dx, dy)| {
            let (nx, ny) = ((x as isize + dx) as usize, (y as isize + dy) as usize);
            let s = v.at(nx as isize, ny as isize);
            v.neighbours(nx, ny, buf);
            let m = median(buf);
            s - m > K_SPOT * noise.sigma(m - black)
        })
        .count()
        >= MIN_LIT
}

#[cfg(test)]
mod tests {
    use crate::*;

    /// A `w × h` RGGB mosaic, black 512, white 16383, flat grey 2000 counts above black with
    /// deterministic noise of about σ ≈ 30 counts.
    fn mosaic(w: usize, h: usize) -> RawImage {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut noise = || {
            // sum of 4 uniforms, about N(0, 1)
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
        let data = (0..w * h).map(|_| (512.0 + 2000.0 + 30.0 * noise()).round() as u16).collect();
        RawImage {
            format: RawFormat::Arw,
            width: w,
            height: h,
            cpp: 1,
            data: RawData::U16(data),
            cfa: Cfa::bayer("RGGB"),
            bits: 14,
            black: BlackLevel::uniform(512.0),
            white: vec![16383.0],
            active_area: Rect::new(0, 0, w, h),
            crop: Rect::new(0, 0, w, h),
            orientation: Orientation::Normal,
            color: ColorData::default(),
            wb_multipliers: None,
            linearized: false,
            opcodes: OpcodeLists::default(),
            lens_metadata: Default::default(),
            pixel_aspect: 1.0,
            metadata: Metadata::default(),
        }
    }

    fn get(r: &RawImage, x: usize, y: usize) -> u16 {
        match &r.data {
            RawData::U16(d) => d[y * r.width + x],
            RawData::F32(_) => 0,
        }
    }

    fn set(r: &mut RawImage, x: usize, y: usize, v: u16) {
        let w = r.width;
        if let RawData::U16(d) = &mut r.data {
            d[y * w + x] = v;
        }
    }

    #[test]
    fn flat_noise_is_left_alone() {
        let mut r = mosaic(256, 256);
        let before = r.data.clone();
        assert_eq!(r.suppress_hot_pixels(), 0);
        assert_eq!(r.data, before);
    }

    #[test]
    fn single_hot_photosites_of_each_colour_are_replaced() {
        let mut r = mosaic(256, 256);
        // red (even, even), green (odd, even), blue (odd, odd)
        for &(x, y) in &[(100, 100), (101, 60), (151, 151)] {
            set(&mut r, x, y, 9000);
        }
        assert_eq!(r.suppress_hot_pixels(), 3);
        for &(x, y) in &[(100, 100), (101, 60), (151, 151)] {
            let v = get(&r, x, y) as f32;
            assert!((v - 2512.0).abs() < 120.0, "({x}, {y}) = {v}");
        }
    }

    #[test]
    fn an_adjacent_hot_pair_is_replaced() {
        let mut r = mosaic(256, 256);
        set(&mut r, 80, 80, 9000);
        set(&mut r, 80, 81, 8000);
        assert_eq!(r.suppress_hot_pixels(), 2);
        assert!(get(&r, 80, 80) < 2700 && get(&r, 80, 81) < 2700);
    }

    #[test]
    fn a_small_star_is_kept() {
        let mut r = mosaic(256, 256);
        // a point of light over a 3 × 3 block: brightest in the middle, its neighbours lit too
        for dy in -1i32..=1 {
            for dx in -1i32..=1 {
                let v = if dx == 0 && dy == 0 { 12000 } else { 5000 };
                set(&mut r, (120 + dx) as usize, (90 + dy) as usize, v);
            }
        }
        let before = r.data.clone();
        assert_eq!(r.suppress_hot_pixels(), 0);
        assert_eq!(r.data, before);
    }

    #[test]
    fn a_hot_photosite_in_a_dark_area_is_replaced() {
        let mut r = mosaic(256, 256);
        // a dark patch near black (noise is then read noise, smaller)
        for y in 32..96 {
            for x in 32..96 {
                set(&mut r, x, y, 512 + 20 + ((x * 7 + y * 13) % 11) as u16);
            }
        }
        set(&mut r, 64, 64, 1500);
        assert_eq!(r.suppress_hot_pixels(), 1);
        assert!(get(&r, 64, 64) < 600);
    }

    #[test]
    fn a_dense_star_field_keeps_its_stars_and_loses_its_hot_pixels() {
        let mut r = mosaic(256, 256);
        // 225 small stars: more candidates than 0.2 % of the photosites, every one of them real light
        for sy in 0..15 {
            for sx in 0..15 {
                let (cx, cy) = (16 + 16 * sx, 16 + 16 * sy);
                for dy in -1i32..=1 {
                    for dx in -1i32..=1 {
                        let v = if dx == 0 && dy == 0 { 12000 } else { 5000 };
                        set(&mut r, (cx + dx) as usize, (cy + dy) as usize, v);
                    }
                }
            }
        }
        let hot = [(24, 24), (105, 72), (201, 153)];
        for &(x, y) in &hot {
            set(&mut r, x, y, 9000);
        }
        assert_eq!(r.suppress_hot_pixels(), 3);
        for &(x, y) in &hot {
            assert!(get(&r, x, y) < 2700, "({x}, {y}) = {}", get(&r, x, y));
        }
        assert_eq!(get(&r, 16, 16), 12000, "a star is left alone");
    }

    #[test]
    fn the_limit_is_the_callers() {
        let mut r = mosaic(256, 256);
        let hot = [(40, 40), (101, 60), (151, 151), (200, 30)];
        for &(x, y) in &hot {
            set(&mut r, x, y, 9000);
        }
        let before = r.data.clone();
        // 4 of 248 × 248 photosites: above a limit of 0.005 %, within 0.01 %
        assert_eq!(r.suppress_hot_pixels_with(5e-5), 0);
        assert_eq!(r.data, before);
        assert_eq!(r.suppress_hot_pixels_with(1e-4), 4);
        assert_eq!(r.clone().suppress_hot_pixels_with(f64::NAN), 0, "a limit that is not a number replaces nothing");
    }

    // The scan skips the median where the smallest neighbour already rules a photosite out (HB-512): it must find
    // exactly what taking the median at every photosite finds, with the fitted noise and with a floor-level one.
    // The network's median of eight is the selection's, bit for bit: on every 0-1 input (which proves the network
    // sorts), and on values with ties, zeros of both signs, infinities and NaNs.
    #[test]
    fn the_median_of_eight_matches_the_selection() {
        for bits in 0u32..256 {
            let v: [f32; 8] = std::array::from_fn(|k| (bits >> k & 1) as f32);
            let mut sorted = v.map(|f| f.to_bits() as i32);
            for (i, j) in super::NET8 {
                let (a, b) = (sorted[i], sorted[j]);
                sorted[i] = a.min(b);
                sorted[j] = a.max(b);
            }
            assert!(sorted.is_sorted(), "{bits:08b} -> {sorted:?}");
        }
        let special = [0.0, -0.0, 1.0, -1.0, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, -f32::NAN, f32::MIN_POSITIVE, 2512.0];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..20_000 {
            let v: [f32; 8] = std::array::from_fn(|_| {
                let r = next();
                match round % 3 {
                    0 => (r % 16) as f32,
                    1 => special[(r % special.len() as u64) as usize],
                    _ => f32::from_bits(r as u32),
                }
            });
            let want = super::median_by_selection(&mut v.clone());
            assert_eq!(super::median8(v).to_bits(), want.to_bits(), "{v:?}");
        }
    }

    #[test]
    fn the_candidate_scan_finds_what_a_median_everywhere_finds() {
        for cfa in [Cfa::bayer("RGGB"), Some(Cfa::xtrans())] {
            the_candidate_scan_finds_what_a_median_everywhere_finds_on(cfa);
        }
    }

    fn the_candidate_scan_finds_what_a_median_everywhere_finds_on(cfa: Option<Cfa>) {
        let mut r = mosaic(256, 256);
        r.cfa = cfa;
        for &(x, y) in &[(100, 100), (101, 60), (151, 151), (40, 200), (41, 201)] {
            set(&mut r, x, y, 9000);
        }
        for y in 32..96 {
            for x in 32..96 {
                set(&mut r, x, y, 512 + 20 + ((x * 7 + y * 13) % 11) as u16);
            }
        }
        set(&mut r, 64, 64, 1500);
        for y in 150..250 {
            for x in 100..200 {
                set(&mut r, x, y, (600 + (x - 100) * 140 + (x * 31 + y * 17) % 97) as u16);
            }
        }
        let cfa = r.cfa.clone().unwrap();
        let phases = super::phases(&cfa);
        let RawData::U16(d) = &r.data else { panic!("u16 mosaic") };
        let v = super::View { d, w: r.width, pw: cfa.width, ph: cfa.height, phases: &phases };
        let (area, black) = ((4, 252, 4, 252), 512.0);
        let fitted = super::noise_model(&v, area, black, 16383.0 - black).unwrap();
        for noise in [fitted, super::Noise { a: 0.0, b: 0.0 }] {
            let mut want = Vec::new();
            let mut buf = Vec::new();
            for y in area.2..area.3 {
                for x in area.0..area.1 {
                    let s = v.at(x as isize, y as isize);
                    let max = v.neighbours(x, y, &mut buf);
                    let m = super::median(&mut buf);
                    if s > max && s - max > super::K_HOT * noise.sigma(m - black) {
                        want.push((x, y, m.round().clamp(0.0, u16::MAX as f32) as u16));
                    }
                }
            }
            assert!(want.len() >= 4, "{noise:?}: {} candidates", want.len());
            assert_eq!(super::candidates(&v, area, black, noise), want, "{noise:?}, {}x{} pattern", cfa.width, cfa.height);
        }
    }

    #[test]
    fn too_many_candidates_change_nothing() {
        let mut r = mosaic(128, 128);
        for y in (8..120).step_by(4) {
            for x in (8..120).step_by(4) {
                set(&mut r, x, y, 12000);
            }
        }
        let before = r.data.clone();
        assert_eq!(r.suppress_hot_pixels(), 0);
        assert_eq!(r.data, before);
    }

    /// The candidates skip sorting a photosite's neighbours when it can't pass with the dimmest of them as its
    /// median. With shot noise (σ rising with level) and photosites on an edge between a dark and a bright area,
    /// that shortcut must find exactly the candidates of the full test on every photosite.
    #[test]
    fn candidates_match_the_full_test_across_an_edge() {
        let (w, h, black) = (128usize, 128usize, 512.0f32);
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut noise = || {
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
        // dark left, bright right, shot noise σ² = 4 · level + 100
        let mut data: Vec<u16> = (0..w * h)
            .map(|i| {
                let level = if i % w < w / 2 { 400.0 } else { 9000.0 };
                (black + level + (4.0 * level + 100.0).sqrt() * noise()).round() as u16
            })
            .collect();
        // photosites on both sides of the edge, from slightly to far above their brightest neighbours
        for (k, y) in (8..120).step_by(3).enumerate() {
            let x = w / 2 - 2 + k % 4;
            data[y * w + x] = (black + 9000.0 + 60.0 * (k % 9) as f32 + 150.0) as u16;
        }
        let d = &data;
        let cfa = Cfa::bayer("RGGB").unwrap();
        let phases = super::phases(&cfa);
        let v = super::View { d, w, pw: cfa.width, ph: cfa.height, phases: &phases };
        let area = (super::MARGIN, w - super::MARGIN, super::MARGIN, h - super::MARGIN);
        let noise = super::noise_model(&v, area, black, 16383.0 - black).unwrap();
        assert!(noise.sigma(9000.0) > 2.0 * noise.sigma(400.0), "the fit sees shot noise: {noise:?}");
        let full = full_test(&v, area, black, noise);
        assert!(full.len() >= 10, "the edge has candidates to find: {}", full.len());
        assert_eq!(super::candidates(&v, area, black, noise), full);
    }

    /// The candidate test written out plainly, on every photosite of `area`: what [`super::candidates`] must find.
    fn full_test(v: &super::View<'_>, area: (usize, usize, usize, usize), black: f32, noise: super::Noise) -> Vec<(usize, usize, u16)> {
        let mut buf = Vec::new();
        let mut full = Vec::new();
        for y in area.2..area.3 {
            for x in area.0..area.1 {
                let s = v.at(x as isize, y as isize);
                let max = v.neighbours(x, y, &mut buf);
                let m = super::median(&mut buf);
                if s > max && s - max > super::K_HOT * noise.sigma(m - black) {
                    full.push((x, y, m.round().clamp(0.0, u16::MAX as f32) as u16));
                }
            }
        }
        full
    }

    fn patterns() -> Vec<Cfa> {
        ["RGGB", "BGGR", "GRBG", "GBRG"].into_iter().filter_map(Cfa::bayer).chain([Cfa::xtrans()]).collect()
    }

    /// The scans read the same-colour neighbours through offsets in the mosaic, a row's phases in turn: they must
    /// be the neighbours of the phase table, in its order, at every photosite, for every pattern and row width.
    #[test]
    fn offsets_reach_the_neighbours_of_the_phase_table() {
        for (w, h) in [(37usize, 29usize), (36, 30)] {
            // every value different, so that a neighbour read in the wrong place or order shows
            let d: Vec<u16> = (0..w * h).map(|i| (i * 7919 % 65521) as u16).collect();
            for cfa in patterns() {
                let phases = super::phases(&cfa);
                let v = super::View { d: &d, w, pw: cfa.width, ph: cfa.height, phases: &phases };
                let near = v.near();
                let (mut want, mut buf) = (Vec::new(), [0f32; 8]);
                for y in 2..h - 2 {
                    for x in 2..w - 2 {
                        v.neighbours(x, y, &mut want);
                        let row = &near[(y % v.ph) * v.pw..][..v.pw];
                        let got = v.near_values(&row[x % v.pw], y * w + x, &mut buf);
                        assert_eq!(got, want.as_slice(), "{}x{} pattern at ({x}, {y})", cfa.width, cfa.height);
                    }
                }
            }
        }
    }

    /// On every pattern, with shot noise, clipped highlights, a black floor, hot photosites up to the largest count
    /// and photosites exactly as bright as their brightest neighbour, over areas that start on every phase, the
    /// candidates are those of the full test.
    #[test]
    fn candidates_match_the_full_test_for_every_pattern() {
        let (w, h, black, white) = (160usize, 136usize, 512.0f32, 16383.0f32);
        let mut seed = 0x6a09_e667_f3bc_c908u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut gauss = || (0..4).map(|_| (next() >> 11) as f32 / (1u64 << 53) as f32 - 0.5).sum::<f32>() * 1.732;
        let base: Vec<u16> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                // three levels across, a clipped patch and a patch at black
                let level = if (100..130).contains(&x) && (20..50).contains(&y) {
                    white
                } else if (20..50).contains(&x) && (80..110).contains(&y) {
                    0.0
                } else {
                    [300.0, 2500.0, 9000.0][x * 3 / w]
                };
                (black + level + (4.0 * level + 100.0).sqrt() * gauss()).round().clamp(0.0, white) as u16
            })
            .collect();
        for cfa in patterns() {
            let mut d = base.clone();
            // hot photosites, some at the largest count
            for k in 0..200usize {
                let (x, y) = (8 + (next() as usize) % (w - 16), 8 + (next() as usize) % (h - 16));
                d[y * w + x] = if k % 10 == 0 { u16::MAX } else { (black + 9000.0 + 400.0 * (k % 13) as f32) as u16 };
            }
            let phases = super::phases(&cfa);
            // ties: a photosite exactly as bright as its brightest same-colour neighbour is no candidate
            for k in 0..40usize {
                let (x, y) = (8 + 4 * (k % 30), 10 + 4 * (k / 30) * 7);
                let p = &phases[(y % cfa.height) * cfa.width + x % cfa.width];
                let top = p.same.iter().map(|&(dx, dy)| d[(y as isize + dy) as usize * w + (x as isize + dx) as usize]).max().unwrap_or(0);
                d[y * w + x] = top;
            }
            let v = super::View { d: &d, w, pw: cfa.width, ph: cfa.height, phases: &phases };
            let area0 = (super::MARGIN, w - super::MARGIN, super::MARGIN, h - super::MARGIN);
            let noise = super::noise_model(&v, area0, black, white - black).unwrap();
            for (ox, oy) in [(0, 0), (1, 1), (3, 2), (5, 7)] {
                let area = (area0.0 + ox, area0.1 - 1, area0.2 + oy, area0.3 - 2);
                let full = full_test(&v, area, black, noise);
                assert!(full.len() >= 20, "{}x{}: candidates to find: {}", cfa.width, cfa.height, full.len());
                assert_eq!(super::candidates(&v, area, black, noise), full, "{}x{} pattern, area from ({ox}, {oy})", cfa.width, cfa.height);
            }
        }
    }
}
