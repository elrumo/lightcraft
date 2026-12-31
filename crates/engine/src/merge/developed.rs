//! A panorama's photos as a native frontend's own raw decoder developed them ([`MergeJob::with_developed`]).
//!
//! The merge stitches the frontend's pixels, and everything else stays as when it decodes the raws itself: the camera's
//! colour tags, white balance and starting look the merged DNG is written with. The two decoders are both linear in the
//! camera's RGB, so their pictures of one photo differ by a 3 × 3 matrix. It is fitted once for the whole panorama, from the
//! mean colours of a coarse grid of cells of every photo, in this library's small decode and in the developed picture, and
//! brings the developed pixels into the camera colour the tags describe. When it can't be found (another frame, another
//! picture), the merge decodes the raws itself.

use std::fs::File;
use std::sync::Arc;

use lightcraft_color::Mat3;
use lightcraft_merge::pano::Photo;
use lightcraft_merge::{Frame, FrameColor};
use lightcraft_raster::Rgb32f;
use serde::{Deserialize, Serialize};

use super::{MergeJob, MergeKind, PREVIEW_EDGE, ProgressFn, room_for_another};
use crate::{EngineError, Result};

/// One of a panorama's photos as a frontend's own raw decoder developed it, at full size.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Developed {
    /// The photo's id.
    pub id: u64,
    /// The picture: a float TIFF, upright, in linear light. All of a panorama's are balanced for one white and drawn at one
    /// brightness, whatever that is.
    pub path: String,
}

/// Most pixels of a [`Developed`] photo.
const MAX_PIXELS: u64 = 150_000_000;

/// Cells of the grid along a photo's long and short edge. (Coarse: the two decoders may cut the frame a few pixels apart.)
const LONG: usize = 24;
const SHORT: usize = 16;

/// Fewest cells a fit may stand on, and the largest median relative error it may have.
const MIN_CELLS: usize = 24;
const MAX_ERROR: f64 = 0.12;

/// How much the fit leans on the colour the camera's own tags give, per cell: colours the photos hardly show (a deviation
/// from grey under about 3 %) go by the tags.
const PRIOR: f64 = 1e-3;

/// The same cell of one photo in this library's decode (camera RGB) and in the developed picture (linear Rec.2020).
#[derive(Clone, Copy, Debug)]
struct Pair {
    camera: [f64; 3],
    developed: [f64; 3],
}

impl MergeJob {
    /// The merge with its photos as a frontend's own decoder `developed` them. All of them or none: photos of two
    /// decoders would differ in size, noise and lens correction from one part of the panorama to the next. Only a panorama
    /// takes them: an HDR merge reads the sensor's own values, to know where each exposure is clipped. The files are
    /// opened here, so the caller may delete them at once where the system lets an open file go.
    pub fn with_developed(mut self, developed: &[Developed]) -> Result<MergeJob> {
        let refuse = |why: String| EngineError::Other(format!("developed photos: {why}"));
        if developed.is_empty() {
            return Ok(self);
        }
        if !matches!(self.kind, MergeKind::Panorama { .. }) || self.preview.is_some() {
            return Err(refuse("only a full panorama merge takes them".into()));
        }
        let open = |(id, path): &(lightcraft_catalog::PhotoId, String)| {
            let d = developed.iter().find(|d| d.id == id.0).ok_or_else(|| refuse(format!("none for {path}")))?;
            File::open(&d.path).map(Arc::new).map_err(|e| refuse(format!("{}: {e}", d.path)))
        };
        self.developed = self.sources.iter().map(open).collect::<Result<_>>()?;
        Ok(self)
    }

