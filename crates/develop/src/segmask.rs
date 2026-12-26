//! Model results stored with the settings, so rendering never needs the model: segmentations
//! with a mask ([`SegMask`]), AI Remove fills with a spot ([`SpotFill`]) and Generative Expand's
//! fill past the photo's edges ([`ExpandFill`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize, Serializer};

/// Logits are stored in steps of 1/`SCALE`, clamped to ±127/`SCALE` (≈ ±15.9: a sigmoid of
/// 1 − 1.2e-7, i.e. fully in or out).
const SCALE: f32 = 8.0;
/// Largest grid a stored segmentation may claim (hostile input caps the allocation).
pub const MAX_SIDE: usize = 1024;

/// A segmentation computed by a model (SAM 3 in `lightcraft-segment`): `side × side` logits
/// over the uncropped, oriented image stretched to a square (row `y`, column `x` covers
/// normalized `((x + 0.5) / side, (y + 0.5) / side)`), quantized to `i8`, deflated and base64
/// encoded. Coverage at a point is the sigmoid of the bilinearly sampled logit, so edges stay
/// smooth at any output size.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct SegMask {
    pub side: u32,
    /// The grid's bytes (quantized, deflated, base64), unless this is a reference into the
    /// snapshot's shared grid table (`grid` is set and `data` is empty). Shared: every undo step of
    /// the photo holds the whole settings, and so would hold its own copy, and the masks that refer to
    /// one grid of a snapshot hold its bytes once (#5998).
    #[serde(default)]
    pub data: Arc<str>,
    /// The part of the image the grid covers, normalized `[x0, y0, x1, y1]` (`None` = all of
    /// it). A zoomed-in pass over one object covers just its surroundings, at a higher
    /// resolution than a pass over the whole photo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<[f64; 4]>,
    /// Index into the catalog snapshot's shared grid table (`Catalog::grids`) this mask refers
    /// to instead of carrying its own `data`. A serialization detail of snapshots only: the
    /// snapshot writer sets it (through the interner, into its own table), `Catalog::repair`
    /// resolves it when a snapshot is read, and no other serialization writes it. A `grid` that
    /// arrives from any other document (a command, a preset, XMP, a log record) is read but
    /// never written back, so it cannot point a snapshot at another mask's grid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid: Option<u32>,
}

impl SegMask {
    /// From `side × side` logits over the whole image.
    pub fn from_logits(side: usize, logits: &[f32]) -> SegMask {
        let q: Vec<u8> = logits.iter().take(side * side).map(|l| ((l * SCALE).round().clamp(-127.0, 127.0) as i8) as u8).collect();
        let z = miniz_oxide::deflate::compress_to_vec(&q, 8);
        SegMask { side: side as u32, data: base64_encode(&z).into(), rect: None, grid: None }
    }

    /// From `side × side` logits over the part `rect` of the image.
    pub fn from_logits_in(side: usize, logits: &[f32], rect: [f64; 4]) -> SegMask {
        SegMask { rect: Some(rect), ..SegMask::from_logits(side, logits) }
    }

    /// From a picture of coverage (0 = out … 255 = in), `w × h` bytes over the whole image: what a
    /// system segmenter (Apple Vision on iPhone) answers. It is averaged down to `side × side`
    /// (stretched to a square like every grid here) and each value becomes the logit that samples
    /// back to that coverage. `None` when the data doesn't match `w × h`, or a size is absurd.
    pub fn from_coverage(side: usize, w: usize, h: usize, cov: &[u8]) -> Option<SegMask> {
        /// Largest picture accepted (hostile input caps the work).
        const MAX_PICTURE: usize = 8192;
        if side == 0 || side > MAX_SIDE || w == 0 || h == 0 || w > MAX_PICTURE || h > MAX_PICTURE || cov.len() != w * h {
            return None;
        }
        // the source pixels [a, b) that grid cell `t` of `side` covers on an axis of `n`
        let span = |t: usize, n: usize| {
            let a = t * n / side;
            (a, ((t + 1) * n).div_ceil(side).max(a + 1).min(n))
        };
        let logits: Vec<f32> = (0..side * side)
            .map(|i| {
                let ((x0, x1), (y0, y1)) = (span(i % side, w), span(i / side, h));
                let mut sum = 0u64;
                for y in y0..y1 {
                    sum += (x0..x1).map(|x| u64::from(cov.get(y * w + x).copied().unwrap_or(0))).sum::<u64>();
                }
                let n = ((x1 - x0) * (y1 - y0)) as f32;
                // (kept off 0 and 1 so the logit stays finite; ±8.5 is fully in or out)
                let c = (sum as f32 / (n * 255.0)).clamp(2e-4, 1.0 - 2e-4);
                (c / (1.0 - c)).ln()
            })
            .collect();
        Some(SegMask::from_logits(side, &logits))
    }

