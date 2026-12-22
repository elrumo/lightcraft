//! Membrane (harmonic) fill: `Δv = 0` inside a hole with the known pixels as Dirichlet boundary.
//! Used to initialise the coarsest level of [`crate::complete`] and as its fallback. [`poisson_fill`]
//! solves `Δv = b` the same way (a fill rebuilt from the Laplacian it should have).
//!
//! Sources: the membrane interpolant of P. Pérez, M. Gangnet, A. Blake, *Poisson Image Editing*,
//! ACM SIGGRAPH 2003 (§3), solved by successive over-relaxation on the 4-connected grid, accelerated
//! cascadically (solve on a half-resolution grid, prolong bilinearly, a few SOR sweeps per level).
//! Ported from PhotoCraft's `algo::poisson` (MIT OR Apache-2.0).

/// Convergence threshold (max per-sweep update) for the SOR sweeps.
const TOL: f32 = 2e-5;
/// SOR sweeps (cap) and relaxation factor on every level above the coarsest: tuned so a 96×72 disc
/// is within ~1e-3 of a fully converged Gauss–Seidel solve (below one 8-bit step).
const FINE_ITERS: usize = 30;
const FINE_OMEGA: f32 = 1.7;

/// Solve `Δv = 0` on `unknown` pixels with Dirichlet values from the known pixels of `v`
/// (out-of-grid neighbours are ignored, i.e. a Neumann boundary). `v` holds the known values on
/// entry and the solution on exit. Cascadic multigrid + SOR.
pub(crate) fn solve_membrane(w: usize, h: usize, unknown: &[bool], v: &mut [f32]) {
    if unknown.len() != w * h || v.len() != w * h {
        return;
    }
    solve_rec(w, h, unknown, v, None, 0, &|| false);
}

/// [`solve_membrane`] of `Δv = b` (`b` per pixel; `Δv` the 4-neighbour sum of `v_q − v_p`). The cascade's coarse levels
/// see the boundary a few pixels off, which a Laplacian carries into the result (3.5 % of a bowl's depth, measured by
/// `poisson_rebuilds_a_field_from_its_laplacian`); the error left is solved for from the residual and added
/// ([`DEFECT_PASSES`] times), which costs a solve each instead of ten times the sweeps.
pub(crate) fn solve_poisson(w: usize, h: usize, unknown: &[bool], v: &mut [f32], b: &[f32]) {
    if unknown.len() != w * h || v.len() != w * h || b.len() != w * h {
        return;
    }
    solve_rec(w, h, unknown, v, Some(b), 0, &|| false);
    for _ in 0..DEFECT_PASSES {
        let r: Vec<f32> = (0..w * h)
            .map(|i| {
                if !unknown[i] {
                    return 0.0;
                }
                let (x, y) = (i % w, i / w);
                let mut lap = 0.0f32;
                for (ok, j) in [(x > 0, i.wrapping_sub(1)), (x + 1 < w, i + 1), (y > 0, i.wrapping_sub(w)), (y + 1 < h, i + w)] {
                    if ok {
                        lap += v[j] - v[i];
                    }
                }
                b[i] - lap
            })
            .collect();
        let mut e = vec![0.0f32; w * h];
        solve_rec(w, h, unknown, &mut e, Some(&r), 0, &|| false);
        for ((v, e), u) in v.iter_mut().zip(&e).zip(unknown) {
            if *u {
                *v += e;
            }
        }
    }
}

/// Error-correcting solves after [`solve_poisson`]'s first.
const DEFECT_PASSES: usize = 1;

