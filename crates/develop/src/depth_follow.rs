//! A drawn mask part that follows the photo's depth ([`DepthFollow`]): a brush, a radial or a linear gradient that keeps
//! to the surface it was put on and lies over it as light does. The numbers here are what every renderer computes with
//! (`lightcraft_pipeline::depth_follow` is the reference, `docs/depth-masks.md` the text).
//!
//! Depths are *nearness*: 0 the farthest part of the photo, 1 the nearest. Lengths are in long-edge units.

use crate::MaskShape;
use lightcraft_geom::Point;
use serde::{Deserialize, Serialize};

/// How a drawn part of a mask follows the photo's depth. With everything off ([`DepthFollow::active`]), or on a photo with
/// no depth, the part is the plain shape.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DepthFollow {
    /// The point of the photo whose depth the part goes by; `None`: its own pin ([`crate::mask_handles::pin`]), so it
    /// takes the depth of wherever it is moved to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<Point>,
    /// Depth Reach 0..100: how far in front of and behind that depth the part applies ([`DepthFollow::range`]); 100 is
    /// every depth.
    pub reach: f64,
    /// Follow Surface 0..100: how much the shape bends with the surface, as a beam of light from [`Self::angle`] would.
    pub wrap: f64,
    /// Shading 0..100: how much less a surface turned away from the light takes.
    pub shading: f64,
    /// Where the light comes from: degrees clockwise from the top of the photo, −180..180.
    pub angle: f64,
}

impl Default for DepthFollow {
    fn default() -> Self {
        DepthFollow { at: None, reach: 100.0, wrap: 0.0, shading: 0.0, angle: 0.0 }
    }
}

/// How far the shape moves (long edges) for a surface a whole depth range nearer than the part's own, at Follow Surface
/// 100. A photo's depths run from its background to its nearest part, so a face's own relief is a small share of them.
pub const WRAP_MAX: f64 = 2.0;
/// How deep the scene is taken to be for the shading, farthest to nearest, in long edges.
pub const SHADE_DEPTH: f32 = 1.0;
/// The least range Depth Reach leaves, in nearness: a few steps of an 8-bit depth.
pub const RANGE_MIN: f64 = 0.02;

/// `v` (0..100) as 0..1; `none` when it isn't a number.
fn unit(v: f64, none: f64) -> f64 {
    if v.is_nan() { none } else { (v / 100.0).clamp(0.0, 1.0) }
}

impl DepthFollow {
    /// Whether it changes anything.
    pub fn active(&self) -> bool {
        self.range().is_some() || self.lean() > 0.0 || self.shade() > 0.0
    }

    /// How far from its own depth (in nearness, each way) the part has faded out; it is whole up to half of it. `None` at
    /// Depth Reach 100, which leaves no depth out. Quadratic: a face's relief is graded finely, a room coarsely.
    pub fn range(&self) -> Option<f64> {
        let k = unit(self.reach, 1.0);
        (k < 1.0).then(|| (2.0 * k * k).max(RANGE_MIN))
    }

    /// How far the shape moves (long edges) per unit of nearness.
    pub fn lean(&self) -> f64 {
        WRAP_MAX * unit(self.wrap, 0.0)
    }

    /// Shading as 0..1.
    pub fn shade(&self) -> f32 {
        unit(self.shading, 0.0) as f32
    }

    /// The way to the light on the photo: a unit vector, x right and y down.
    pub fn light(&self) -> [f64; 2] {
        let a = if self.angle.is_finite() { self.angle.to_radians() } else { 0.0 };
        [a.sin(), -a.cos()]
    }

    /// What Add Mask gives a new part of `shape`'s kind that follows depth: it keeps to its surface; a gradient also bends
    /// and shades as light from the upper left does over a face, while a brush lands where it is painted.
    pub fn for_new(shape: &MaskShape) -> DepthFollow {
        let brush = matches!(shape, MaskShape::Brush { .. });
        DepthFollow { at: None, reach: 30.0, wrap: if brush { 0.0 } else { 40.0 }, shading: if brush { 40.0 } else { 75.0 }, angle: -60.0 }
    }

    /// It on the photo after a turn (`quarters` quarter turns clockwise, a mirror first when `flip`); its point is moved
    /// by the caller, as the shape's are.
    pub fn turned(&mut self, flip: bool, quarters: f64) {
        let a = if flip { -self.angle } else { self.angle };
        self.angle = (a + 90.0 * quarters + 180.0).rem_euclid(360.0) - 180.0;
    }
}

/// How much of a part is left on a surface `delta` (nearness) from its depth, for the range `range`
/// ([`DepthFollow::range`]): all of it up to half the range, none past it.
pub fn reach_weight(delta: f32, range: f32) -> f32 {
    let t = ((delta.abs() - 0.5 * range) / (0.5 * range)).clamp(0.0, 1.0);
    1.0 - t * t * (3.0 - 2.0 * t)
}