    /// [`SegMask::from_coverage`] of just what is selected: the part of the picture holding coverage above
    /// half, and a margin of 4 % of its size, becomes the grid (its `rect`), so a small object gets a fine
    /// one. Also the selection's own box `[x0, y0, x1, y1]` and its centre, normalized over the picture.
    /// `None` when nothing is selected, or the picture is bad.
    pub fn from_coverage_cropped(side: usize, w: usize, h: usize, cov: &[u8]) -> Option<CroppedSelection> {
        if w == 0 || h == 0 || cov.len() != w.checked_mul(h)? {
            return None;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
        let (mut sx, mut sy, mut n) = (0.0f64, 0.0f64, 0.0f64);
        for (i, c) in cov.iter().enumerate() {
            if *c > 127 {
                let (x, y) = (i % w, i / w);
                (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
                (sx, sy, n) = (sx + x as f64 + 0.5, sy + y as f64 + 0.5, n + 1.0);
            }
        }
        if n == 0.0 {
            return None;
        }
        let m = (((x1 - x0).max(y1 - y0) as f64) * 0.04).ceil().max(2.0) as usize;
        let (cx0, cy0, cx1, cy1) = (x0.saturating_sub(m), y0.saturating_sub(m), (x1 + m).min(w), (y1 + m).min(h));
        let (cw, ch) = (cx1 - cx0, cy1 - cy0);
        let mut sub = Vec::with_capacity(cw * ch);
        for y in cy0..cy1 {
            sub.extend_from_slice(cov.get(y * w + cx0..y * w + cx1)?);
        }
        let mut mask = SegMask::from_coverage(side, cw, ch, &sub)?;
        let (fw, fh) = (w as f64, h as f64);
        mask.rect = Some([cx0 as f64 / fw, cy0 as f64 / fh, cx1 as f64 / fw, cy1 as f64 / fh]);
        Some(CroppedSelection { mask, bbox: [x0 as f64 / fw, y0 as f64 / fh, x1 as f64 / fw, y1 as f64 / fh], center: (sx / n / fw, sy / n / fh) })
    }

    /// The covered part, normalized (the whole image without a `rect`); `None` when damaged.
    pub fn bounds(&self) -> Option<[f64; 4]> {
        let r = self.rect.unwrap_or([0.0, 0.0, 1.0, 1.0]);
        (r.iter().all(|v| v.is_finite()) && r[2] > r[0] && r[3] > r[1]).then_some(r)
    }

    /// The logits, or `None` when the data is damaged or claims an absurd size.
    pub fn logits(&self) -> Option<Vec<f32>> {
        let side = self.side as usize;
        if side == 0 || side > MAX_SIDE {
            return None;
        }
        let z = base64_decode(&self.data)?;
        let q = miniz_oxide::inflate::decompress_to_vec_with_limit(&z, side * side).ok()?;
        (q.len() == side * side).then(|| q.iter().map(|b| f32::from(*b as i8) / SCALE).collect())
    }
}

/// A selection cropped to its own box ([`SegMask::from_coverage_cropped`]).
#[derive(Clone, Debug, PartialEq)]
pub struct CroppedSelection {
    pub mask: SegMask,
    /// The selection's box, normalized `[x0, y0, x1, y1]`.
    pub bbox: [f64; 4],
    /// Its centre of mass, normalized.
    pub center: (f64, f64),
}

// The grid table a snapshot serialization refers to: each distinct grid's data → its index.
thread_local! {
    static INTERNER: RefCell<Option<HashMap<String, u32>>> = const { RefCell::new(None) };
}

/// Serializes masks as references into a shared grid table (`grid` = index, `data` omitted)
/// while `f` runs, one thread at a time (snapshot writes). Nested calls are ignored (`None`):
/// the outermost writer owns the table.
pub fn with_grid_interner<T>(map: HashMap<String, u32>, f: impl FnOnce() -> T) -> Option<T> {
    INTERNER.with(|i| {
        if i.borrow().is_some() {
            return None;
        }
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                INTERNER.with(|j| *j.borrow_mut() = None);
            }
        }
        *i.borrow_mut() = Some(map);
        let _guard = Guard;
        Some(f())
    })
}

/// The place of `data` in the grid table of the snapshot being written ([`with_grid_interner`]), when it is in it.
pub(crate) fn interned(data: &str) -> Option<u32> {
    if data.is_empty() {
        return None;
    }
    INTERNER.with(|i| i.borrow().as_ref().and_then(|m| m.get(data).copied()))
}

impl Serialize for SegMask {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        // While a snapshot is being written with a shared grid table, a mask whose exact bytes
        // are in the table refers to it by index instead of repeating the blob (issue #2154).
        if let Some(id) = interned(&self.data) {
            let len = if self.rect.is_some() { 3 } else { 2 };
            let mut map = serializer.serialize_map(Some(len))?;
            map.serialize_entry("side", &self.side)?;
            map.serialize_entry("grid", &id)?;
            if let Some(rect) = self.rect {
                map.serialize_entry("rect", &rect)?;
            }
            return map.end();
        }
        // Without a table hit: exactly the pre-v10 derived form (field order and skips included),
        // so every serialization that doesn't dedup keeps its bytes (`hash64`, cache keys). `grid`
        // is never written here: a value read from some document is dropped on save, and only the
        // interner above can write a reference (into the table of the snapshot being written).
        let len = 2 + usize::from(self.rect.is_some());
        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("side", &self.side)?;
        map.serialize_entry("data", &*self.data)?;
        if let Some(rect) = self.rect {
            map.serialize_entry("rect", &rect)?;
        }
        map.end()
    }
}
/// Most zoomed-in detail patches one AI mask component keeps (the app makes one; each costs a
/// decode per render, so a hostile document can't make rendering explode).
pub const MAX_DETAIL: usize = 4;

/// Deserialize a component's detail patches, keeping at most [`MAX_DETAIL`] (the rest are
/// skipped without being decoded).
pub(crate) fn de_detail<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<SegMask>, D::Error> {
    de_capped::<D, SegMask, MAX_DETAIL>(d)
}

/// Deserialize a list, keeping its first `MAX` members (the rest are skipped without being decoded).
pub(crate) fn de_capped<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>, const MAX: usize>(d: D) -> Result<Vec<T>, D::Error> {
    struct Capped<T, const MAX: usize>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const MAX: usize> serde::de::Visitor<'de> for Capped<T, MAX> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut out = Vec::new();
            while out.len() < MAX {
                match seq.next_element::<T>()? {
                    Some(m) => out.push(m),
                    None => return Ok(out),
                }
            }
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(out)
        }
    }
    d.deserialize_seq(Capped::<T, MAX>(std::marker::PhantomData))
}

/// Largest side of a stored [`SpotFill`] (hostile input caps the allocation; the app stores at
/// most the model's 512).
pub const MAX_FILL_SIDE: usize = 1024;
/// Encoding gamma of [`SpotFill`] pixels.
const FILL_GAMMA: f32 = 2.2;