    /// The photos with the developed pixels, upright and in their camera's colour. `None`: there are none, or they don't
    /// fit this library's own decode of the photos.
    pub(super) fn load_developed(&self, progress: &ProgressFn, span: (f32, f32)) -> std::result::Result<Option<Vec<Photo>>, String> {
        let n = self.developed.len();
        if n == 0 || n != self.sources.len() {
            return Ok(None);
        }
        let step = |k: usize| progress(span.0 + (span.1 - span.0) * k as f32 / n as f32, "Reading photos");
        let (mut photos, mut pairs, mut from) = (Vec::with_capacity(n), Vec::new(), None);
        for (k, ((_, path), file)) in self.sources.iter().zip(&self.developed).enumerate() {
            if !step(k) {
                return Err("cancelled".into());
            }
            let bytes = (self.read)(path)?;
            let mut about = lightcraft_merge::load_frame_with(&bytes, Some(PREVIEW_EDGE), true, &crate::camera_preview::starting_colour_tags)
                .map_err(|e| format!("{path}: {e}"))?;
            drop(bytes);
            let Some(picture) = picture(file).filter(|p| same_shape(p, &about.image)) else { return Ok(None) };
            if from.is_none() {
                from = Balanced::of(&about);
            }
            pairs.extend(cells(&about.image, about.clip, &picture));
            let px = picture.data.len();
            about.image = picture;
            photos.push(Photo::from(about));
            if k + 1 < n {
                room_for_another(px, lightcraft_sysmem::available_memory())?;
            }
        }
        let Some(to_camera) = from.and_then(|b| b.fit(&pairs)) else { return Ok(None) };
        photos.iter_mut().for_each(|p| p.recolour(&to_camera));
        Ok(if step(n) { Some(photos) } else { return Err("cancelled".into()) })
    }
}

/// The developed picture in `file`, in linear Rec.2020; `None` when it can't be read.
fn picture(mut file: &File) -> Option<Rgb32f> {
    use std::io::{Read, Seek, SeekFrom};
    let mut tiff = Vec::new();
    file.seek(SeekFrom::Start(0)).and_then(|_| file.read_to_end(&mut tiff)).ok()?;
    let options = lightcraft_codecs::DecodeOptions { max_size: None, max_pixels: MAX_PIXELS, half: false };
    let decoded = lightcraft_codecs::decode(&tiff, options).ok()?;
    drop(tiff);
    let mut picture = decoded.into_working();
    lightcraft_raster::par_rows(&mut picture.data, picture.width.max(1), |_, row| {
        row.iter_mut().flatten().filter(|v| !v.is_finite()).for_each(|v| *v = 0.0);
    });
    Some(picture)
}

/// Whether two pictures of a photo show the same frame, as far as their shapes say (3 %).
fn same_shape(a: &Rgb32f, b: &Rgb32f) -> bool {
    let (a, b) = ([a.width, a.height].map(|v| v as f64), [b.width, b.height].map(|v| v as f64));
    let (one, two) = (a[0] * b[1], a[1] * b[0]);
    one > 0.0 && two > 0.0 && (one / two - 1.0).abs() < 0.03
}

/// The mean colours of the same cells of a photo in `camera` (this library's decode, saturated from `clip`) and in the
/// `developed` picture. Cells with a saturated pixel are left out: each decoder rebuilds those its own way.
fn cells(camera: &Rgb32f, clip: f32, developed: &Rgb32f) -> Vec<Pair> {
    let (across, down) = if camera.width >= camera.height { (LONG, SHORT) } else { (SHORT, LONG) };
    let mean = |img: &Rgb32f, u: usize, v: usize| {
        let (x, y) = (span_of(img.width, across, u), span_of(img.height, down, v));
        // (some 40 samples a side say enough of a cell of a full-size picture)
        let (sx, sy) = ((x.len() / 40).max(1), (y.len() / 40).max(1));
        let (mut sum, mut n, mut most) = ([0.0f64; 3], 0usize, 0.0f32);
        for row in y.step_by(sy) {
            for p in img.row(row).get(x.clone()).unwrap_or_default().iter().step_by(sx) {
                sum.iter_mut().zip(p).for_each(|(s, v)| *s += f64::from(*v));
                most = p.iter().fold(most, |m, v| m.max(*v));
                n += 1;
            }
        }
        (n > 0).then(|| (sum.map(|s| s / n as f64), most))
    };
    let cell = |(u, v): (usize, usize)| {
        let (camera, most) = mean(camera, u, v)?;
        let (developed, _) = mean(developed, u, v)?;
        (most < clip * 0.9).then_some(Pair { camera, developed })
    };
    (0..down).flat_map(|v| (0..across).map(move |u| (u, v))).filter_map(cell).collect()
}

/// The pixels of cell `k` of `n` along an edge of `len`.
fn span_of(len: usize, n: usize, k: usize) -> std::ops::Range<usize> {
    len * k / n..len * (k + 1) / n
}

/// A camera's white balance and colour as its tags have them.
struct Balanced {
    /// The multipliers that balance camera RGB.
    wb: [f64; 3],
    /// Linear Rec.2020 → balanced camera RGB.
    from_rec2020: Mat3,
}

