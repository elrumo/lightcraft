//! Reduced-size development straight from the mosaic ("superpixel" binning).
//!
//! When the caller needs an image at most half (or a third, a quarter…) of the sensor size — a
//! 2560 px loupe preview or a grid thumbnail of a 24 MP raw — demosaicing the full mosaic and then
//! downscaling throws most of the work away. Instead every `k × k` block of CFA samples becomes one
//! output pixel whose channels are the means of the block's samples of that colour. Every block must
//! contain all three colours (Bayer: `k` even; X-Trans: `k` a multiple of 3). There is no
//! interpolation, so there are no demosaicing artefacts; the colour planes are offset by less than
//! one output pixel, which is invisible at these scales.
//!
//! Linear raws (`LinearRaw`: three samples per pixel, no mosaic — Apple ProRAW, Adobe's linear DNGs) bin the same
//! way with any `k ≥ 2`: each output channel is the mean of its `k × k` samples, so a 2560 px preview of a 48 MP file
//! never needs a full-size float copy.
//!
//! Clipping is decided per sample, before averaging. [`RawImage::develop_binned_masked`] keeps every
//! channel the mean of its samples and says, per output pixel, which colours had a sample at or above
//! `clip` (for [`crate::highlight::reconstruct_masked`], which rebuilds them with the mean as a lower
//! bound). A specular point that clips one green sample of the 32 in an 8 × 8 block thus counts as
//! partly clipped without the block's green jumping to the clip level, which would read as a green
//! speckle once reconstructed. [`RawImage::develop_binned`] instead gives such a channel the block's
//! maximum sample of the colour, so that plain value thresholds see it as clipped.
//!
//! A DNG's `OpcodeList3` works on the active area's RGB, so with one the whole active area is binned (in blocks
//! aligned with the default crop's), the list is applied at that scale and the crop taken after. Its warps and radial vignetting are defined relative to
//! the image's size, as a gain map over all of it is; a list with anything else defined in full-size pixels (bad
//! pixels, per-row tables, a gain map over part of the image) is not binned.

use crate::opcodes::{self, Opcode};
use crate::{Normalized, RawData, RawImage, Rect, Result, Rgb32f};
use rayon::prelude::*;

impl RawImage {
    /// Can `k × k` blocks be binned (single-plane CFA data, every `k × k` window containing R, G
    /// and B; Bayer: `k` even, so that every block has the same layout)?
    pub fn can_bin(&self, k: usize) -> bool {
        if self.cfa.is_none() {
            return k >= 2 && self.cpp == 3;
        }
        let Some(cfa) = &self.cfa else { return false };
        if k < 2 || self.cpp != 1 || (self.pixel_aspect - 1.0).abs() >= 0.01 || !crate::cfa_valid(cfa) || (cfa.is_bayer() && !k.is_multiple_of(2)) {
            return false;
        }
        // every window position relative to the pattern
        (0..cfa.height).all(|j| (0..cfa.width).all(|i| block_layout(cfa, i, j, k).1.iter().all(|&n| n > 0)))
    }

    /// Like [`RawImage::develop`] at `1/k` of the size (camera RGB, white = 1.0, default crop applied,
    /// not oriented, `OpcodeList3` applied at the binned scale). `None` when the data cannot be binned
    /// ([`RawImage::can_bin`]) or carries an `OpcodeList3` that can't be applied there (see the module
    /// documentation); callers then demosaic.
    pub fn develop_binned(&self, k: usize, clip: f32) -> Result<Option<Rgb32f>> {
        Ok(self.bin(k, clip, true)?.map(|(img, _)| img))
    }

    /// Like [`RawImage::develop_binned`], with every channel the mean of its block's samples, and the
    /// clip mask: per output pixel, bits [`crate::highlight::CLIPPED_R`] / `_G` / `_B` for the colours
    /// with a sample at or above `clip` in the block. Hand both to [`crate::highlight::reconstruct_masked`].
    /// `None` also for an `OpcodeList3` with a warp (the mask would not move with the picture).
    pub fn develop_binned_masked(&self, k: usize, clip: f32) -> Result<Option<(Rgb32f, Vec<u8>)>> {
        self.bin(k, clip, false)
    }