/// `w × h` linear pixels as a fill stores them (see [`SpotFill`]): the linear value of code 255 and the codes. `None` for an
/// empty picture, one with a side over `max`, or pixels that aren't `w × h`.
pub(crate) fn fill_codes(w: usize, h: usize, max: usize, px: &[[f32; 3]]) -> Option<(f32, Vec<u8>)> {
    if w == 0 || h == 0 || w > max || h > max || px.len() != w * h {
        return None;
    }
    let scale = px.iter().flatten().copied().filter(|v| v.is_finite()).fold(0.0f32, f32::max).max(1e-6);
    let code = |v: &f32| (255.0 * (v / scale).clamp(0.0, 1.0).powf(1.0 / FILL_GAMMA)).round() as u8;
    Some((scale, px.iter().flatten().map(code).collect()))
}

/// The codes of a fill `w` pixels wide as its `data`: each byte as its difference from the one to its left, deflated, base64.
pub(crate) fn pack_codes(w: usize, codes: &[u8]) -> std::sync::Arc<str> {
    let mut q = Vec::with_capacity(codes.len());
    for row in codes.chunks(w.max(1) * 3) {
        let mut prev = [0u8; 3];
        for p in row.chunks(3) {
            for (code, prev) in p.iter().zip(&mut prev) {
                q.push(code.wrapping_sub(*prev));
                *prev = *code;
            }
        }
    }
    base64_encode(&miniz_oxide::deflate::compress_to_vec(&q, 8)).into()
}

/// The codes [`pack_codes`] packed; `None` when the data is damaged or claims a side over `max`.
pub(crate) fn unpack_codes(w: usize, h: usize, max: usize, data: &str) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || w > max || h > max {
        return None;
    }
    let n = w * h * 3;
    let mut q = miniz_oxide::inflate::decompress_to_vec_with_limit(&base64_decode(data)?, n).ok()?;
    if q.len() != n {
        return None;
    }
    for row in q.chunks_mut(w * 3) {
        let mut prev = [0u8; 3];
        for p in row.chunks_mut(3) {
            for (code, prev) in p.iter_mut().zip(&mut prev) {
                *prev = prev.wrapping_add(*code);
                *code = *prev;
            }
        }
    }
    Some(q)
}

/// The linear pixels of a fill's codes; `None` for a scale that isn't one.
pub(crate) fn linear_of(codes: &[u8], scale: f32) -> Option<Vec<[f32; 3]>> {
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let lut: [f32; 256] = std::array::from_fn(|c| scale * (c as f32 / 255.0).powf(FILL_GAMMA));
    let at = |c: u8| lut.get(usize::from(c)).copied().unwrap_or(0.0);
    let (px, _) = codes.as_chunks::<3>();
    Some(px.iter().map(|p| p.map(at)).collect())
}

/// Pixels a model painted for a Remove spot (AI Remove, `lightcraft-erase`), stored with the spot
/// so rendering never needs the model. `w × h` RGB over the part `rect` of the image (normalized
/// `[x0, y0, x1, y1]`, the coordinates of the spot's points): the scene-linear light of the
/// retouching stage, encoded `255 · (v / scale)^(1/2.2)`, row-major, each byte stored as its
/// difference from the one to its left (smooth pictures deflate better), deflated and base64
/// encoded. Around the stroke the pixels are the photo as it was when the fill was made, which
/// lets a render match the fill to the photo's current tones.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpotFill {
    pub w: u32,
    pub h: u32,
    pub rect: [f64; 4],
    /// Linear value of code 255.
    pub scale: f32,
    /// (shared, as [`SegMask::data`]: a photo with many AI strokes keeps one copy of each, not one per undo step)
    pub data: Arc<str>,
    /// The fill is in the photo's plain light: the decode before its per-pixel edits (no Camera Matching look, no
    /// camera local tone map, the camera's as-shot white; Denoise is in it). A render puts on it the steps the photo got
    /// before the place the fill goes in, in their order, so a profile, local tone or white balance change made after
    /// the fill applies to it exactly: Generative Expand's gets the Camera Matching look at the resample, AI Remove's
    /// the look, the local tone gain and the white balance at the retouching stage. `false` (not written): fills made
    /// before 2026-11-07, in the light of the source and stage they were painted at, drawn as they are.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plain: bool,
}

impl SpotFill {
    /// From `w × h` linear pixels over `rect`; `None` for an empty or oversized picture.
    pub fn from_linear(w: usize, h: usize, rect: [f64; 4], px: &[[f32; 3]]) -> Option<SpotFill> {
        let (scale, codes) = fill_codes(w, h, MAX_FILL_SIDE, px)?;
        Some(SpotFill { w: w as u32, h: h as u32, rect, scale, data: pack_codes(w, &codes), plain: false })
    }

    /// The covered part, normalized; `None` when damaged.
    pub fn bounds(&self) -> Option<[f64; 4]> {
        let r = self.rect;
        (r.iter().all(|v| v.is_finite()) && r[2] > r[0] && r[3] > r[1]).then_some(r)
    }

    /// The linear pixels, or `None` when the data is damaged or claims an absurd size.
    pub fn pixels(&self) -> Option<Vec<[f32; 3]>> {
        linear_of(&unpack_codes(self.w as usize, self.h as usize, MAX_FILL_SIDE, &self.data)?, self.scale)
    }
}

/// What Generative Expand painted past the photo's edges (the crop's Expand), stored with the
/// settings so rendering never needs the model. `fill` covers the canvas the model saw:
/// `fill.rect` is in the normalized coordinates of the transformed image (the coordinates of
/// masks and spots), reaching past 0..1 on the sides it extends. Its pixels are the light of the
/// resampled photo before white balance (the stage where a render puts them, so every edit after
/// it applies to the new area as to the photo), and black over the photo's inside, which a
/// render never reads from the fill (only a few pixels along its edges are kept, for the
/// blend). See `lightcraft_pipeline::expand`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExpandFill {
    pub fill: SpotFill,
    /// The model that painted it: `migan`, `lama` or `classic` (texture synthesized from the
    /// photo, no model).
    pub model: String,
    /// Whether `fill`'s pixels are stored without the lens's vignetting correction (the gain the resample puts on the
    /// photo, `Warp::gain`): a render multiplies them by the gain at the photo's nearest edge, so they meet the photo in
    /// the correction it has then. A raw whose vignetting is measured from its pixels (a CR3) can be measured otherwise
    /// in another session, and the Vignetting slider can move after Generate: a fill stored in the light it was painted
    /// in met the photo with a step that grew toward the corners (2026-12-14). `false` (not written): fills made before,
    /// drawn as they are.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ungained: bool,
}

