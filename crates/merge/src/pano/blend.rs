//! Multi-band blending (P. J. Burt & E. H. Adelson, "A Multiresolution Spline With Application to
//! Image Mosaics", ACM ToG 1983), as used by Brown & Lowe: each image's Laplacian pyramid is
//! blended with the Gaussian pyramid of its (binary) seam mask, so low frequencies blend over wide
//! regions and high frequencies over narrow ones. Blending happens in log space, which turns
//! residual exposure differences into additive offsets the coarse bands smooth away.
//!
//! Images arrive as tiles placed on a canvas padded to a multiple of 2^levels; tile origins are
//! multiples of 2^levels so every pyramid level of a tile lines up with the canvas pyramid.

use half::f16;
use rayon::prelude::*;

/// A planar-interleaved float buffer with `c` channels.
#[derive(Clone, Debug, PartialEq)]
pub struct Buf {
    pub w: usize,
    pub h: usize,
    pub c: usize,
    pub data: Vec<f32>,
}

impl Buf {
    pub fn new(w: usize, h: usize, c: usize) -> Buf {
        Buf { w, h, c, data: vec![0.0; w * h * c] }
    }
    #[inline]
    fn at(&self, x: isize, y: isize, ch: usize) -> f32 {
        let x = x.clamp(0, self.w as isize - 1) as usize;
        let y = y.clamp(0, self.h as isize - 1) as usize;
        self.data[(y * self.w + x) * self.c + ch]
    }
}

const K: [f32; 5] = [1.0 / 16.0, 4.0 / 16.0, 6.0 / 16.0, 4.0 / 16.0, 1.0 / 16.0];

/// Binomial 5-tap blur then decimate by 2 (output `⌈w/2⌉ × ⌈h/2⌉`).
pub fn down(b: &Buf) -> Buf {
    down_of(b.w, b.h, b.c, |i, ch| b.data[i * b.c + ch])
}

/// [`down`] of the `w × h` pixels of `c` channels that `value(pixel, channel)` gives: a picture made on the way isn't held.
fn down_of(w: usize, h: usize, c: usize, value: impl Fn(usize, usize) -> f32 + Sync) -> Buf {
    let (w2, h2) = (w.div_ceil(2), h.div_ceil(2));
    // horizontal pass at decimated x
    let mut tmp = Buf::new(w2, h, c);
    tmp.data.par_chunks_mut(w2 * c).enumerate().for_each(|(y, row)| {
        for x in 0..w2 {
            for ch in 0..c {
                let mut s = 0.0;
                for (k, wk) in K.iter().enumerate() {
                    let at = (2 * x as isize + k as isize - 2).clamp(0, w as isize - 1) as usize;
                    s += wk * value(y * w + at, ch);
                }
                row[x * c + ch] = s;
            }
        }
    });
    let mut out = Buf::new(w2, h2, c);
    out.data.par_chunks_mut(w2 * c).enumerate().for_each(|(y, row)| {
        for x in 0..w2 {
            for ch in 0..c {
                let mut s = 0.0;
                for (k, wk) in K.iter().enumerate() {
                    s += wk * tmp.at(x as isize, 2 * y as isize + k as isize - 2, ch);
                }
                row[x * c + ch] = s;
            }
        }
    });
    out
}

/// Expand to `w × h` (bilinear, pixel-centre aligned with [`down`]'s grid).
pub fn up(b: &Buf, w: usize, h: usize) -> Buf {
    let mut out = Buf::new(w, h, b.c);
    out.data.par_chunks_mut(w * b.c).enumerate().for_each(|(y, row)| up_row(b, y, |i, v| row[i] = v, w));
    out
}

/// Row `y` of [`up`] at width `w`: `put(sample, value)` for each of its samples.
#[inline]
fn up_row(b: &Buf, y: usize, mut put: impl FnMut(usize, f32), w: usize) {
    for x in 0..w {
        let v = up_at(b, x, y);
        for ch in 0..b.c {
            put(x * b.c + ch, v(ch));
        }
    }
}

/// Pixel (`x`, `y`) of [`up`], by channel.
#[inline]
fn up_at(b: &Buf, x: usize, y: usize) -> impl Fn(usize) -> f32 + '_ {
    let place = |i: usize| {
        let f = (i as f32 + 0.5) / 2.0 - 0.5;
        (f.floor() as isize, f - f.floor())
    };
    let ((x0, tx), (y0, ty)) = (place(x), place(y));
    move |ch| {
        let a = b.at(x0, y0, ch);
        let bb = b.at(x0 + 1, y0, ch);
        let c = b.at(x0, y0 + 1, ch);
        let d = b.at(x0 + 1, y0 + 1, ch);
        let top = a + (bb - a) * tx;
        let bot = c + (d - c) * tx;
        top + (bot - top) * ty
    }
}