    /// The binned image and its clip mask; `keep_max`: a channel with a clipped sample takes the
    /// block's maximum sample of the colour instead of the mean.
    fn bin(&self, k: usize, clip: f32, keep_max: bool) -> Result<Option<(Rgb32f, Vec<u8>)>> {
        self.validate()?;
        if !self.can_bin(k) {
            return Ok(None);
        }
        let a = self.active_area;
        // bin the default crop (relative to the active area) only
        let c = self.crop.clipped(a.width, a.height);
        let c = if c.width < k || c.height < k { Rect::new(0, 0, a.width, a.height) } else { c };
        if self.opcodes.list3.is_empty() {
            return self.bin_region(k, clip, keep_max, c);
        }
        // `OpcodeList3` works on the active area: all of it binned (in blocks that line up with the crop's), the list
        // applied at that scale, then the crop
        if !list3_binnable(&self.opcodes.list3, a, !keep_max) {
            return Ok(None);
        }
        let (ox, oy) = (c.x % k, c.y % k);
        let all = Rect::new(ox, oy, a.width.saturating_sub(ox) / k * k, a.height.saturating_sub(oy) / k * k);
        let Some((mut img, mask)) = self.bin_region(k, clip, keep_max, all)? else { return Ok(None) };
        opcodes::apply_list3(&self.opcodes.list3, &mut img);
        let (x, y, w, h) = ((c.x - ox) / k, (c.y - oy) / k, c.width / k, c.height / k);
        if w == 0 || h == 0 || x + w > img.width || y + h > img.height {
            return Ok(None);
        }
        let mask = mask.chunks(img.width.max(1)).skip(y).take(h).flat_map(|row| row.iter().skip(x).take(w).copied()).collect();
        Ok(Some((img.into_crop(x, y, w, h), mask)))
    }