/// How much light a surface takes from the light at `light` ([`DepthFollow::light`]), 45° up from the photo, against one
/// that faces the photo: `slope` is its nearness's change per long edge, x right and y down. 1 facing it, 0 turned away.
pub fn facing(slope: [f32; 2], light: [f32; 2]) -> f32 {
    let (gx, gy) = (SHADE_DEPTH * slope[0], SHADE_DEPTH * slope[1]);
    ((1.0 - (gx * light[0] + gy * light[1])) / (1.0 + gx * gx + gy * gy).sqrt()).clamp(0.0, 1.0)
}

/// Whether a part of this shape can follow depth: the drawn ones.
pub fn can_follow(shape: &MaskShape) -> bool {
    matches!(shape, MaskShape::Brush { .. } | MaskShape::Radial { .. } | MaskShape::Linear { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_changes_nothing_and_each_control_turns_it_on() {
        let off = DepthFollow::default();
        assert!(!off.active());
        assert!(!DepthFollow { angle: 70.0, at: Some(Point::new(0.2, 0.2)), ..off }.active(), "where the light is changes nothing on its own");
        assert!(DepthFollow { reach: 99.0, ..off }.active());
        assert!(DepthFollow { wrap: 1.0, ..off }.active());
        assert!(DepthFollow { shading: 1.0, ..off }.active());
        let bad = DepthFollow { at: None, reach: f64::NAN, wrap: f64::NAN, shading: f64::NAN, angle: f64::NAN };
        assert!(!bad.active() && bad.light() == [0.0, -1.0]);
    }

    #[test]
    fn the_reach_is_whole_near_its_depth_and_gone_past_its_range() {
        let r = DepthFollow { reach: 30.0, ..Default::default() }.range().unwrap() as f32;
        assert!((r - 0.18).abs() < 1e-6);
        for d in [0.0, 0.05, -0.05, 0.089] {
            assert!(reach_weight(d, r) > 0.999, "{d}");
        }
        assert_eq!((reach_weight(0.18, r), reach_weight(-0.4, r)), (0.0, 0.0));
        let mid = reach_weight(0.135, r);
        assert!((mid - 0.5).abs() < 1e-3, "{mid}");
        // wide open: the whole of the photo's depths, whichever the part is at
        assert_eq!(DepthFollow { reach: 100.0, ..Default::default() }.range(), None);
        let wide = DepthFollow { reach: 99.9, ..Default::default() }.range().unwrap() as f32;
        assert!(reach_weight(0.99, wide) > 0.999);
    }

    #[test]
    fn a_surface_facing_the_light_takes_it_and_one_turned_away_does_not() {
        let left = DepthFollow { angle: -90.0, ..Default::default() }.light();
        assert!((left[0] + 1.0).abs() < 1e-12 && left[1].abs() < 1e-12);
        let left = left.map(|v| v as f32);
        assert_eq!(facing([0.0, 0.0], left), 1.0, "flat");
        // nearer to the right: it slopes up away from the light, so it faces it
        assert!(facing([0.8, 0.0], left) > 0.999);
        assert!(facing([-0.5, 0.0], left) < 0.5);
        assert_eq!(facing([-1.5, 0.0], left), 0.0);
    }

    #[test]
    fn a_quarter_turn_turns_the_light() {
        let mut d = DepthFollow { angle: -45.0, ..Default::default() };
        d.turned(false, 1.0);
        assert_eq!(d.angle, 45.0);
        d.turned(true, 0.0);
        assert_eq!(d.angle, -45.0);
        d.turned(false, 3.0);
        assert_eq!(d.angle, -135.0);
    }

    #[test]
    fn a_part_without_it_is_stored_as_before() {
        let part = crate::MaskComponent {
            name: None,
            op: crate::MaskOp::Add,
            invert: false,
            shape: MaskShape::Linear { start: Point::new(0.0, 0.0), end: Point::new(0.0, 1.0) },
            depth: None,
        };
        let v = serde_json::to_value(&part).unwrap();
        assert!(v.get("depth").is_none(), "{v}");
        let with = crate::MaskComponent { depth: Some(DepthFollow::for_new(&part.shape)), ..part.clone() };
        let v = serde_json::to_value(&with).unwrap();
        assert_eq!(v["depth"], serde_json::json!({"reach": 30.0, "wrap": 40.0, "shading": 75.0, "angle": -60.0}));
        assert_eq!(serde_json::from_value::<crate::MaskComponent>(v).unwrap(), with);
        // (fields a later build adds or leaves out read as off)
        let v = serde_json::json!({"shape": {"kind": "subject"}, "depth": {"at": {"x": 0.5, "y": 0.25}, "later": 1}});
        let read: crate::MaskComponent = serde_json::from_value(v).unwrap();
        assert_eq!(read.depth, Some(DepthFollow { at: Some(Point::new(0.5, 0.25)), ..Default::default() }));
        assert!(read.follows().is_none());
    }
}