/// Fill pixels with weight 0 from their neighbourhood (push–pull: weighted pyramid down, fill
/// from coarser levels up). `vals` has `c` channels; `wgt` one.
pub fn push_pull(vals: &mut Buf, wgt: &[f16]) {
    if wgt.iter().all(|&w| w > f16::ZERO) || !wgt.iter().any(|&w| w > f16::ZERO) {
        return;
    }
    let (w, h, c) = (vals.w, vals.h, vals.c);
    if w * h <= 1 {
        return;
    }
    // premultiplied values + weight as the last channel: the finest level only as the next is made from it, then the
    // coarser ones, and the coarsest (1 × 1) one
    let mut l = down_of(w, h, c + 1, |i, ch| {
        let a = wgt[i].to_f32().clamp(0.0, 1.0);
        if ch == c { a } else { vals.data[i * c + ch] * a }
    });
    let mut levels = Vec::new();
    while l.w > 1 || l.h > 1 {
        let d = down(&l);
        levels.push(std::mem::replace(&mut l, d));
    }
    // normalise the coarsest, then fill each finer level's holes from the coarser one
    let mut filled = {
        let mut f = Buf::new(l.w, l.h, c);
        for i in 0..l.w * l.h {
            let a = l.data[i * (c + 1) + c];
            for ch in 0..c {
                f.data[i * c + ch] = if a > 1e-12 { l.data[i * (c + 1) + ch] / a } else { 0.0 };
            }
        }
        f
    };
    while let Some(l) = levels.pop() {
        let mut f = up(&filled, l.w, l.h);
        for i in 0..l.w * l.h {
            let a = l.data[i * (c + 1) + c].min(1.0);
            for ch in 0..c {
                let v = if a > 1e-12 { l.data[i * (c + 1) + ch] / l.data[i * (c + 1) + c] } else { 0.0 };
                f.data[i * c + ch] = v * a + f.data[i * c + ch] * (1.0 - a);
            }
        }
        filled = f;
    }
    vals.data.par_chunks_mut(w * c).zip(wgt.par_chunks(w)).enumerate().for_each(|(y, (row, wgt))| {
        for (x, _) in wgt.iter().enumerate().filter(|(_, a)| **a <= f16::ZERO) {
            let v = up_at(&filled, x, y);
            for ch in 0..c {
                row[x * c + ch] = v(ch);
            }
        }
    });
}

/// Accumulates tiles into the canvas Laplacian pyramid. The finest level, three quarters of it, is held in half floats: it
/// is the detail left once the coarser ones are taken away, in logarithms, so a half float's step is a small part of the
/// picture's.
pub struct Blender {
    pub levels: usize,
    pub w: usize,
    pub h: usize,
    /// The finest level: three channels, and their weight.
    fine: Vec<[f16; 4]>,
    /// The coarser levels.
    acc: Vec<Buf>,
    wsum: Vec<Buf>,
}

impl Blender {
    /// A blender for a `w × h` canvas (both multiples of 2^levels).
    pub fn new(w: usize, h: usize, levels: usize) -> Blender {
        let mut acc = Vec::new();
        let mut wsum = Vec::new();
        for l in 1..=levels {
            acc.push(Buf::new(w >> l, h >> l, 3));
            wsum.push(Buf::new(w >> l, h >> l, 1));
        }
        Blender { levels, w, h, fine: vec![[f16::ZERO; 4]; w * h], acc, wsum }
    }

    /// Add a tile at canvas offset (`x0`, `y0`) (multiples of 2^levels; tile size too): `vals`
    /// (3 channels, holes already filled) and its seam mask (0..1).
    pub fn add(&mut self, x0: usize, y0: usize, vals: Buf, mask: Buf) {
        let mut g = vals;
        let mut m = mask;
        for l in 0..=self.levels {
            let (ox, oy) = (x0 >> l, y0 >> l);
            let coarser = (l < self.levels).then(|| (down(&g), down(&m)));
            // the level's own detail: what the coarser one, expanded, doesn't say
            if let Some((gn, _)) = &coarser {
                let w = g.w;
                g.data.par_chunks_mut(w * 3).enumerate().for_each(|(y, row)| up_row(gn, y, |i, v| row[i] -= v, w));
            }
            let (tw, th) = (g.w, g.h);
            // (canvas row `y`: the tile's row and its mask's)
            let row = |y: usize| {
                let ty = y.checked_sub(oy).filter(|ty| *ty < th)?;
                Some((g.data.get(ty * tw * 3..(ty + 1) * tw * 3)?, m.data.get(ty * tw..(ty + 1) * tw)?))
            };
            if l == 0 {
                self.fine.par_chunks_mut(self.w).enumerate().for_each(|(y, arow)| {
                    let Some((lap, mask)) = row(y) else { return };
                    for ((a, lap), &mk) in arow.iter_mut().skip(ox).zip(lap.as_chunks::<3>().0).zip(mask).filter(|(_, mk)| **mk > 0.0) {
                        for ch in 0..3 {
                            a[ch] = f16::from_f32(a[ch].to_f32() + lap[ch] * mk);
                        }
                        a[3] = f16::from_f32(a[3].to_f32() + mk);
                    }
                });
            } else {
                let (acc, ws) = (&mut self.acc[l - 1], &mut self.wsum[l - 1]);
                let aw = acc.w;
                acc.data.par_chunks_mut(aw * 3).zip(ws.data.par_chunks_mut(aw)).enumerate().for_each(|(y, (arow, wrow))| {
                    let Some((lap, mask)) = row(y) else { return };
                    let canvas = arow.as_chunks_mut::<3>().0.iter_mut().zip(wrow).skip(ox);
                    for (((a, w), lap), &mk) in canvas.zip(lap.as_chunks::<3>().0).zip(mask).filter(|(_, mk)| **mk > 0.0) {
                        for ch in 0..3 {
                            a[ch] += lap[ch] * mk;
                        }
                        *w += mk;
                    }
                });
            }
            let Some((gn, mn)) = coarser else { break };
            g = gn;
            m = mn;
        }
    }

