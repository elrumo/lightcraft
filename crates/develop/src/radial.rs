//! A radial mask's shape between an ellipse and a rectangle (its Roundness), shared by the renderers' alphas
//! (`lightcraft_pipeline::masks`, `mask.wgsl`), the outline drawn on the photo and the press that grabs it
//! ([`crate::mask_handles`]).
//!
//! Everything is in the radial's own frame with its radii at 1: `(x, y) = (along / rx, across / ry)`. The outline at
//! roundness `k` (0..1) is the rectangle around the ellipse with its corners rounded by `k` of the radii: the
//! rectangle itself at 0, the ellipse at 1.
//!
//! **How it fades** ([`RadialFade`]). Two shapes were on the table, and each fails at 0, where the rectangle is:
//! - a superellipse (`|x|ⁿ + |y|ⁿ`, n → ∞) and the distance to a rounded box both become `max(|x|, |y|)`, whose lines of
//!   equal alpha have a corner on the diagonals: with a wide feather the light shows an X, like the lid of an envelope;
//! - and the superellipse needs two powers per pixel.
//!
//! So the fade is measured from a core instead, the part Feather leaves full: `e` is how far a point is past the core on
//! each axis (0 at it, 1 at the outline), and `r² = ex² + ey² − μ ex² ey²`. At μ = 1 that is `1 − (1 − ex²)(1 − ey²)`, the
//! two axes' fades multiplied, which is what a blurred rectangle looks like: a band as wide all along each side, corners
//! that fade evenly, no crease anywhere (a polynomial), and exactly 1 on the rectangle. At μ = 0 it is the circle. The core and
//! μ go from one to the other with the roundness so that the outline keeps its corner whatever the feather, and along the
//! axes the fade is the ellipse's own, from `1 − feather` to 1, at every roundness. It costs a pixel a few multiplications.

/// What a radial of less than full roundness needs to fade, worked out once per component (`None` from [`RadialFade::new`]
/// is the ellipse, which keeps its own arithmetic).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RadialFade {
    /// Half the core's side: what is inside on both axes is `r = 0`.
    pub core: f64,
    /// 1 / (1 − core).
    pub scale: f64,
    /// How square the corner is: 0 a circle's, 1 a rectangle's.
    pub mu: f64,
    /// Where on `r` the fade starts (it ends at 1).
    pub start: f64,
}

/// 1 − 1/√2: how far a circle's corner stays short of its square's, on each axis.
const CORNER: f64 = 1.0 - std::f64::consts::FRAC_1_SQRT_2;

/// The least feather a radial fades over (`lightcraft_pipeline::masks`): a harder edge would alias.
const MIN_FEATHER: f64 = 0.01;

/// A stored roundness (0..100) as 0..1; one that isn't a number is the ellipse.
pub fn unit_roundness(roundness: f64) -> f64 {
    if roundness.is_nan() { 1.0 } else { (roundness / 100.0).clamp(0.0, 1.0) }
}

impl RadialFade {
    /// The fade of a radial of `roundness` and `feather` (both 0..100); `None` at full roundness.
    pub fn new(roundness: f64, feather: f64) -> Option<RadialFade> {
        let k = unit_roundness(roundness);
        if k >= 1.0 {
            return None;
        }
        let f = if feather.is_nan() { MIN_FEATHER } else { (feather / 100.0).clamp(MIN_FEATHER, 1.0) };
        let core = (1.0 - f) * (1.0 - k);
        // (at least the feather: never a division by zero)
        let scale = 1.0 / (1.0 - core);
        // the outline's corner stays where the rounded rectangle has it: 2X − μX² = 1 at its middle
        let x = (1.0 - k * CORNER * scale).powi(2);
        let mu = ((2.0 * x - 1.0) / (x * x)).clamp(0.0, 1.0);
        Some(RadialFade { core, scale, mu, start: ((1.0 - f) - core) * scale })
    }