fn solve_rec(w: usize, h: usize, unknown: &[bool], v: &mut [f32], b: Option<&[f32]>, depth: usize, stop: &(dyn Fn() -> bool + Sync)) {
    if stop() {
        return;
    }
    let n_unknown = unknown.iter().filter(|u| **u).count();
    if n_unknown == 0 {
        return;
    }
    let known: Vec<f32> = v.iter().zip(unknown).filter(|(_, u)| !**u).map(|(x, _)| *x).collect();
    if known.is_empty() {
        return; // nothing to interpolate from
    }
    if w >= 8 && h >= 8 && n_unknown > 64 && depth < 16 {
        // Restrict: a coarse pixel is known if any of its children is (value = mean of known children).
        let (cw, chh) = (w.div_ceil(2), h.div_ceil(2));
        let mut cu = vec![true; cw * chh];
        let mut cv = vec![0.0f32; cw * chh];
        // (a coarse pixel's `b` is its children's sum: the Laplacian of a smooth `v` is four times larger at twice the
        // spacing, scaled up where the grid's edge leaves it fewer children)
        let mut cb = vec![0.0f32; if b.is_some() { cw * chh } else { 0 }];
        for cy in 0..chh {
            for cx in 0..cw {
                let (mut s, mut n, mut bs, mut kids) = (0.0f32, 0u32, 0.0f32, 0u32);
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let (x, y) = (cx * 2 + dx, cy * 2 + dy);
                    if x < w && y < h {
                        kids += 1;
                        bs += b.map_or(0.0, |b| b[y * w + x]);
                        if !unknown[y * w + x] {
                            s += v[y * w + x];
                            n += 1;
                        }
                    }
                }
                if n > 0 {
                    cu[cy * cw + cx] = false;
                    cv[cy * cw + cx] = s / n as f32;
                }
                if let Some(c) = cb.get_mut(cy * cw + cx) {
                    *c = bs * 4.0 / kids.max(1) as f32;
                }
            }
        }
        solve_rec(cw, chh, &cu, &mut cv, b.map(|_| cb.as_slice()), depth + 1, stop);
        // Prolong: bilinear sample of the coarse solution as the initial guess.
        for y in 0..h {
            let fy = ((y as f32 + 0.5) / 2.0 - 0.5).clamp(0.0, (chh - 1) as f32);
            let y0 = fy.floor() as usize;
            let y1 = (y0 + 1).min(chh - 1);
            let ty = fy - y0 as f32;
            for x in 0..w {
                if !unknown[y * w + x] {
                    continue;
                }
                let fx = ((x as f32 + 0.5) / 2.0 - 0.5).clamp(0.0, (cw - 1) as f32);
                let x0 = fx.floor() as usize;
                let x1 = (x0 + 1).min(cw - 1);
                let tx = fx - x0 as f32;
                let a = cv[y0 * cw + x0] + (cv[y0 * cw + x1] - cv[y0 * cw + x0]) * tx;
                let b = cv[y1 * cw + x0] + (cv[y1 * cw + x1] - cv[y1 * cw + x0]) * tx;
                v[y * w + x] = a + (b - a) * ty;
            }
        }
        sor(w, h, unknown, v, b, FINE_ITERS, FINE_OMEGA, stop);
    } else {
        let mean = known.iter().sum::<f32>() / known.len() as f32;
        for (x, u) in v.iter_mut().zip(unknown) {
            if *u {
                *x = mean;
            }
        }
        sor(w, h, unknown, v, b, 2000, 1.85, stop);
    }
}

/// SOR sweeps over the unknown pixels until the largest update drops below [`TOL`].
#[allow(clippy::too_many_arguments)]
fn sor(w: usize, h: usize, unknown: &[bool], v: &mut [f32], b: Option<&[f32]>, max_iter: usize, omega: f32, stop: &(dyn Fn() -> bool + Sync)) {
    // Precompute the unknown pixels and which neighbours exist.
    let cells: Vec<(u32, u8)> = (0..w * h)
        .filter(|&i| unknown[i])
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let m = u8::from(x > 0) | (u8::from(x + 1 < w) << 1) | (u8::from(y > 0) << 2) | (u8::from(y + 1 < h) << 3);
            (i as u32, m)
        })
        .collect();
    for _ in 0..max_iter {
        if stop() {
            return;
        }
        let mut max_d = 0.0f32;
        for &(i, m) in &cells {
            let i = i as usize;
            let (s, n) = if m == 0b1111 {
                (v[i - 1] + v[i + 1] + v[i - w] + v[i + w], 4.0)
            } else {
                let mut s = 0.0;
                let mut n = 0.0;
                if m & 1 != 0 {
                    s += v[i - 1];
                    n += 1.0;
                }
                if m & 2 != 0 {
                    s += v[i + 1];
                    n += 1.0;
                }
                if m & 4 != 0 {
                    s += v[i - w];
                    n += 1.0;
                }
                if m & 8 != 0 {
                    s += v[i + w];
                    n += 1.0;
                }
                if n == 0.0 {
                    continue;
                }
                (s, n)
            };
            let d = omega * ((s - b.map_or(0.0, |b| b[i])) / n - v[i]);
            v[i] += d;
            max_d = max_d.max(d.abs());
        }
        if max_d < TOL {
            break;
        }
    }
}

