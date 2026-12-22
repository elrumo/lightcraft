//! The camera's local tone mapping: a raw's DNG `ProfileGainTableMap` (Apple ProRAW), rendered
//! when the photo's Profile option "Camera local tone mapping" is on (the default; off renders
//! ProRAW as Lightroom Classic does, without it: see `lightcraft_raw::profile`).
//!
//! The map is a per-pixel gain that depends on the pixel's position in the raw's active area and
//! on its colour after the baseline exposure (linear ProPhoto). The source the pipeline gets is
//! exactly that colour (scene-linear Rec.2020 after the baseline exposure), so the gain is
//! evaluated here, on the resampled source at output resolution: a preview colours only the pixels
//! it shows. A gain multiplies R, G and B alike, so it commutes with the white balance (a matrix)
//! that follows. Files that also carry a `ProfileLookTable` get the gain after the table instead of
//! before it (DNG 1.7.1); Apple ProRAW has none.

use lightcraft_color::{D50, D65, PROPHOTO, REC2020, bradford};
use lightcraft_geom::Point;
use lightcraft_raster::Rgb32f;
use lightcraft_raw::gaintable::{GainTableMap, GainTableMapApply, SourcePlacement};

use crate::{Plan, SourceInfo};
use lightcraft_develop::DevelopSettings;

/// A raw's gain table map and where its developed source sits in the active area (a smart preview carries it).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LocalTone {
    pub map: GainTableMap,
    pub placement: SourcePlacement,
}

/// Whether the render applies the source's local tone mapping.
pub fn enabled(info: &SourceInfo, s: &DevelopSettings) -> bool {
    // (not on a film negative: the camera's tone mapping of the negative would fight its conversion)
    s.profile.camera_local_tone && info.raw && info.local_tone.is_some() && !crate::negative::density_active(s)
}

/// Multiply the resampled, not yet white-balanced source `img` (the output frame of `p`) by the
/// local tone gain at each pixel. Blank canvas (outside a lens / perspective warp) is left alone, except
/// with Generative Expand, whose new area is rendered like the photo: it takes the gain of the photo's
/// nearest edge (the table repeats its edge tables), as it does when no warp is in the way.
pub fn apply(img: &mut Rgb32f, info: &SourceInfo, p: &Plan<'_>) {
    apply_in(img, info, &p.settings, &p.frame);
}

/// [`apply`] to `img`, the output of `frame` under settings `s`.
pub(crate) fn apply_in(img: &mut Rgb32f, info: &SourceInfo, s: &DevelopSettings, frame: &crate::geometry::Frame) {
    let (w, h) = (img.width, img.height);
    let Some(gains) = Gains::of(info, s, frame, w, h) else { return };
    crate::for_rows(&mut img.data, w, |y, row| {
        for (x, px) in row.iter_mut().enumerate() {
            if let Some(g) = gains.at(x, y, *px) {
                *px = px.map(|c| c * g);
            }
        }
    });
}

/// The local tone gain of the pixels of a `w × h` render of a plan: what [`apply`] multiplies each pixel by, for a
/// generated fill stored in the light before it too ([`crate::spots`]).
pub struct Gains<'a> {
    lt: &'a LocalTone,
    eval: lightcraft_raw::gaintable::GainEval<'a>,
    frame: &'a crate::geometry::Frame,
    o2t: lightcraft_geom::Affine,
    user: lightcraft_geom::Orientation,
    expands: bool,
    to_prophoto: [[f32; 3]; 3],
}

impl<'a> Gains<'a> {
    /// `None` when the render applies no local tone mapping.
    pub fn new(info: &'a SourceInfo, p: &'a Plan<'_>, w: usize, h: usize) -> Option<Gains<'a>> {
        Gains::of(info, &p.settings, &p.frame, w, h)
    }

    /// [`Gains::new`] for the `w × h` output of `frame` under settings `s`.
    fn of(info: &'a SourceInfo, s: &DevelopSettings, frame: &'a crate::geometry::Frame, w: usize, h: usize) -> Option<Gains<'a>> {
        let lt = info.local_tone.as_deref().filter(|_| enabled(info, s))?;
        let eval = lt.map.evaluator()?;
        Some(Gains {
            lt,
            eval,
            frame,
            o2t: frame.out_to_oriented(w, h),
            user: frame.orient.inverse(),
            expands: frame.expands(),
            to_prophoto: PROPHOTO.from_xyz().mul(&bradford(D65, D50)).mul(&REC2020.to_xyz()).to_f32(),
        })
    }

    /// The gain at output pixel `(x, y)` for its colour `px` (linear Rec.2020); `None` for blank canvas.
    #[inline]
    pub fn at(&self, x: usize, y: usize, px: [f32; 3]) -> Option<f32> {
        let frame = self.frame;
        let (ow, oh) = (frame.ow.max(1e-9), frame.oh.max(1e-9));
        // output pixel → user-oriented source px → EXIF-oriented source (0..1) → active area
        let flat = || self.o2t.apply(Point::new(x as f64 + 0.5, y as f64 + 0.5));
        let s = match &frame.warp {
            Some(wp) => match wp.frame(&self.o2t, x, y) {
                Some((_, s)) => s,
                None if self.expands => Some(wp.source_pos(&self.o2t, x, y)).filter(|s| s.x.is_finite() && s.y.is_finite()).unwrap_or_else(flat),
                None => return None,
            },
            None => flat(),
        };
        let (u, v) = self.user.map(s.x / ow, s.y / oh, 1.0, 1.0);
        let (ax, ay) = self.lt.placement.active(u, v);
        let m = &self.to_prophoto;
        let q: [f32; 3] = std::array::from_fn(|i| m[i][0] * px[0] + m[i][1] * px[1] + m[i][2] * px[2]);
        Some(self.eval.gain(q, ax, ay))
    }
}