    /// Normalise and collapse the pyramid: the canvas, read a row at a time ([`Blended::row`]).
    pub fn finish(self) -> Blended {
        let mut res: Option<Buf> = None;
        // coarsest level first, each freed once the next finer one has taken it
        for (mut b, ws) in self.acc.into_iter().zip(self.wsum).rev() {
            for i in 0..b.w * b.h {
                let s = ws.data[i];
                for ch in 0..3 {
                    b.data[i * 3 + ch] = if s > 1e-8 { b.data[i * 3 + ch] / s } else { 0.0 };
                }
            }
            if let Some(r) = res {
                let w = b.w;
                b.data.par_chunks_mut(w * 3).enumerate().for_each(|(y, row)| up_row(&r, y, |i, v| row[i] += v, w));
            }
            res = Some(b);
        }
        Blended { w: self.w, fine: self.fine, coarse: res }
    }
}

/// A blended canvas: its finest level of detail over the rest of the picture at half its size, put together as it is
/// read (floats for the whole canvas are 12 bytes a pixel more).
pub struct Blended {
    w: usize,
    fine: Vec<[f16; 4]>,
    coarse: Option<Buf>,
}

impl Blended {
    /// Row `y` of the canvas, three channels a pixel, into `out` (as many pixels as it holds).
    pub fn row(&self, y: usize, out: &mut [f32]) {
        let fine = self.fine.iter().skip(y * self.w).take(self.w);
        for (x, (o, f)) in out.as_chunks_mut::<3>().0.iter_mut().zip(fine).enumerate() {
            let s = f[3].to_f32();
            for ch in 0..3 {
                o[ch] = if s > 1e-8 { f[ch].to_f32() / s } else { 0.0 };
            }
            if let Some(c) = &self.coarse {
                let up = up_at(c, x, y);
                for (ch, o) in o.iter_mut().enumerate() {
                    *o += up(ch);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn whole(b: Blender) -> Buf {
        let mut out = Buf::new(b.w, b.h, 3);
        let w = b.w;
        let blended = b.finish();
        out.data.chunks_mut(w * 3).enumerate().for_each(|(y, row)| blended.row(y, row));
        out
    }

    #[test]
    fn single_tile_reconstructs_exactly() {
        let (w, h) = (64, 48);
        let mut v = Buf::new(w, h, 3);
        for (i, x) in v.data.iter_mut().enumerate() {
            *x = ((i * 37) % 101) as f32 / 101.0;
        }
        let mut m = Buf::new(w, h, 1);
        m.data.fill(1.0);
        let mut b = Blender::new(w, h, 3);
        b.add(0, 0, v.clone(), m);
        let out = whole(b);
        for (a, b) in v.data.iter().zip(&out.data) {
            assert!((a - b).abs() < 5e-4, "{a} {b}");
        }
    }

    #[test]
    fn two_tiles_blend_without_a_step() {
        // left tile value 0, right tile value 1, seam in the middle: the result is a smooth ramp
        let (w, h) = (128, 32);
        let mut b = Blender::new(w, h, 4);
        for (val, side) in [(0.0f32, 0), (1.0, 1)] {
            let mut v = Buf::new(w, h, 3);
            v.data.fill(val);
            let mut m = Buf::new(w, h, 1);
            for y in 0..h {
                for x in 0..w {
                    m.data[y * w + x] = if (x >= w / 2) == (side == 1) { 1.0 } else { 0.0 };
                }
            }
            b.add(0, 0, v, m);
        }
        let out = whole(b);
        let row: Vec<f32> = (0..w).map(|x| out.data[(16 * w + x) * 3]).collect();
        let max_step = row.windows(2).map(|p| (p[1] - p[0]).abs()).fold(0.0, f32::max);
        assert!(max_step < 0.15, "max step {max_step}");
        assert!(row[2].abs() < 0.02 && (row[w - 3] - 1.0).abs() < 0.02);
    }

    #[test]
    fn push_pull_fills_holes() {
        let (w, h) = (20, 10);
        let mut v = Buf::new(w, h, 1);
        let mut wg = vec![f16::ZERO; w * h];
        for y in 0..h {
            for x in 0..w / 2 {
                v.data[y * w + x] = 0.7;
                wg[y * w + x] = f16::ONE;
            }
        }
        push_pull(&mut v, &wg);
        assert!(v.data.iter().all(|x| (x - 0.7).abs() < 1e-4));
    }
}