/// Map `f` over the channels of an interleaved buffer as planar slices (parallel on native).
fn per_channel(w: usize, h: usize, ch: usize, f: impl Fn(usize) -> Vec<f32> + Sync + Send) -> Vec<f32> {
    #[cfg(not(target_arch = "wasm32"))]
    let planes: Vec<Vec<f32>> = if w * h >= 64 * 64 {
        use rayon::prelude::*;
        (0..ch).into_par_iter().map(&f).collect()
    } else {
        (0..ch).map(&f).collect()
    };
    #[cfg(target_arch = "wasm32")]
    let planes: Vec<Vec<f32>> = (0..ch).map(&f).collect();
    let mut out = vec![0.0f32; w * h * ch];
    for (c, p) in planes.iter().enumerate() {
        for (i, v) in p.iter().enumerate() {
            out[i * ch + c] = *v;
        }
    }
    out
}

/// `Δv = rhs` in `hole` with the known pixels of `img` as its boundary (`rhs` interleaved like `img`): a fill rebuilt from
/// the Laplacian it should have (Poisson image editing, Pérez et al. §3). `img` comes back unchanged on a size mismatch.
pub fn poisson_fill(w: usize, h: usize, ch: usize, img: &[f32], hole: &[bool], rhs: &[f32]) -> Vec<f32> {
    if Some(hole.len()) != w.checked_mul(h) || Some(img.len()) != hole.len().checked_mul(ch) || rhs.len() != img.len() || hole.is_empty() {
        return img.to_vec();
    }
    per_channel(w, h, ch, |c| {
        let mut v: Vec<f32> = (0..w * h).map(|i| if hole[i] { 0.0 } else { img[i * ch + c] }).collect();
        let b: Vec<f32> = (0..w * h).map(|i| rhs[i * ch + c]).collect();
        solve_poisson(w, h, hole, &mut v, &b);
        v
    })
}

/// Membrane fill (no source texture): harmonic interpolation of the known pixels into `hole`.
/// `img` is interleaved `w × h × ch`, `hole` has `w × h` entries; on a size mismatch `img` comes back
/// unchanged.
pub fn membrane_fill(w: usize, h: usize, ch: usize, img: &[f32], hole: &[bool]) -> Vec<f32> {
    if Some(hole.len()) != w.checked_mul(h) || Some(img.len()) != hole.len().checked_mul(ch) {
        return img.to_vec();
    }
    // no pixels: nothing to fill (and `ch` would otherwise size one plane per channel, whatever it claims)
    if hole.is_empty() {
        return img.to_vec();
    }
    per_channel(w, h, ch, |c| {
        let mut v: Vec<f32> = (0..w * h).map(|i| if hole[i] { 0.0 } else { img[i * ch + c] }).collect();
        solve_membrane(w, h, hole, &mut v);
        v
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    fn disc(w: usize, h: usize, cx: f32, cy: f32, r: f32) -> Vec<bool> {
        (0..w * h).map(|i| ((i % w) as f32 - cx).hypot((i / w) as f32 - cy) < r).collect()
    }

    #[test]
    fn a_zero_area_image_comes_back_unchanged_whatever_its_channel_count() {
        assert!(membrane_fill(0, 5, usize::MAX, &[], &[]).is_empty());
        assert!(membrane_fill(3, 0, 1 << 40, &[], &[]).is_empty());
    }

    /// A quadratic has a constant Laplacian: given it, the solve rebuilds the quadratic from its values around the hole.
    #[test]
    fn poisson_rebuilds_a_field_from_its_laplacian() {
        let (w, h) = (120, 90);
        let hole = disc(w, h, 60.0, 45.0, 35.0);
        let truth: Vec<f32> = (0..w * h).map(|i| 0.3 + 2e-4 * (((i % w) as f32 - 50.0).powi(2) + ((i / w) as f32 - 40.0).powi(2))).collect();
        let rhs = vec![4.0 * 2e-4; w * h];
        let out = poisson_fill(w, h, 1, &truth, &hole, &rhs);
        let err = out.iter().zip(&truth).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
        assert!(err < 1e-3, "{err}");
        // (the membrane, with no Laplacian, misses it by the bowl's depth)
        let flat = membrane_fill(w, h, 1, &truth, &hole);
        assert!(flat.iter().zip(&truth).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max) > 0.05);
    }

    #[test]
    fn membrane_reproduces_linear_boundary() {
        // A linear function is harmonic: the solve must reproduce it exactly inside the hole.
        let (w, h) = (80, 60);
        let unknown = disc(w, h, 40.0, 30.0, 20.0);
        let truth: Vec<f32> = (0..w * h).map(|i| 0.2 + 0.005 * (i % w) as f32 + 0.003 * (i / w) as f32).collect();
        let mut v: Vec<f32> = truth.iter().zip(&unknown).map(|(t, u)| if *u { 0.0 } else { *t }).collect();
        solve_membrane(w, h, &unknown, &mut v);
        let err = v.iter().zip(&truth).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
        assert!(err < 2e-3, "{err}");
    }
}
