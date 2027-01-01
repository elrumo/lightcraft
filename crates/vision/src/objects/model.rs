//! YOLOX (Megvii, Apache-2.0) on `rten`, a pure-Rust ONNX runtime: boxes around the everyday things of COCO's 80
//! classes. Our own code reading the published model's input and output conventions.
//!
//! The model takes a fixed square BGR picture (values 0–255): the photo is shrunk to fit its top left corner, the rest
//! is grey. For every cell of three strides it answers a box (offsets from the cell, log size), how sure it is that
//! something is there and how sure it is of each class. Boxes of one class that overlap a better one are dropped.

use std::path::Path;

use lightcraft_raster::resample::{self, Filter};
use lightcraft_raster::{Image, Rgb32f, Rgba8};
use rten::{Dimension, Model, ModelOptions, NodeId, ValueView};
use rten_tensor::AsView;

use super::{CLASSES, Detection, ENGINE, MODEL_FILE, ObjectEngine, SCORE_FLOOR};
use crate::Error;

const STRIDES: [usize; 3] = [8, 16, 32];
/// The grey around the picture, as the model was trained.
const PAD: f32 = 114.0;
/// Two boxes of one class overlapping more than this are one thing.
const NMS_IOU: f32 = 0.45;
/// Input sides the loader accepts (the published models are 416 or 640).
const SIDES: std::ops::RangeInclusive<usize> = 64..=1280;
/// Largest photo accepted, in pixels.
const MAX_PIXELS: usize = 64 << 20;
/// Numbers per cell: the box, the objectness and the classes.
const STEP: usize = 5 + CLASSES.len();

/// The detector, loaded.
pub struct Yolox {
    model: Model,
    input: NodeId,
    output: NodeId,
    side: usize,
}

/// Whether `dir` holds the file [`Yolox::load`] reads.
pub fn is_model_dir(dir: &Path) -> bool {
    dir.join(MODEL_FILE).is_file()
}

impl Yolox {
    pub fn load(dir: &Path) -> Result<Yolox, Error> {
        if !is_model_dir(dir) {
            return Err(Error::Missing(dir.to_path_buf()));
        }
        let bytes = std::fs::read(dir.join(MODEL_FILE)).map_err(|e| Error::Model(format!("{MODEL_FILE}: {e}")))?;
        Yolox::from_bytes(bytes)
    }

    /// The model in `bytes` (ONNX).
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Yolox, Error> {
        let bad = |e: &dyn std::fmt::Display| Error::Model(format!("object detector: {e}"));
        let model = ModelOptions::with_all_ops().load(bytes).map_err(|e| bad(&e))?;
        let input = model.input_ids().first().copied().ok_or_else(|| bad(&"the model has no input"))?;
        let output = model.output_ids().first().copied().ok_or_else(|| bad(&"the model has no output"))?;
        let side = match model.node_info(input).and_then(|n| n.shape()).as_deref() {
            Some([_, Dimension::Fixed(3), Dimension::Fixed(h), Dimension::Fixed(w)]) if h == w && SIDES.contains(h) && h % 32 == 0 => *h,
            _ => return Err(bad(&"the model's input isn't a square picture")),
        };
        let detector = Yolox { model, input, output, side };
        // (once on blank input, so that the first photo doesn't pay for preparing the weights)
        detector.run(&vec![PAD; 3 * side * side])?;
        Ok(detector)
    }

    /// The input square's side, in pixels: a photo is best given at least this large.
    pub fn side(&self) -> usize {
        self.side
    }

    fn run(&self, input: &[f32]) -> Result<Vec<f32>, Error> {
        let bad = |e: &dyn std::fmt::Display| Error::Model(format!("object detector: {e}"));
        let view = ValueView::from_shape([1, 3, self.side, self.side], input).map_err(|e| bad(&e))?;
        let out = self.model.run(vec![(self.input, view.into())], &[self.output], crate::run_options()).map_err(|e| bad(&e))?;
        out.first().and_then(|v| v.as_tensor_view::<f32>()).map(|t| t.to_vec()).ok_or_else(|| bad(&"its answer isn't numbers"))
    }