/// Largest side of a stored [`DepthMap`] (hostile input caps the allocation; the app stores at
/// most the depth model's ~1000 pixels).
pub const MAX_DEPTH_SIDE: usize = 2048;

/// How far each part of the photo is, as estimated by a model (Lens Blur's depth,
/// `lightcraft-depth`) for a photo without depth data of its own, stored with the settings so
/// rendering never needs the model. `w × h` *nearness* values over the uncropped, EXIF-oriented
/// photo (row `y`, column `x` covers normalized `((x + 0.5) / w, (y + 0.5) / h)`): 1 is the
/// nearest part of the photo, 0 the farthest, linear in inverse depth (which is what lens blur
/// grows with). 8-bit, each byte stored as its difference from the one to its left, deflated and
/// base64 encoded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DepthMap {
    pub w: u32,
    pub h: u32,
    pub data: String,
}

impl DepthMap {
    /// From `w × h` nearness values (clamped to 0..1); `None` for an empty or oversized map.
    pub fn from_nearness(w: usize, h: usize, v: &[f32]) -> Option<DepthMap> {
        if w == 0 || h == 0 || w > MAX_DEPTH_SIDE || h > MAX_DEPTH_SIDE || v.len() != w * h {
            return None;
        }
        let mut q = Vec::with_capacity(v.len());
        for row in v.chunks(w) {
            let mut prev = 0u8;
            for n in row {
                let code = if n.is_finite() { (n.clamp(0.0, 1.0) * 255.0).round() as u8 } else { 0 };
                q.push(code.wrapping_sub(prev));
                prev = code;
            }
        }
        Some(DepthMap { w: w as u32, h: h as u32, data: base64_encode(&miniz_oxide::deflate::compress_to_vec(&q, 8)) })
    }

    /// The nearness values (0..1, row-major), or `None` when the data is damaged or claims an
    /// absurd size.
    pub fn nearness(&self) -> Option<Vec<f32>> {
        let (w, h) = (self.w as usize, self.h as usize);
        if w == 0 || h == 0 || w > MAX_DEPTH_SIDE || h > MAX_DEPTH_SIDE {
            return None;
        }
        let q = miniz_oxide::inflate::decompress_to_vec_with_limit(&base64_decode(&self.data)?, w * h).ok()?;
        if q.len() != w * h {
            return None;
        }
        let mut out = Vec::with_capacity(w * h);
        for row in q.chunks(w) {
            let mut prev = 0u8;
            for d in row {
                prev = prev.wrapping_add(*d);
                out.push(f32::from(prev) / 255.0);
            }
        }
        Some(out)
    }
}

/// The surface's facing at each part of the photo, as estimated by a model (Relight's surface,
/// `lightcraft_depth::surface`), stored with the settings so rendering never needs the model. `w × h`
/// unit normals over the uncropped, EXIF-oriented photo (laid out as a [`DepthMap`]): x to the right, y
/// down the photo, z toward the camera (never negative: a surface the camera sees faces it). Only x
/// and y are kept, each a signed byte (−127..127 for −1..1), interleaved, each byte stored as its
/// difference from the same component to its left, deflated and base64 encoded; z is what makes the
/// vector one long.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NormalMap {
    pub w: u32,
    pub h: u32,
    pub data: String,
}

impl NormalMap {
    /// From `w × h` normals (x right, y down, z toward the camera; any length, each made one long);
    /// `None` for an empty or oversized map.
    pub fn from_normals(w: usize, h: usize, v: &[[f32; 3]]) -> Option<NormalMap> {
        if w == 0 || h == 0 || w > MAX_DEPTH_SIDE || h > MAX_DEPTH_SIDE || v.len() != w * h {
            return None;
        }
        let code = |c: f32| if c.is_finite() { (c.clamp(-1.0, 1.0) * 127.0).round() as i8 } else { 0 };
        let codes: Vec<[i8; 2]> = v.iter().map(|n| facing(*n)).map(|n| [code(n[0]), code(n[1])]).collect();
        Some(NormalMap { w: w as u32, h: h as u32, data: pack_pairs(w, &codes) })
    }

    /// The unit normals (row-major), or `None` when the data is damaged or claims an absurd size.
    pub fn normals(&self) -> Option<Vec<[f32; 3]>> {
        let pairs = unpack_pairs(self.w, self.h, &self.data, MAX_DEPTH_SIDE)?;
        Some(pairs.into_iter().map(|[x, y]| unit_from_xy(f32::from(x) / 127.0, f32::from(y) / 127.0)).collect())
    }
}

/// Largest side of a stored [`MaterialMap`] (the material model's answer is shrunk to about 200 pixels).
pub const MAX_MATERIAL_SIDE: usize = 1024;

/// What the surface at each pixel of the photo is made of, as the planes Relight shades by (the material model's class
/// probabilities turned into numbers by a table of the frontend's): roughness (0 a mirror to 1 chalk), metallic, specular level,
/// transmission (glass, water, clear plastic) and lit (0 where nothing takes light: sky), each 0..1 in a byte. `w × h`
/// over the uncropped, EXIF-oriented photo (laid out as a [`DepthMap`]); a picture of this photo, so copies leave it
/// behind. Stored plane after plane, each byte as its difference from the one to its left, deflated and base64 encoded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MaterialMap {
    pub w: u32,
    pub h: u32,
    pub data: String,
}

/// The planes of a [`MaterialMap`], in the order they are stored.
pub const MATERIAL_PLANES: usize = 5;