    /// [`RawImage::bin`] of the part `c` of the active area, `OpcodeList3` left out.
    fn bin_region(&self, k: usize, clip: f32, keep_max: bool, c: Rect) -> Result<Option<(Rgb32f, Vec<u8>)>> {
        let Some(cfa) = &self.cfa else { return self.bin_linear(k, clip, keep_max, c) };
        let a = self.active_area;
        let (bw, bh) = (c.width / k, c.height / k);
        if bw == 0 || bh == 0 {
            return Ok(None);
        }
        // Opcode lists 1/2 need the normalised copy; plain files are normalised row by row.
        let norm: Option<Normalized> = if self.opcodes.list1.is_empty() && self.opcodes.list2.is_empty() { None } else { Some(self.normalized()?) };
        let cfa = cfa.shifted(a.x, a.y);
        let scale = self.normalization_scales().first().copied().unwrap_or(1.0);
        let uniform_black =
            self.black.delta_h.is_empty() && self.black.delta_v.is_empty() && self.black.values.iter().all(|&v| v == self.black.values[0]);
        let black0 = self.black.at(0, 0, 0, 1);
        // colour of every sample of a block, per pattern phase of the block's corner
        let (pw, ph) = (cfa.width, cfa.height);
        let layouts: Vec<(Vec<u8>, [f32; 3])> = (0..ph)
            .flat_map(|j| (0..pw).map(move |i| (i, j)))
            .map(|(i, j)| {
                let (l, n) = block_layout(&cfa, i, j, k);
                (l, n.map(|n| 1.0 / n.max(1) as f32))
            })
            .collect();
        let wlen = bw * k;
        let mut out = Rgb32f::new(bw, bh);
        let mut mask = vec![0u8; bw * bh];
        out.data.par_chunks_mut(bw).zip(mask.par_chunks_mut(bw)).enumerate().for_each(|(by, (row, mrow))| {
            // the block row's k sample rows, normalised
            let mut rows = vec![0f32; k * wlen];
            for dy in 0..k {
                let y = c.y + by * k + dy;
                let dst = &mut rows[dy * wlen..(dy + 1) * wlen];
                match (&norm, &self.data) {
                    (Some(nm), _) => dst.copy_from_slice(&nm.data[y * nm.width + c.x..][..wlen]),
                    (None, RawData::U16(d)) if uniform_black => {
                        let src = &d[(a.y + y) * self.width + a.x + c.x..][..wlen];
                        for (o, &v) in dst.iter_mut().zip(src) {
                            *o = (v as f32 - black0) * scale;
                        }
                    }
                    (None, data) => {
                        let base = (a.y + y) * self.width + a.x + c.x;
                        for (x, o) in dst.iter_mut().enumerate() {
                            // a NaN or infinite sample (a float DNG's) reads as black, as in `normalized`
                            let n = (data.get(base + x) - self.black.at(c.x + x, y, 0, 1)) * scale;
                            *o = if n.is_finite() { n } else { 0.0 };
                        }
                    }
                }
            }
            let py = (c.y + by * k) % ph;
            if k.is_multiple_of(pw) {
                // Every block of the row has the same layout (Bayer binned by an even k): each sample position is
                // gathered for all the blocks at once and added to its colour's sums, a loop that vectorises. Each
                // block takes its samples in the order the loop below does, so its sums and maxima are the same (HB-936).
                let (layout, inv) = &layouts[py * pw + c.x % pw];
                let mut plane = vec![0f32; bw];
                let mut sums = [vec![0f32; bw], vec![0f32; bw], vec![0f32; bw]];
                let mut maxs = [vec![f32::MIN; bw], vec![f32::MIN; bw], vec![f32::MIN; bw]];
                for (t, &col) in layout.iter().enumerate() {
                    let src = rows.get((t / k) * wlen + t % k..).unwrap_or_default();
                    for (p, &v) in plane.iter_mut().zip(src.iter().step_by(k)) {
                        *p = v;
                    }
                    let (Some(sum), Some(max)) = (sums.get_mut(usize::from(col)), maxs.get_mut(usize::from(col))) else { continue };
                    for ((s, m), &v) in sum.iter_mut().zip(max.iter_mut()).zip(&plane) {
                        *s += v;
                        *m = m.max(v);
                    }
                }
                for (bx, (px, m)) in row.iter_mut().zip(mrow.iter_mut()).enumerate() {
                    for ch in 0..3 {
                        let (sum, max) = (sums[ch][bx], maxs[ch][bx]);
                        let clipped = max >= clip;
                        px[ch] = if clipped && keep_max { max } else { sum * inv[ch] };
                        *m |= u8::from(clipped) << ch;
                    }
                }
                return;
            }
            for (bx, (px, m)) in row.iter_mut().zip(mrow.iter_mut()).enumerate() {
                let (layout, inv) = &layouts[py * pw + (c.x + bx * k) % pw];
                let (mut sum, mut max) = ([0f32; 3], [f32::MIN; 3]);
                for dy in 0..k {
                    let src = &rows[dy * wlen + bx * k..][..k];
                    for (&v, &col) in src.iter().zip(&layout[dy * k..(dy + 1) * k]) {
                        let col = col as usize;
                        sum[col] += v;
                        max[col] = max[col].max(v);
                    }
                }
                for ch in 0..3 {
                    let clipped = max[ch] >= clip;
                    px[ch] = if clipped && keep_max { max[ch] } else { sum[ch] * inv[ch] };
                    *m |= u8::from(clipped) << ch;
                }
            }
        });
        Ok(Some((out, mask)))
    }
}