    /// Everything it sees in a photo (display-referred, any size) with a score of at least [`SCORE_FLOOR`], most certain
    /// first.
    pub fn detect(&self, img: &Rgba8) -> Result<Vec<Detection>, Error> {
        let n = img.width.checked_mul(img.height).filter(|&n| n > 0 && n <= MAX_PIXELS && n == img.data.len());
        if n.is_none() {
            return Err(Error::Invalid("image size"));
        }
        let (w, h, side) = (img.width as f32, img.height as f32, self.side);
        let scale = side as f32 / w.max(h);
        let (tw, th) = (((w * scale).round() as usize).clamp(1, side), ((h * scale).round() as usize).clamp(1, side));
        let rgb: Rgb32f =
            Image { width: img.width, height: img.height, data: img.data.iter().map(|&[r, g, b, _]| [r, g, b].map(f32::from)).collect() };
        let small = resample::resize(&rgb, tw, th, Filter::Bilinear);
        let plane = side * side;
        let mut input = vec![PAD; 3 * plane];
        for (y, row) in small.data.chunks_exact(tw).enumerate().take(th) {
            for (k, channel) in input.chunks_exact_mut(plane).enumerate() {
                let Some(out) = channel.get_mut(y * side..y * side + tw) else { continue };
                for (o, px) in out.iter_mut().zip(row) {
                    // BGR
                    *o = px.get(2 - k).copied().unwrap_or(PAD);
                }
            }
        }
        let mut found = nms(decode(&self.run(&input)?, side)?);
        for d in &mut found {
            let [x0, y0, x1, y1] = d.rect.map(|v| v / scale);
            d.rect = [(x0 / w).clamp(0.0, 1.0), (y0 / h).clamp(0.0, 1.0), (x1 / w).clamp(0.0, 1.0), (y1 / h).clamp(0.0, 1.0)];
        }
        // (a box wholly in the grey is no thing of the photo's)
        found.retain(|d| d.rect[2] > d.rect[0] && d.rect[3] > d.rect[1]);
        Ok(found)
    }
}

impl ObjectEngine for Yolox {
    fn engine(&self) -> &str {
        ENGINE
    }

    fn objects(&self, img: &Rgba8) -> Result<Vec<Detection>, Error> {
        self.detect(img)
    }
}

/// The model's answer for a `side`×`side` input, as boxes in its pixels.
fn decode(out: &[f32], side: usize) -> Result<Vec<Detection>, Error> {
    let cells: usize = STRIDES.iter().map(|s| (side / s) * (side / s)).sum();
    if out.len() != cells * STEP {
        return Err(Error::Model("the object detector's answer has the wrong size".into()));
    }
    let at = STRIDES.into_iter().flat_map(|s| {
        let cols = side / s;
        (0..cols * cols).map(move |i| ((i % cols) as f32, (i / cols) as f32, s as f32))
    });
    let mut found = Vec::new();
    for (cell, (col, row, stride)) in out.chunks_exact(STEP).zip(at) {
        let &[x, y, lw, lh, there, ref classes @ ..] = cell else { continue };
        if there.is_nan() || there < SCORE_FLOOR {
            continue;
        }
        let Some((class, best)) = classes.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)) else { continue };
        let score = there.clamp(0.0, 1.0) * best.clamp(0.0, 1.0);
        let (cx, cy, bw, bh) = ((x + col) * stride, (y + row) * stride, lw.exp() * stride, lh.exp() * stride);
        let rect = [cx - bw / 2.0, cy - bh / 2.0, cx + bw / 2.0, cy + bh / 2.0];
        if score >= SCORE_FLOOR && rect.iter().all(|v| v.is_finite()) {
            found.push(Detection { class: u8::try_from(class).unwrap_or(u8::MAX), score, rect });
        }
    }
    Ok(found)
}

fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let (w, h) = ((a[2].min(b[2]) - a[0].max(b[0])).max(0.0), (a[3].min(b[3]) - a[1].max(b[1])).max(0.0));
    let inter = w * h;
    let union = (a[2] - a[0]) * (a[3] - a[1]) + (b[2] - b[0]) * (b[3] - b[1]) - inter;
    if union > 0.0 { inter / union } else { 0.0 }
}

/// The most certain boxes, dropping any that overlaps a better one of its class too much.
fn nms(mut found: Vec<Detection>) -> Vec<Detection> {
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<Detection> = Vec::new();
    for d in found {
        if kept.iter().all(|k| k.class != d.class || iou(&k.rect, &d.rect) <= NMS_IOU) {
            kept.push(d);
        }
    }
    kept
}