impl MaterialMap {
    /// From `w × h` records of [roughness, metallic, specular, transmission, lit] (each clamped to 0..1; not a number is
    /// 0); `None` for an empty or oversized map.
    pub fn from_records(w: usize, h: usize, v: &[[f32; MATERIAL_PLANES]]) -> Option<MaterialMap> {
        if w == 0 || h == 0 || w > MAX_MATERIAL_SIDE || h > MAX_MATERIAL_SIDE || v.len() != w * h {
            return None;
        }
        let mut q = Vec::with_capacity(MATERIAL_PLANES * w * h);
        for k in 0..MATERIAL_PLANES {
            for row in v.chunks(w) {
                let mut prev = 0u8;
                for p in row {
                    let c = if p[k].is_finite() { (p[k].clamp(0.0, 1.0) * 255.0).round() as u8 } else { 0 };
                    q.push(c.wrapping_sub(prev));
                    prev = c;
                }
            }
        }
        Some(MaterialMap { w: w as u32, h: h as u32, data: base64_encode(&miniz_oxide::deflate::compress_to_vec(&q, 8)) })
    }

    /// The records (row-major, 0..1), or `None` when the data is damaged or claims an absurd size.
    pub fn records(&self) -> Option<Vec<[f32; MATERIAL_PLANES]>> {
        let (w, h) = (self.w as usize, self.h as usize);
        if w == 0 || h == 0 || w > MAX_MATERIAL_SIDE || h > MAX_MATERIAL_SIDE {
            return None;
        }
        let n = MATERIAL_PLANES * w * h;
        let q = miniz_oxide::inflate::decompress_to_vec_with_limit(&base64_decode(&self.data)?, n).ok()?;
        if q.len() != n {
            return None;
        }
        let mut out = vec![[0.0f32; MATERIAL_PLANES]; w * h];
        for (k, plane) in q.chunks(w * h).enumerate() {
            for (y, row) in plane.chunks(w).enumerate() {
                let mut prev = 0u8;
                for (x, d) in row.iter().enumerate() {
                    prev = prev.wrapping_add(*d);
                    out[y * w + x][k] = f32::from(prev) / 255.0;
                }
            }
        }
        Some(out)
    }
}

/// Largest side of a stored [`ChromaMap`] (the colourise model answers 512 × 512).
pub const MAX_CHROMA_SIDE: usize = 1024;

/// The colours a model gave a black-and-white photo (Colorize, [`crate::Colorize::map`]), stored with the settings so
/// rendering never needs the model. `w × h` CIE Lab a and b values (D65; −127..127, whole units) over the uncropped,
/// EXIF-oriented photo (laid out as a [`DepthMap`]); the photo keeps its own lightness. Stored as a [`NormalMap`] is:
/// two signed bytes interleaved, each stored as its difference from the same component to its left, deflated and base64
/// encoded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChromaMap {
    pub w: u32,
    pub h: u32,
    pub data: String,
}

impl ChromaMap {
    /// From `w × h` Lab (a, b) pairs (rounded, clamped to ±127; not a number is 0); `None` for an empty or oversized map.
    pub fn from_ab(w: usize, h: usize, v: &[[f32; 2]]) -> Option<ChromaMap> {
        if w == 0 || h == 0 || w > MAX_CHROMA_SIDE || h > MAX_CHROMA_SIDE || v.len() != w * h {
            return None;
        }
        let code = |c: f32| if c.is_finite() { c.clamp(-127.0, 127.0).round() as i8 } else { 0 };
        let codes: Vec<[i8; 2]> = v.iter().map(|p| [code(p[0]), code(p[1])]).collect();
        Some(ChromaMap { w: w as u32, h: h as u32, data: pack_pairs(w, &codes) })
    }

    /// The Lab (a, b) pairs (row-major), or `None` when the data is damaged or claims an absurd size.
    pub fn ab(&self) -> Option<Vec<[f32; 2]>> {
        let pairs = unpack_pairs(self.w, self.h, &self.data, MAX_CHROMA_SIDE)?;
        Some(pairs.into_iter().map(|[a, b]| [f32::from(a), f32::from(b)]).collect())
    }
}

/// Rows of `w` signed byte pairs, each byte stored as its difference from the same component to its left, deflated and
/// base64 encoded ([`NormalMap`], [`ChromaMap`]).
fn pack_pairs(w: usize, codes: &[[i8; 2]]) -> String {
    let mut q = Vec::with_capacity(2 * codes.len());
    for row in codes.chunks(w.max(1)) {
        let mut prev = [0u8; 2];
        for c in row {
            let c = [c[0] as u8, c[1] as u8];
            q.push(c[0].wrapping_sub(prev[0]));
            q.push(c[1].wrapping_sub(prev[1]));
            prev = c;
        }
    }
    base64_encode(&miniz_oxide::deflate::compress_to_vec(&q, 8))
}

/// [`pack_pairs`] undone: `w × h` pairs, or `None` when the data is damaged or a side is 0 or past `max_side`.
fn unpack_pairs(w: u32, h: u32, data: &str, max_side: usize) -> Option<Vec<[i8; 2]>> {
    let (w, h) = (w as usize, h as usize);
    if w == 0 || h == 0 || w > max_side || h > max_side {
        return None;
    }
    let q = miniz_oxide::inflate::decompress_to_vec_with_limit(&base64_decode(data)?, 2 * w * h).ok()?;
    if q.len() != 2 * w * h {
        return None;
    }
    let mut out = Vec::with_capacity(w * h);
    for row in q.chunks(2 * w) {
        let mut prev = [0u8; 2];
        for d in row.chunks(2) {
            prev = [prev[0].wrapping_add(d[0]), prev[1].wrapping_add(d.get(1).copied().unwrap_or(0))];
            out.push([prev[0] as i8, prev[1] as i8]);
        }
    }
    Some(out)
}

/// `n` made one long and turned to face the camera (z ≥ 0); straight at the camera when it is no direction.
fn facing(n: [f32; 3]) -> [f32; 3] {
    let n = [n[0], n[1], n[2].max(0.0)];
    let l = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
    if l.is_finite() && l > 1e-6 { n.map(|c| c / l) } else { [0.0, 0.0, 1.0] }
}