impl RawImage {
    /// [`RawImage::bin_region`] for three-sample-per-pixel data.
    fn bin_linear(&self, k: usize, clip: f32, keep_max: bool, c: Rect) -> Result<Option<(Rgb32f, Vec<u8>)>> {
        let a = self.active_area;
        let (bw, bh) = (c.width / k, c.height / k);
        if bw == 0 || bh == 0 {
            return Ok(None);
        }
        let norm: Option<Normalized> = if self.opcodes.list1.is_empty() && self.opcodes.list2.is_empty() { None } else { Some(self.normalized()?) };
        // (the same per-plane scales as `normalized`, so a binned and a full-resolution development agree)
        let scales = self.normalization_scales();
        let scale: [f32; 3] = std::array::from_fn(|s| scales.get(s).copied().unwrap_or(1.0));
        let flat_black = self.black.delta_h.is_empty() && self.black.delta_v.is_empty() && self.black.repeat_rows <= 1 && self.black.repeat_cols <= 1;
        let black: [f32; 3] = std::array::from_fn(|s| self.black.at(0, 0, s, 3));
        let inv = 1.0 / (k * k) as f32;
        let wlen = bw * k * 3;
        let mut out = Rgb32f::new(bw, bh);
        let mut mask = vec![0u8; bw * bh];
        out.data.par_chunks_mut(bw).zip(mask.par_chunks_mut(bw)).enumerate().for_each(|(by, (row, mrow))| {
            // the block row's k sample rows, normalised
            let mut rows = vec![0f32; k * wlen];
            for dy in 0..k {
                let y = c.y + by * k + dy;
                let dst = &mut rows[dy * wlen..(dy + 1) * wlen];
                match (&norm, &self.data) {
                    (Some(nm), _) => dst.copy_from_slice(&nm.data[(y * nm.width + c.x) * 3..][..wlen]),
                    (None, RawData::U16(d)) if flat_black => {
                        let src = &d[((a.y + y) * self.width + a.x + c.x) * 3..][..wlen];
                        for (i, (o, &v)) in dst.iter_mut().zip(src).enumerate() {
                            *o = (v as f32 - black[i % 3]) * scale[i % 3];
                        }
                    }
                    (None, data) => {
                        let base = ((a.y + y) * self.width + a.x + c.x) * 3;
                        for (i, o) in dst.iter_mut().enumerate() {
                            *o = (data.get(base + i) - self.black.at(c.x + i / 3, y, i % 3, 3)) * scale[i % 3];
                        }
                    }
                }
            }
            for (bx, (px, m)) in row.iter_mut().zip(mrow.iter_mut()).enumerate() {
                let (mut sum, mut max) = ([0f32; 3], [f32::MIN; 3]);
                for dy in 0..k {
                    for v in rows[dy * wlen + bx * k * 3..][..k * 3].as_chunks::<3>().0 {
                        for ch in 0..3 {
                            sum[ch] += v[ch];
                            max[ch] = max[ch].max(v[ch]);
                        }
                    }
                }
                for ch in 0..3 {
                    let clipped = max[ch] >= clip;
                    px[ch] = if clipped && keep_max { max[ch] } else { sum[ch] * inv };
                    *m |= u8::from(clipped) << ch;
                }
            }
        });
        Ok(Some((out, mask)))
    }
}

/// Can `list` (an `OpcodeList3` of an image whose active area is `a`) be applied to that area binned as to the
/// full-size one: only warps, radial vignetting and gain maps over the whole image (all relative to its size), and
/// the operations [`opcodes::apply_list3`] skips; no warp with a clip mask (`masked`).
fn list3_binnable(list: &[Opcode], a: Rect, masked: bool) -> bool {
    opcodes::applied_ops(list).all(|op| match op {
        Opcode::WarpRectilinear { .. } | Opcode::WarpRectilinear2 { .. } => !masked,
        Opcode::FixVignetteRadial { .. } | Opcode::WarpFisheye { .. } | Opcode::TrimBounds { .. } | Opcode::Unknown { .. } => true,
        Opcode::GainMap { area, .. } => {
            area.top == 0
                && area.left == 0
                && area.bottom as usize >= a.height
                && area.right as usize >= a.width
                && area.row_pitch <= 1
                && area.col_pitch <= 1
        }
        _ => false,
    })
}

/// Colours of the `k × k` samples of a block whose corner sits at pattern position `(i, j)`
/// (row-major) and the count of each colour.
fn block_layout(cfa: &crate::Cfa, i: usize, j: usize, k: usize) -> (Vec<u8>, [u32; 3]) {
    let mut n = [0u32; 3];
    let l: Vec<u8> = (0..k * k)
        .map(|t| {
            let c = cfa.color_at(i + t % k, j + t / k).min(2);
            n[c as usize] += 1;
            c
        })
        .collect();
    (l, n)
}

#[cfg(test)]
mod tests {
    use crate::demosaic::mosaic_from_rgb;
    use crate::*;