impl Balanced {
    fn of(frame: &Frame) -> Option<Balanced> {
        let FrameColor::Camera(color) = &frame.color else { return None };
        let white = lightcraft_raw::color::as_shot_white_of(color, frame.wb_multipliers);
        let t = lightcraft_raw::color::camera_transform_of(color, white);
        let wb = t.wb.map(f64::from);
        let from_rec2020 = t.matrix.inverse()?;
        (wb.iter().all(|v| v.is_finite() && *v > 1e-6) && from_rec2020.0.iter().flatten().all(|v| v.is_finite()))
            .then_some(Balanced { wb, from_rec2020 })
    }

    /// The matrix from the developed pictures' linear Rec.2020 to camera RGB; `None` when the cells don't agree on one.
    ///
    /// It is the tags' own colour and a correction to it, fitted in balanced camera RGB, where a grey has three equal
    /// channels and no channel outweighs another.
    fn fit(&self, pairs: &[Pair]) -> Option<Mat3> {
        let mut cells: Vec<([f64; 3], [f64; 3])> = pairs
            .iter()
            .map(|p| (self.from_rec2020.apply(p.developed), std::array::from_fn(|i| p.camera[i] * self.wb[i])))
            .filter(|(x, y)| light(x) > 0.0 && light(y) > 0.0)
            .collect();
        // the darkest are the most noise
        let floor = median(cells.iter().map(|(_, y)| light(y)))? * 0.1;
        cells.retain(|(_, y)| light(y) > floor);
        let mut m = Mat3::IDENTITY;
        for last in [false, false, true] {
            if cells.len() < MIN_CELLS {
                return None;
            }
            m = correction(&cells)?;
            if !last {
                // without the fifth that fit worst: an edge the two frames cut differently, a highlight
                let cut = quantile(cells.iter().map(|c| error(&m, c)), 0.8)?;
                cells.retain(|c| error(&m, c) <= cut);
            }
        }
        let off = median(cells.iter().map(|c| error(&m, c)))?;
        let unbalance = Mat3::diag(1.0 / self.wb[0], 1.0 / self.wb[1], 1.0 / self.wb[2]);
        let out = unbalance.mul(&m).mul(&self.from_rec2020);
        (off <= MAX_ERROR && m.determinant() > 0.0 && out.0.iter().flatten().all(|v| v.is_finite())).then_some(out)
    }
}

fn light(c: &[f64; 3]) -> f64 {
    (c[0] + c[1] + c[2]) / 3.0
}

/// How far `m` misses a cell, as a share of its light.
fn error(m: &Mat3, (x, y): &([f64; 3], [f64; 3])) -> f64 {
    let got = m.apply(*x);
    let d2: f64 = got.iter().zip(y).map(|(a, b)| (a - b) * (a - b)).sum();
    (d2 / 3.0).sqrt() / light(y)
}

/// The matrix `m` of `y ≈ m x` over `cells`, each counted relative to its own light, held to the plain factor between the
/// two pictures where the cells say little ([`PRIOR`]).
fn correction(cells: &[([f64; 3], [f64; 3])]) -> Option<Mat3> {
    let gain = median(cells.iter().map(|(x, y)| light(y) / light(x)))?;
    let hold = PRIOR * cells.len() as f64;
    // normal equations of the cells scaled to a light of 1 in both
    let mut xx = Mat3::diag(hold, hold, hold);
    let mut yx = Mat3::diag(hold, hold, hold);
    for (x, y) in cells {
        let w = 1.0 / light(y);
        let (x, y) = (x.map(|v| v * gain * w), y.map(|v| v * w));
        for i in 0..3 {
            for j in 0..3 {
                xx.0[i][j] += x[i] * x[j];
                yx.0[i][j] += y[i] * x[j];
            }
        }
    }
    Some(yx.mul(&xx.inverse()?).mul(&Mat3::diag(gain, gain, gain)))
}

fn median(values: impl Iterator<Item = f64>) -> Option<f64> {
    quantile(values, 0.5)
}