/// The unit vector facing the camera whose x and y are these (scaled back onto the unit circle when they reach past it).
fn unit_from_xy(x: f32, y: f32) -> [f32; 3] {
    let r = x * x + y * y;
    if r >= 1.0 {
        let l = r.sqrt();
        [x / l, y / l, 0.0]
    } else {
        [x, y, (1.0 - r).sqrt()]
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) use craft_mime::transfer::base64 as base64_encode;

pub(crate) fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    let mut padded = false;
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace()) {
        if c == b'=' {
            padded = true;
            continue;
        }
        if padded {
            return None;
        }
        let v = B64.iter().position(|b| *b == c)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    if bits == 6 {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chroma_round_trips_in_whole_lab_units() {
        let (w, h) = (5, 4);
        let v: Vec<[f32; 2]> = (0..w * h).map(|i| [(i as f32 * 0.7).sin() * 60.0, (i as f32 * 0.3).cos() * 90.0 - 10.0]).collect();
        let m = ChromaMap::from_ab(w, h, &v).unwrap();
        let back = m.ab().unwrap();
        assert_eq!(back.len(), v.len());
        for (a, b) in v.iter().zip(&back) {
            assert!((a[0] - b[0]).abs() <= 0.5 && (a[1] - b[1]).abs() <= 0.5, "{a:?} {b:?}");
        }
        // past the range is clamped, nonsense is no colour
        let odd = ChromaMap::from_ab(3, 1, &[[300.0, -300.0], [f32::NAN, f32::INFINITY], [-0.4, 0.6]]).unwrap().ab().unwrap();
        assert_eq!(odd, vec![[127.0, -127.0], [0.0, 0.0], [0.0, 1.0]]);
        // empty, oversized, the wrong length, damaged data, a size the data doesn't have
        assert!(ChromaMap::from_ab(0, 1, &[]).is_none());
        assert!(ChromaMap::from_ab(MAX_CHROMA_SIDE + 1, 1, &vec![[0.0; 2]; MAX_CHROMA_SIDE + 1]).is_none());
        assert!(ChromaMap::from_ab(2, 2, &[[0.0; 2]; 3]).is_none());
        assert!(ChromaMap { w: 3, h: 3, data: "AAAA".into() }.ab().is_none());
        assert!(ChromaMap { w: 6, h: 4, ..m.clone() }.ab().is_none());
        assert!(ChromaMap { w: u32::MAX, h: u32::MAX, ..m }.ab().is_none());
    }

    #[test]
    fn normals_round_trip_within_their_quantization() {
        let (w, h) = (7, 3);
        let v: Vec<[f32; 3]> = (0..w * h).map(|i| [(i as f32 * 0.37).sin() * 0.6, (i as f32 * 0.21).cos() * 0.5, 0.7]).collect();
        let m = NormalMap::from_normals(w, h, &v).unwrap();
        let back = m.normals().unwrap();
        assert_eq!(back.len(), v.len());
        for (a, b) in v.iter().zip(&back) {
            let l = (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt();
            let a = a.map(|c| c / l);
            assert!(a.iter().zip(b).all(|(p, q)| (p - q).abs() < 0.02), "{a:?} {b:?}");
            assert!(((b[0] * b[0] + b[1] * b[1] + b[2] * b[2]).sqrt() - 1.0).abs() < 1e-4);
        }
        // a surface turned away from the camera is taken as facing across, and nonsense as facing the camera
        let odd = NormalMap::from_normals(2, 1, &[[0.0, 0.0, -1.0], [f32::NAN, 0.0, 0.0]]).unwrap().normals().unwrap();
        assert_eq!(odd, vec![[0.0, 0.0, 1.0], [0.0, 0.0, 1.0]]);
        assert!(NormalMap::from_normals(0, 1, &[]).is_none());
        assert!(NormalMap { w: 3, h: 3, data: "AAAA".into() }.normals().is_none());
    }

    #[test]
    fn materials_round_trip_within_a_byte_and_damaged_data_is_refused() {
        let (w, h) = (5, 3);
        let v: Vec<[f32; MATERIAL_PLANES]> = (0..w * h).map(|i| std::array::from_fn(|k| ((i * 7 + k * 31) % 101) as f32 / 100.0)).collect();
        let m = MaterialMap::from_records(w, h, &v).unwrap();
        let back = m.records().unwrap();
        assert_eq!(back.len(), v.len());
        assert!(v.iter().zip(&back).all(|(a, b)| a.iter().zip(b).all(|(p, q)| (p - q).abs() < 0.003)));
        let odd = MaterialMap::from_records(1, 1, &[[f32::NAN, 2.0, -1.0, 0.5, f32::INFINITY]]).unwrap().records().unwrap();
        assert_eq!(odd[0][..3], [0.0, 1.0, 0.0]);
        assert!(MaterialMap::from_records(0, 1, &[]).is_none() && MaterialMap::from_records(2, 2, &[[0.0; 5]]).is_none());
        assert!(MaterialMap { w: 3, h: 3, data: "AAAA".into() }.records().is_none());
        assert!(MaterialMap { w: 1 << 20, h: 1 << 20, data: String::new() }.records().is_none());
    }

    #[test]
    fn base64_round_trips() {
        for n in 0..10 {
            let v: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(base64_decode(&base64_encode(&v)).unwrap(), v);
        }
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert!(base64_decode("TW!u").is_none());
        assert!(base64_decode("Z").is_none());
        assert!(base64_decode("Zm9vY").is_none());
        assert!(base64_decode("Zg==!!!not-base64").is_none());
        assert_eq!(base64_decode("Zg==\n").unwrap(), b"f");
    }

    #[test]
    fn logits_round_trip_quantized() {
        let side = 16;
        let l: Vec<f32> = (0..side * side).map(|i| (i as f32 - 128.0) / 4.0).collect();
        let m = SegMask::from_logits(side, &l);
        let back = m.logits().unwrap();
        for (a, b) in l.iter().zip(&back) {
            assert!((a.clamp(-127.0 / SCALE, 127.0 / SCALE) - b).abs() <= 0.5 / SCALE + 1e-6);
        }
    }

    #[test]
    fn a_hostile_document_keeps_at_most_max_detail_patches() {
        let patch = serde_json::to_value(SegMask::from_logits(4, &[1.0; 16])).unwrap();
        let shape = serde_json::json!({"kind": "object", "hint": [{"x": 0.5, "y": 0.5}], "detail": vec![patch; 10_000]});
        let s: crate::MaskShape = serde_json::from_value(shape).unwrap();
        let crate::MaskShape::Object { detail, .. } = s else { panic!("an Object") };
        assert_eq!(detail.len(), MAX_DETAIL);
        // and a whole develop document with them still loads
        let mut d = crate::DevelopSettings::default();
        d.masks.push(crate::Mask {
            id: 1,
            components: vec![crate::MaskComponent {
                name: None,
                op: crate::MaskOp::Add,
                invert: false,
                shape: crate::MaskShape::Prompt { text: "x".into(), seg: None, detail: vec![SegMask::from_logits(4, &[1.0; 16]); 50], edge: 0.0 },
                depth: None,
            }],
            ..Default::default()
        });
        let back: crate::DevelopSettings = serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
        let crate::MaskShape::Prompt { detail, .. } = &back.masks[0].components[0].shape else { panic!("a Prompt") };
        assert_eq!(detail.len(), MAX_DETAIL);
    }

    #[test]
    fn a_fill_round_trips_within_its_quantization() {
        let (w, h) = (23, 9);
        let px: Vec<[f32; 3]> = (0..w * h).map(|i| [(i % w) as f32 * 0.05, 0.3, (i / w) as f32 * 0.2 + 0.01]).collect();
        let f = SpotFill::from_linear(w, h, [0.1, 0.2, 0.3, 0.4], &px).unwrap();
        let back = f.pixels().unwrap();
        assert_eq!(back.len(), px.len());
        for (a, b) in px.iter().zip(&back) {
            for c in 0..3 {
                // one 8-bit step of a gamma-2.2 code, relative to the value (plus a floor near black)
                assert!((a[c] - b[c]).abs() <= a[c] * 0.02 + f.scale * 2e-4, "{a:?} vs {b:?}");
            }
        }
        assert_eq!(f.bounds(), Some([0.1, 0.2, 0.3, 0.4]));
    }

    #[test]
    fn a_damaged_fill_is_none() {
        let f = SpotFill::from_linear(4, 4, [0.0, 0.0, 1.0, 1.0], &[[0.5; 3]; 16]).unwrap();
        assert!(SpotFill { w: 5, ..f.clone() }.pixels().is_none(), "size mismatch");
        assert!(SpotFill { w: 100_000, ..f.clone() }.pixels().is_none(), "absurd size");
        assert!(SpotFill { scale: f32::NAN, ..f.clone() }.pixels().is_none());
        assert!(SpotFill { data: "!!".into(), ..f.clone() }.pixels().is_none());
        assert!(SpotFill { rect: [0.5, 0.0, 0.2, 1.0], ..f.clone() }.bounds().is_none());
        // a fill stored in the plain light says so; one from before the flag reads as not
        let json = serde_json::to_string(&f).unwrap();
        assert!(!json.contains("plain"), "{json}");
        let plain = SpotFill { plain: true, ..f.clone() };
        let back: SpotFill = serde_json::from_str(&serde_json::to_string(&plain).unwrap()).unwrap();
        assert!(back.plain);
        assert!(!serde_json::from_str::<SpotFill>(&json).unwrap().plain);
        assert!(SpotFill::from_linear(0, 4, [0.0; 4], &[]).is_none());
        assert!(SpotFill::from_linear(2, 2, [0.0; 4], &[[0.0; 3]; 3]).is_none());
    }

    #[test]
    fn a_depth_map_round_trips_and_refuses_damage() {
        let (w, h) = (31, 7);
        let v: Vec<f32> = (0..w * h).map(|i| ((i % w) as f32 / w as f32 + (i / w) as f32 * 0.03).min(1.0)).collect();
        let d = DepthMap::from_nearness(w, h, &v).unwrap();
        let back = d.nearness().unwrap();
        assert!(v.iter().zip(&back).all(|(a, b)| (a - b).abs() <= 0.5 / 255.0 + 1e-6));
        // out-of-range and NaN values are kept inside 0..1
        let odd = DepthMap::from_nearness(3, 1, &[-1.0, f32::NAN, 7.0]).unwrap().nearness().unwrap();
        assert_eq!(odd, vec![0.0, 0.0, 1.0]);
        assert!(DepthMap { w: 30, ..d.clone() }.nearness().is_none(), "size mismatch");
        assert!(DepthMap { w: 1 << 20, ..d.clone() }.nearness().is_none(), "absurd size");
        assert!(DepthMap { data: "!!".into(), ..d.clone() }.nearness().is_none());
        assert!(DepthMap::from_nearness(0, 3, &[]).is_none());
        assert!(DepthMap::from_nearness(2, 2, &[0.0; 3]).is_none());
    }

    #[test]
    fn damaged_data_is_none() {
        let mut m = SegMask::from_logits(8, &[1.0; 64]);
        m.side = 9;
        assert!(m.logits().is_none(), "size mismatch");
        m.side = 100_000;
        assert!(m.logits().is_none(), "absurd size");
        assert!(SegMask { side: 8, data: "not base64 !".into(), rect: None, grid: None }.logits().is_none());
        assert!(SegMask { rect: Some([0.5, 0.0, 0.2, 1.0]), ..SegMask::from_logits(2, &[0.0; 4]) }.bounds().is_none());
    }

    #[test]
    fn a_coverage_picture_becomes_a_mask_with_the_same_edge() {
        // 100 × 50 with the left 40 columns in; 50 cells across, so cell 19 (columns 38–39) is
        // the last one in and cell 20 (40–41) the first one out
        let (w, h) = (100, 50);
        let cov: Vec<u8> = (0..w * h).map(|i| if i % w < 40 { 255 } else { 0 }).collect();
        let l = SegMask::from_coverage(50, w, h, &cov).unwrap().logits().unwrap();
        let at = |x: usize, y: usize| l[y * 50 + x];
        assert!(at(0, 0) > 5.0 && at(19, 25) > 5.0, "{} {}", at(0, 0), at(19, 25));
        assert!(at(20, 25) < -5.0 && at(49, 49) < -5.0, "{} {}", at(20, 25), at(49, 49));
    }

    #[test]
    fn a_half_covered_cell_is_undecided() {
        let m = SegMask::from_coverage(1, 2, 1, &[255, 0]).unwrap();
        assert!(m.logits().unwrap()[0].abs() < 0.2);
    }

    #[test]
    fn a_selection_is_cropped_to_its_own_box() {
        // 200 × 100 with a 20 × 10 block in at columns 120–139, rows 60–69
        let (w, h) = (200, 100);
        let cov: Vec<u8> = (0..w * h).map(|i| if (120..140).contains(&(i % w)) && (60..70).contains(&(i / w)) { 255 } else { 0 }).collect();
        let c = SegMask::from_coverage_cropped(64, w, h, &cov).unwrap();
        assert_eq!(c.bbox, [0.6, 0.6, 0.7, 0.7]);
        assert!((c.center.0 - 0.65).abs() < 1e-9 && (c.center.1 - 0.65).abs() < 1e-9, "{:?}", c.center);
        // the grid covers the box and a 4 % margin (0.8 columns of 20: rounded up to 2 px)
        let r = c.mask.rect.unwrap();
        assert_eq!(r, [118.0 / 200.0, 58.0 / 100.0, 142.0 / 200.0, 72.0 / 100.0]);
        let l = c.mask.logits().unwrap();
        assert!(l[32 * 64 + 32] > 5.0, "the middle is in");
        assert!(l[0] < -5.0 && l[63 * 64 + 63] < -5.0, "the margin is out");
        // nothing selected, a bad picture
        assert!(SegMask::from_coverage_cropped(64, w, h, &vec![0; w * h]).is_none());
        assert!(SegMask::from_coverage_cropped(64, w, h, &[255; 5]).is_none());
        assert!(SegMask::from_coverage_cropped(64, 0, 0, &[]).is_none());
    }

    #[test]
    fn a_bad_coverage_picture_is_none() {
        assert!(SegMask::from_coverage(8, 4, 4, &[0; 15]).is_none(), "size mismatch");
        assert!(SegMask::from_coverage(0, 4, 4, &[0; 16]).is_none());
        assert!(SegMask::from_coverage(MAX_SIDE + 1, 4, 4, &[0; 16]).is_none());
        assert!(SegMask::from_coverage(8, 0, 4, &[]).is_none());
        assert!(SegMask::from_coverage(8, 100_000, 1, &[]).is_none(), "absurd size");
    }

    /// A `grid` read from a document is never written outside the snapshot interner, with or
    /// without data: the bytes stay the pre-v10 form, so `hash64` and cache keys don't depend on
    /// a stray value (issue #2154).
    #[test]
    fn stray_grid_is_never_written_outside_the_interner() {
        let empty = SegMask { side: 4, data: "".into(), rect: None, grid: None };
        let stray = SegMask { grid: Some(3), ..empty.clone() };
        assert_eq!(serde_json::to_string(&stray).unwrap(), "{\"side\":4,\"data\":\"\"}");
        assert_eq!(serde_json::to_string(&stray).unwrap(), serde_json::to_string(&empty).unwrap());
        let with_data = SegMask { grid: Some(3), ..SegMask::from_logits(4, &[1.0; 16]) };
        assert!(!serde_json::to_string(&with_data).unwrap().contains("grid"), "no grid key outside the interner");
    }

    /// Without the snapshot interner the JSON is exactly the derived form it always was; with
    /// it, a pooled grid serializes as an index and the data is left to the table (issue #2154).
    #[test]
    fn serialization_refs_only_under_the_interner() {
        let m = SegMask::from_logits(4, &[1.0; 16]);
        let plain = serde_json::to_string(&m).unwrap();
        assert_eq!(plain, format!("{{\"side\":4,\"data\":\"{}\"}}", m.data), "no interner: unchanged bytes");
        let with_rect = SegMask { rect: Some([0.0, 0.0, 0.5, 0.5]), ..m.clone() };
        assert_eq!(serde_json::to_string(&with_rect).unwrap(), format!("{{\"side\":4,\"data\":\"{}\",\"rect\":[0.0,0.0,0.5,0.5]}}", m.data));

        let mut table = std::collections::HashMap::new();
        table.insert(m.data.to_string(), 3u32);
        let referenced = with_grid_interner(table, || serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(referenced, "{\"side\":4,\"grid\":3}", "pooled grid: an index, no data");
        // a grid the table doesn't hold, and an empty-data mask, stay inline
        let other = SegMask::from_logits(2, &[0.0; 4]);
        let mixed = with_grid_interner(std::collections::HashMap::new(), || serde_json::to_string(&other).unwrap()).unwrap();
        assert_eq!(mixed, format!("{{\"side\":2,\"data\":\"{}\"}}", other.data));
        // the interner is gone afterwards: serialization is inline again
        assert_eq!(serde_json::to_string(&m).unwrap(), plain);
        // nested calls are ignored: the outer writer keeps its table
        let outer_table = std::collections::HashMap::from([(m.data.to_string(), 0u32)]);
        let nested = with_grid_interner(outer_table, || {
            let inner_table = std::collections::HashMap::from([(other.data.to_string(), 1u32)]);
            (with_grid_interner(inner_table, || serde_json::to_string(&other).unwrap()), serde_json::to_string(&m).unwrap())
        })
        .unwrap();
        assert_eq!(nested.0, None, "the nested writer is refused");
        assert_eq!(nested.1, "{\"side\":4,\"grid\":0}");
    }
}