    fn raw_from(n: &Normalized, black: f32, white: f32) -> RawImage {
        let data = n.data.iter().map(|&v| (v * (white - black) + black).round() as u16).collect();
        RawImage {
            format: RawFormat::Dng,
            width: n.width,
            height: n.height,
            cpp: 1,
            data: RawData::U16(data),
            cfa: n.cfa.clone(),
            bits: 14,
            black: BlackLevel::uniform(black),
            white: vec![white],
            active_area: Rect::new(0, 0, n.width, n.height),
            crop: Rect::new(0, 0, n.width, n.height),
            orientation: Orientation::Normal,
            color: ColorData::default(),
            wb_multipliers: None,
            linearized: false,
            pixel_aspect: 1.0,
            opcodes: OpcodeLists::default(),
            metadata: Metadata::default(),
            lens_metadata: Default::default(),
        }
    }

    // Blocks that share one layout are binned a whole row at once (HB-936): each block's means, maxima and clip bits
    // are those of its own samples taken in order, bit for bit, at every phase of the pattern and of the crop.
    #[test]
    fn the_row_binning_matches_block_by_block() {
        let (w, h) = (53usize, 41usize);
        let cases: [(Cfa, &[usize]); 3] =
            [(Cfa::bayer("RGGB").unwrap(), &[2, 4, 6, 8]), (Cfa::bayer("GBRG").unwrap(), &[2, 4]), (Cfa::xtrans(), &[6])];
        for (cfa, ks) in cases {
            let data = (0..w * h).map(|i| ((i * 7919) % 1013) as f32 / 1000.0).collect();
            let mut raw = raw_from(&Normalized { width: w, height: h, cpp: 1, data, cfa: Some(cfa.clone()) }, 512.0, 16383.0);
            for crop in [Rect::new(0, 0, w, h), Rect::new(3, 1, 45, 37), Rect::new(2, 5, 47, 30)] {
                raw.crop = crop;
                let norm = raw.normalized().unwrap();
                for &k in ks {
                    for keep_max in [false, true] {
                        let (img, mask) = raw.bin(k, 0.99, keep_max).unwrap().unwrap();
                        let (bw, bh) = (crop.width / k, crop.height / k);
                        assert_eq!((img.width, img.height), (bw, bh));
                        for by in 0..bh {
                            for bx in 0..bw {
                                let (mut sum, mut max, mut count) = ([0f32; 3], [f32::MIN; 3], [0u32; 3]);
                                for dy in 0..k {
                                    for dx in 0..k {
                                        let (x, y) = (crop.x + bx * k + dx, crop.y + by * k + dy);
                                        let (col, v) = (cfa.color_at(x, y).min(2) as usize, norm.data[y * w + x]);
                                        sum[col] += v;
                                        max[col] = max[col].max(v);
                                        count[col] += 1;
                                    }
                                }
                                let (mut want, mut bits) = ([0f32; 3], 0u8);
                                for ch in 0..3 {
                                    let clipped = max[ch] >= 0.99;
                                    want[ch] = if clipped && keep_max { max[ch] } else { sum[ch] * (1.0 / count[ch].max(1) as f32) };
                                    bits |= u8::from(clipped) << ch;
                                }
                                let at = format!("{cfa:?} k {k} keep_max {keep_max} crop {crop:?} block {bx},{by}");
                                assert_eq!(img.get(bx, by).map(f32::to_bits), want.map(f32::to_bits), "{at}");
                                assert_eq!(mask[by * bw + bx], bits, "{at}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn binning_matches_block_means_and_keeps_clipping() {
        let img = Rgb32f::from_fn(24, 18, |x, y| [0.1 + x as f32 * 0.01, 0.2 + y as f32 * 0.01, 0.3]);
        let mut raw = raw_from(&mosaic_from_rgb(&img, &Cfa::bayer("GRBG").unwrap()), 512.0, 16383.0);
        assert!(raw.can_bin(2) && raw.can_bin(4) && !raw.can_bin(3));
        let b = raw.develop_binned(2, 0.99).unwrap().unwrap();
        assert_eq!((b.width, b.height), (12, 9));
        let p = b.get(3, 2);
        // red sample of block (3,2) under GRBG is at (7,4); blue at (6,5); greens average (6,4)+(7,5)
        assert!((p[0] - img.get(7, 4)[0]).abs() < 1e-3, "{p:?}");
        assert!((p[2] - 0.3).abs() < 1e-3);
        assert!((p[1] - (img.get(6, 4)[1] + img.get(7, 5)[1]) / 2.0).abs() < 1e-3);
        // a single clipped green sample keeps the block's green clipped
        if let RawData::U16(d) = &mut raw.data {
            d[4 * 24 + 6] = 16383;
        }
        assert!(raw.develop_binned(2, 0.99).unwrap().unwrap().get(3, 2)[1] >= 0.99);
        // default crop is honoured at the binned scale
        raw.crop = Rect::new(2, 2, 20, 12);
        let c = raw.develop_binned(2, 0.99).unwrap().unwrap();
        assert_eq!((c.width, c.height), (10, 6));
        // X-Trans: 3×3 blocks hold all colours, 2×2 don't
        let x = raw_from(&mosaic_from_rgb(&img, &Cfa::xtrans()), 0.0, 1000.0);
        assert!(x.can_bin(3) && x.can_bin(6) && !x.can_bin(2));
        let xb = x.develop_binned(3, 0.99).unwrap().unwrap();
        assert_eq!((xb.width, xb.height), (8, 6));
        assert!((xb.get(4, 3)[2] - 0.3).abs() < 2e-3);
    }

    /// A float DNG's NaN or infinite sample reads as black in a binned preview, as in the full
    /// demosaic ([`RawImage::normalized`]): never a NaN pixel the blurs after it smear along a row.
    #[test]
    fn non_finite_float_samples_bin_to_finite_pixels() {
        let img = Rgb32f::filled(16, 16, [0.3, 0.3, 0.3]);
        let mut raw = raw_from(&mosaic_from_rgb(&img, &Cfa::bayer("RGGB").unwrap()), 0.0, 1000.0);
        let RawData::U16(d) = &raw.data else { panic!("u16 mosaic") };
        let mut f: Vec<f32> = d.iter().map(|&v| v as f32).collect();
        (f[0], f[5 * 16 + 9]) = (f32::NAN, f32::INFINITY);
        raw.data = RawData::F32(f);
        for keep_max in [true, false] {
            let b = if keep_max { raw.develop_binned(2, 0.99).unwrap().unwrap() } else { raw.develop_binned_masked(2, 0.99).unwrap().unwrap().0 };
            assert!(
                b.data.iter().flatten().all(|v| v.is_finite()),
                "keep_max {keep_max}: {:?}",
                b.data.iter().find(|p| !p.iter().all(|v| v.is_finite()))
            );
        }
    }

    /// Issue #548: specular points that clip one green sample in some 8 × 8 blocks of a grey surface.
    /// Taking the block's maximum makes those blocks' green the clip level, which reconstruction then
    /// keeps (a green speckle); the masked binning keeps the mean and marks the green as clipped.
    #[test]
    fn clipping_is_decided_before_averaging() {
        let img = Rgb32f::filled(64, 64, [0.3, 0.3, 0.3]);
        let mut raw = raw_from(&mosaic_from_rgb(&img, &Cfa::bayer("RGGB").unwrap()), 0.0, 4095.0);
        if let RawData::U16(d) = &mut raw.data {
            // one green sample (RGGB: odd column of an even row) in every other block
            for by in 0..8 {
                for bx in (by % 2..8).step_by(2) {
                    d[(by * 8 + 2) * 64 + bx * 8 + 3] = 4095;
                }
            }
        }
        let wb = [1.0f32; 3];
        let (mut masked, mask) = raw.develop_binned_masked(8, 0.99).unwrap().unwrap();
        assert_eq!(mask.len(), 64);
        assert_eq!(mask.iter().filter(|&&m| m == highlight::CLIPPED_G).count(), 32);
        assert!(mask.iter().all(|&m| m & (highlight::CLIPPED_R | highlight::CLIPPED_B) == 0));
        // the clipped block's green is its mean: (31 · 0.3 + 1) / 32
        assert!((masked.get(0, 0)[1] - (31.0 * 0.3 + 1.0) / 32.0).abs() < 1e-3, "{:?}", masked.get(0, 0));
        assert_eq!(highlight::reconstruct_masked(&mut masked, wb, 0.99, [1.0; 3], &mask), 32);
        let green = |img: &Rgb32f| img.data.iter().map(|p| p[1] / p[0]).fold(0.0f32, f32::max);
        // (no more than the mean itself: the clipped sample counts at the clip level)
        assert!(green(&masked) < 1.08, "green excess {}", green(&masked));
        // the maximum rule: a green speckle at the clip level
        let mut max = raw.develop_binned(8, 0.99).unwrap().unwrap();
        assert!(max.get(0, 0)[1] >= 0.99);
        highlight::reconstruct(&mut max, wb, 0.99);
        assert!(green(&max) > 3.0, "{}", green(&max));
        // without clipped samples both are the same plain means, and the mask is empty
        let clean = raw_from(&mosaic_from_rgb(&img, &Cfa::bayer("RGGB").unwrap()), 0.0, 4095.0);
        let (a, m) = clean.develop_binned_masked(8, 0.99).unwrap().unwrap();
        assert!(m.iter().all(|&v| v == 0));
        assert!(a.data == clean.develop_binned(8, 0.99).unwrap().unwrap().data);
    }

    #[test]
    fn linear_raw_bins_to_block_means_and_keeps_clipping() {
        let (w, h) = (30usize, 20usize);
        let sample = |x: usize, y: usize, c: usize| ((x * 37 + y * 91 + c * 500) % 4000) as u16 + 100;
        let data: Vec<u16> = (0..w * h * 3).map(|i| sample(i / 3 % w, i / 3 / w, i % 3)).collect();
        let mut raw = RawImage {
            format: RawFormat::Dng,
            width: w,
            height: h,
            cpp: 3,
            data: RawData::U16(data),
            cfa: None,
            bits: 16,
            black: BlackLevel::uniform(100.0),
            white: vec![4100.0],
            active_area: Rect::new(0, 0, w, h),
            crop: Rect::new(0, 0, w, h),
            orientation: Orientation::Normal,
            color: ColorData::default(),
            wb_multipliers: None,
            linearized: false,
            opcodes: OpcodeLists::default(),
            metadata: Metadata::default(),
            pixel_aspect: 1.0,
            lens_metadata: Default::default(),
        };
        assert!(raw.can_bin(2) && raw.can_bin(3) && raw.can_bin(8) && !raw.can_bin(1));
        let b = raw.develop_binned(3, 2.0).unwrap().unwrap();
        assert_eq!((b.width, b.height), (10, 6));
        for (bx, by, c) in [(0, 0, 0), (4, 2, 1), (9, 5, 2)] {
            let mean: f32 = (0..9).map(|t| (sample(bx * 3 + t % 3, by * 3 + t / 3, c) as f32 - 100.0) / 4000.0).sum::<f32>() / 9.0;
            assert!((b.get(bx, by)[c] - mean).abs() < 1e-5, "({bx},{by}) channel {c}");
        }
        // a sample at the clip level keeps its block's channel clipped
        if let RawData::U16(d) = &mut raw.data {
            d[(4 * w + 7) * 3 + 1] = 4100;
        }
        assert!(raw.develop_binned(3, 0.99).unwrap().unwrap().get(2, 1)[1] >= 0.99);
        // the default crop is honoured
        raw.crop = Rect::new(3, 3, 18, 12);
        let c = raw.develop_binned(3, 2.0).unwrap().unwrap();
        assert_eq!((c.width, c.height), (6, 4));
        assert!((c.get(0, 0)[0] - (0..9).map(|t| (sample(3 + t % 3, 3 + t / 3, 0) as f32 - 100.0) / 4000.0).sum::<f32>() / 9.0).abs() < 1e-5);
    }

    /// HB-418: an `OpcodeList3` of a warp, radial vignetting and a gain map over the whole image is applied to the
    /// binned active area (the full-size development a 50 MP mosaic needed for it held 1.3 GB), as the full-size
    /// development reduced has it; a list with an operation in full-size pixels is not binned, nor a warp with a mask.
    #[test]
    fn lens_opcodes_apply_at_the_binned_scale() {
        use crate::opcodes::Area;
        use lightcraft_raster::resample::{Filter, resize};
        let img = Rgb32f::from_fn(96, 64, |x, y| [0.2 + 0.3 * (x as f32 / 96.0), 0.4 - 0.2 * (y as f32 / 64.0), 0.25 + (x + y) as f32 / 1600.0]);
        let mut raw = raw_from(&mosaic_from_rgb(&img, &Cfa::bayer("RGGB").unwrap()), 0.0, 4095.0);
        raw.crop = Rect::new(4, 4, 88, 56);
        let area = |bottom, right| Area { top: 0, left: 0, bottom, right, plane: 0, planes: 3, row_pitch: 1, col_pitch: 1 };
        let gains = |area| Opcode::GainMap {
            area,
            points_v: 2,
            points_h: 2,
            spacing: [1.0, 1.0],
            origin: [0.0, 0.0],
            map_planes: 1,
            gains: vec![1.0, 1.2, 0.9, 1.1],
        };
        raw.opcodes.list3 = vec![
            Opcode::WarpRectilinear { planes: vec![[1.0, 0.04, 0.0, 0.0, 0.0, 0.0]], center: [0.5, 0.5] },
            Opcode::FixVignetteRadial { k: [0.5, 0.0, 0.0, 0.0, 0.0], center: [0.5, 0.5] },
            gains(area(64, 96)),
        ];
        let b = raw.develop_binned(4, 2.0).unwrap().expect("binned with its OpcodeList3");
        let full = resize(&raw.develop(Method::Bilinear).unwrap(), 22, 14, Filter::Box);
        assert_eq!((b.width, b.height), (full.width, full.height));
        let plain = RawImage { opcodes: OpcodeLists::default(), ..raw.clone() }.develop_binned(4, 2.0).unwrap().unwrap();
        // (the corner's vignetting gain is about 1.4: the opcodes are there)
        assert!(b.get(0, 0)[1] > 1.3 * plain.get(0, 0)[1], "{:?} vs {:?}", b.get(0, 0), plain.get(0, 0));
        for y in 1..b.height - 1 {
            for x in 1..b.width - 1 {
                for c in 0..3 {
                    assert!((b.get(x, y)[c] - full.get(x, y)[c]).abs() < 0.01, "({x},{y}) {:?} vs {:?}", b.get(x, y), full.get(x, y));
                }
            }
        }
        // a crop off the block grid: the blocks start at its corner, as without a list
        let mut off = RawImage { crop: Rect::new(6, 6, 85, 53), ..raw.clone() };
        off.opcodes.list3 = vec![Opcode::FixVignetteRadial { k: [0.0; 5], center: [0.5, 0.5] }];
        let plain = RawImage { opcodes: OpcodeLists::default(), ..off.clone() }.develop_binned(4, 2.0).unwrap().unwrap();
        assert_eq!(off.develop_binned(4, 2.0).unwrap().unwrap().data, plain.data);
        // a clip mask doesn't move with a warp; the gains alone keep it
        assert!(raw.develop_binned_masked(4, 2.0).unwrap().is_none());
        raw.opcodes.list3.remove(0);
        let (m, mask) = raw.develop_binned_masked(4, 2.0).unwrap().unwrap();
        assert_eq!(((m.width, m.height), mask.len()), ((22, 14), 22 * 14));
        // operations in full-size pixels: a gain map over part of the image, per-row scales
        for op in [gains(area(32, 96)), Opcode::ScalePerRow { area: area(64, 96), scales: vec![1.0; 64] }] {
            raw.opcodes.list3 = vec![op];
            assert!(raw.develop_binned(4, 2.0).unwrap().is_none());
        }
    }

    #[test]
    fn binning_matches_demosaic_downscaled_on_smooth_images() {
        let img = Rgb32f::from_fn(64, 48, |x, y| [0.2 + 0.3 * (x as f32 / 64.0), 0.4 - 0.2 * (y as f32 / 48.0), 0.25]);
        let raw = raw_from(&mosaic_from_rgb(&img, &Cfa::bayer("RGGB").unwrap()), 0.0, 4095.0);
        let b = raw.develop_binned(2, 0.99).unwrap().unwrap();
        let full = lightcraft_raster::resample::half(&raw.develop(Method::Ahd).unwrap());
        for y in 2..b.height - 2 {
            for x in 2..b.width - 2 {
                for c in 0..3 {
                    assert!((b.get(x, y)[c] - full.get(x, y)[c]).abs() < 0.01, "({x},{y})");
                }
            }
        }
    }
}