    /// The distance `r` of a point: 0 in the core, 1 on the outline and anywhere outside the rectangle.
    pub fn r(&self, x: f64, y: f64) -> f64 {
        let e = |v: f64| ((v.abs() - self.core).max(0.0) * self.scale).min(1.0).powi(2);
        let (ex, ey) = (e(x), e(y));
        (ex + ey - self.mu * ex * ey).max(0.0).sqrt()
    }
}

/// Whether a point is inside the outline at `roundness` (0..100).
pub fn inside(roundness: f64, x: f64, y: f64) -> bool {
    let k = unit_roundness(roundness);
    if k >= 1.0 {
        return x * x + y * y <= 1.0;
    }
    let (x, y) = (x.abs(), y.abs());
    let c = 1.0 - k;
    x <= 1.0 && y <= 1.0 && (x - c).max(0.0).powi(2) + (y - c).max(0.0).powi(2) <= k * k
}

/// The outline's point at `a` (radians) of its corners' arcs: the ellipse's own at full roundness, else the arc of the
/// corner in that quadrant (the straight sides are between two arcs).
pub fn outline_at(roundness: f64, a: f64) -> (f64, f64) {
    let k = unit_roundness(roundness);
    let (s, c) = a.sin_cos();
    // (on an axis: the middle of a side)
    let side = |v: f64| if v.abs() < 1e-9 { 0.0 } else { v.signum() * (1.0 - k) };
    (side(c) + k * c, side(s) + k * s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(roundness: f64, feather: f64, x: f64, y: f64) -> f64 {
        let smooth = |e0: f64, e1: f64, v: f64| {
            let t = ((v - e0) / (e1 - e0)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };
        match RadialFade::new(roundness, feather) {
            Some(f) => 1.0 - smooth(f.start, 1.0, f.r(x, y)),
            None => 1.0 - smooth(1.0 - (feather / 100.0).clamp(0.01, 1.0), 1.0, x.hypot(y)),
        }
    }

    #[test]
    fn along_the_axes_every_roundness_fades_as_the_ellipse_does() {
        for feather in [0.0, 1.0, 20.0, 50.0, 100.0] {
            for roundness in [0.0, 1.0, 35.0, 80.0, 99.9] {
                for i in 0..=120 {
                    let v = i as f64 / 100.0;
                    let want = alpha(100.0, feather, v, 0.0);
                    for got in [alpha(roundness, feather, v, 0.0), alpha(roundness, feather, 0.0, -v)] {
                        assert!((got - want).abs() < 1e-9, "roundness {roundness} feather {feather} at {v}: {got} {want}");
                    }
                }
            }
        }
    }

    #[test]
    fn zero_is_the_rectangle_and_near_a_hundred_the_ellipse() {
        // hard: in all over the rectangle, corners included, out past it
        assert!(alpha(0.0, 0.0, 0.985, 0.985) > 0.999 && alpha(0.0, 0.0, -0.985, 0.985) > 0.999);
        for feather in [0.0, 50.0, 100.0] {
            for (x, y) in [(1.001, 0.0), (0.3, 1.001), (1.2, 1.2), (5.0, 0.2), (1.0, 1.0)] {
                assert_eq!(alpha(0.0, feather, x, y), 0.0, "{feather} {x} {y}");
            }
            // no step where the ellipse's own arithmetic takes over
            for i in 0..40 {
                for j in 0..40 {
                    let (x, y) = (i as f64 / 32.0, j as f64 / 32.0);
                    let (a, b) = (alpha(99.999, feather, x, y), alpha(100.0, feather, x, y));
                    assert!((a - b).abs() < 2e-3, "{feather} {x} {y}: {a} {b}");
                }
            }
        }
    }

    #[test]
    fn less_roundness_never_takes_anything_away_and_the_family_is_continuous() {
        for feather in [0.0, 25.0, 60.0, 100.0] {
            for i in 0..=26 {
                for j in 0..=26 {
                    let (x, y) = (i as f64 / 25.0, j as f64 / 25.0);
                    let mut last = alpha(100.0, feather, x, y);
                    for k in (0..1000).rev() {
                        let a = alpha(k as f64 / 10.0, feather, x, y);
                        assert!(a >= last - 2e-3, "{feather} {x} {y} at {k}: {a} after {last}");
                        assert!((a - last).abs() < 0.12, "{feather} {x} {y} at {k}: {a} after {last}");
                        last = a;
                    }
                }
            }
        }
    }

    /// No crease on the diagonals: crossing one, the alpha's slope turns a little at a time. `max(|x|, |y|)` turns it at once.
    #[test]
    fn a_wide_feather_has_no_crease_on_the_diagonals() {
        let h = 1e-3;
        let kink = |f: &dyn Fn(f64, f64) -> f64, at: f64| {
            // the slope across the diagonal, on either side of it
            let g = |d: f64| f(at + d, at - d);
            ((g(h) - g(0.0)) / h - (g(0.0) - g(-h)) / h).abs()
        };
        for at in [0.2, 0.4, 0.6, 0.8] {
            for roundness in [0.0, 10.0, 50.0] {
                let ours = kink(&|x, y| alpha(roundness, 100.0, x, y), at);
                assert!(ours < 0.02, "{roundness} at {at}: {ours}");
            }
            let envelope = |x: f64, y: f64| 1.0 - x.abs().max(y.abs());
            assert!(kink(&envelope, at) > 1.0);
        }
    }

    /// The band Feather makes is as wide near a corner as in the middle of a side.
    #[test]
    fn a_rectangles_sides_fade_evenly() {
        for x in [0.82, 0.9, 0.97] {
            let mid = alpha(0.0, 20.0, x, 0.0);
            for y in [0.3, 0.6, 0.79] {
                assert!((alpha(0.0, 20.0, x, y) - mid).abs() < 1e-9, "{x} {y}");
            }
        }
    }

    #[test]
    fn the_outline_is_the_edge_of_what_is_inside() {
        for roundness in [0.0, 20.0, 50.0, 90.0, 100.0] {
            for i in 0..64 {
                let (x, y) = outline_at(roundness, f64::from(i) / 64.0 * std::f64::consts::TAU);
                assert!(inside(roundness, x * 0.999, y * 0.999), "{roundness} {i}");
                assert!(!inside(roundness, x * 1.001, y * 1.001), "{roundness} {i}");
                // and where a hard one ends, to about the hard edge's own width
                assert!(alpha(roundness, 0.0, x * 0.98, y * 0.98) > 0.99, "{roundness} {i}");
                assert!(alpha(roundness, 0.0, x * 1.005, y * 1.005) < 0.01, "{roundness} {i}");
            }
        }
        // the grips' places, on every outline
        assert_eq!(outline_at(0.0, 0.0), (1.0, 0.0));
        let (x, y) = outline_at(30.0, std::f64::consts::FRAC_PI_2);
        assert!(x.abs() < 1e-9 && (y - 1.0).abs() < 1e-12);
    }

    #[test]
    fn hostile_numbers_are_a_shape_all_the_same() {
        for roundness in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -50.0, 1e300] {
            for feather in [f64::NAN, f64::INFINITY, -1e300, 0.0] {
                if let Some(f) = RadialFade::new(roundness, feather) {
                    assert!([f.core, f.scale, f.mu, f.start].iter().all(|v| v.is_finite()) && f.start < 1.0, "{f:?}");
                    assert!(f.r(1e300, -1e300).is_finite() && f.r(0.0, 0.0) == 0.0);
                }
            }
        }
        assert_eq!(RadialFade::new(100.0, 50.0), None);
        assert_eq!(RadialFade::new(f64::NAN, 50.0), None);
    }
}