/// The value `share` of the way up the sorted `values`; `None` without any, or when it is no number.
fn quantile(values: impl Iterator<Item = f64>, share: f64) -> Option<f64> {
    let mut v: Vec<f64> = values.collect();
    v.sort_by(f64::total_cmp);
    let at = (v.len().saturating_sub(1) as f64 * share).round() as usize;
    v.get(at).copied().filter(|q| q.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A camera whose balanced colour is not the developed picture's, with a warm light.
    fn camera() -> Balanced {
        let m = Mat3([[0.7, 0.25, 0.05], [0.15, 0.8, 0.05], [0.05, 0.3, 0.65]]);
        Balanced { wb: [2.0, 1.0, 1.5], from_rec2020: m }
    }

    fn close(a: &Mat3, b: &Mat3, within: f64) -> bool {
        a.0.iter().flatten().zip(b.0.iter().flatten()).all(|(a, b)| (a - b).abs() < within)
    }

    /// The other decoder's colour differs from the tags' by a matrix, which the cells give back; a fifth of them that show
    /// something else don't move it. Photos without colours take the tags' own, and their brightness from the cells.
    #[test]
    fn the_matrix_between_two_decoders_is_found() {
        let b = camera();
        let theirs = Mat3([[1.1, -0.08, 0.02], [0.03, 0.95, 0.04], [-0.02, 0.1, 0.97]]).mul(&Mat3::diag(0.6, 0.6, 0.6));
        let truth = Mat3::diag(0.5, 1.0, 1.0 / 1.5).mul(&theirs).mul(&b.from_rec2020);
        let colour = |i: usize| [0.1 + (i % 7) as f64 * 0.05, 0.12 + (i % 5) as f64 * 0.06, 0.1 + (i % 11) as f64 * 0.04];
        let mut pairs: Vec<Pair> = (0..384).map(colour).map(|c| Pair { developed: c, camera: truth.apply(c) }).collect();
        for p in pairs.iter_mut().step_by(6) {
            p.camera = [0.3, 0.1, 0.4];
        }
        let m = b.fit(&pairs).unwrap();
        assert!(close(&m, &truth, 0.01), "{m:?} {truth:?}");

        let plain = Mat3::diag(0.5, 1.0, 1.0 / 1.5).mul(&b.from_rec2020);
        let greys: Vec<Pair> =
            (1..200).map(|i| [i as f64 / 400.0; 3]).map(|c| Pair { developed: c, camera: plain.apply(c).map(|v| v * 0.7) }).collect();
        let m = b.fit(&greys).unwrap();
        assert!(close(&m, &plain.mul(&Mat3::diag(0.7, 0.7, 0.7)), 1e-6), "{m:?}");
    }

    /// Pictures of two different things, too few cells, black ones and no numbers have no matrix.
    #[test]
    fn pictures_that_differ_have_no_matrix() {
        let b = camera();
        let other: Vec<Pair> = (0..384)
            .map(|i| Pair { developed: [0.1 + (i % 7) as f64 * 0.1; 3], camera: [0.1 + (i % 11) as f64 * 0.08, 0.2, 0.1 + (i % 5) as f64 * 0.2] })
            .collect();
        assert!(b.fit(&other).is_none());
        assert!(b.fit(&other[..10]).is_none() && b.fit(&[]).is_none());
        for c in [0.0, f64::NAN] {
            assert!(b.fit(&vec![Pair { developed: [c; 3], camera: [c; 3] }; 400]).is_none());
        }
    }

    #[test]
    fn cells_leave_out_what_is_saturated() {
        let camera = Rgb32f::from_fn(240, 160, |x, _| if x < 120 { [0.25; 3] } else { [1.0, 0.5, 0.5] });
        let developed = Rgb32f::from_fn(480, 322, |x, _| if x < 240 { [0.5; 3] } else { [3.0; 3] });
        assert!(same_shape(&camera, &developed));
        let c = cells(&camera, 1.0, &developed);
        assert_eq!(c.len(), LONG / 2 * SHORT);
        assert!(c.iter().all(|p| (p.camera[0] - 0.25).abs() < 1e-6 && (p.developed[0] - 0.5).abs() < 1e-6));
        // turned, of another shape, and with nothing in it
        assert!(!same_shape(&camera, &Rgb32f::new(322, 480)) && !same_shape(&camera, &Rgb32f::new(480, 270)));
        assert!(!same_shape(&camera, &Rgb32f::new(0, 0)));
        assert!(cells(&Rgb32f::new(3, 2), 1.0, &Rgb32f::new(3, 2)).len() < MIN_CELLS);
    }
}
