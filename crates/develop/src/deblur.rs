//! Deblur's setting: areas of the photo a model restored detail in, each with the pixels it answered, and the whole photo
//! with what the model changed in it, so rendering never needs the model (`docs/deblur.md`).

use std::sync::Arc;

use lightcraft_geom::{Orientation, Point};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::segmask::{SegMask, base64_decode, base64_encode, fill_codes, interned, linear_of, pack_codes, unpack_codes};

/// Most Deblur areas a photo keeps (the rest of a longer list is not read).
pub const MAX_DEBLUR: usize = 32;
/// Largest side of a [`DeblurFill`], in pixels of the original: it is stored one to one, unlike a
/// [`crate::SpotFill`], and an area over it is refused.
pub const MAX_DEBLUR_SIDE: usize = 2048;

/// Most pixels of a photo a [`DeblurDetail`] is read for, and its longest side.
pub const MAX_DETAIL_PIXELS: u64 = 1 << 28;
pub const MAX_DETAIL_SIDE: u32 = 65_000;
/// Most places of a [`DeblurDetail`]'s `marks`, and the side of the piece of the photo kept for each.
pub const MAX_MARKS: usize = 9;
pub const MARK_SIDE: usize = 64;

/// What blurred the area, which picks the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeblurKind {
    /// Missed focus (also what an unknown kind reads as).
    #[default]
    Focus,
    /// Camera shake.
    Shake,
}

impl DeblurKind {
    /// The name in settings and commands.
    pub fn id(self) -> &'static str {
        match self {
            DeblurKind::Focus => "focus",
            DeblurKind::Shake => "shake",
        }
    }

    pub fn from_id(id: &str) -> Option<DeblurKind> {
        [DeblurKind::Focus, DeblurKind::Shake].into_iter().find(|k| k.id() == id)
    }
}

impl<'de> Deserialize<'de> for DeblurKind {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        Ok(v.as_str().and_then(DeblurKind::from_id).unwrap_or_default())
    }
}

/// One area. Its coordinates are a Remove spot's ([`crate::Spot`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Deblur {
    pub kind: DeblurKind,
    /// The brushed path (or one point), normalized.
    pub points: Vec<Point>,
    /// Brush radius as a fraction of the long edge.
    pub size: f64,
    /// 0..100: how softly the area's edge blends into the photo.
    pub feather: f64,
    /// 0..100.
    pub opacity: f64,
    /// A mask's area in place of the stroke. `size` doesn't widen it, it only gives the feather its width.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shape: Option<SegMask>,
    /// The restored pixels; without them the area draws nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fill: Option<DeblurFill>,
    /// The whole photo in place of an area: `points`, `size`, `feather`, `shape` and `fill` say nothing, `detail` is what it
    /// draws.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub whole: bool,
    /// What the model changed in the whole photo; without it the entry draws nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<DeblurDetail>,
}

impl Default for Deblur {
    fn default() -> Self {
        Self {
            kind: DeblurKind::Focus,
            points: Vec::new(),
            size: 0.05,
            feather: 50.0,
            opacity: 100.0,
            shape: None,
            fill: None,
            whole: false,
            detail: None,
        }
    }
}

impl Deblur {
    /// Largest brush radius, as a fraction of the long edge (a Remove spot's).
    pub const MAX_SIZE: f64 = 0.25;

    /// Values from outside brought into range; a picture that can't be one is dropped.
    pub fn sane(&mut self) {
        let d = Deblur::default();
        let held = |v: f64, hi: f64, or: f64| if v.is_finite() { v.clamp(0.0, hi) } else { or };
        self.size = held(self.size, Self::MAX_SIZE, d.size);
        self.feather = held(self.feather, 100.0, d.feather);
        self.opacity = held(self.opacity, 100.0, d.opacity);
        let side = |v: u32| (1..=MAX_DEBLUR_SIDE).contains(&(v as usize));
        self.fill.take_if(|f| !side(f.w) || !side(f.h) || f.bounds().is_none());
        self.detail.take_if(|d| !d.is_readable());
    }

    /// Whether its result is here.
    pub fn is_made(&self) -> bool {
        if self.whole { self.detail.is_some() } else { self.fill.is_some() }
    }
}

/// What the settings' whole-photo Deblur draws: what the model changed and how much of it (0..=1). `None` when there is none,
/// its opacity is 0 or it can't be read. A photo has one; of several only the first with a result counts.
pub fn whole_of(list: &[Deblur]) -> Option<(&DeblurDetail, f32)> {
    let d = list.iter().take(MAX_DEBLUR).find(|d| d.whole && d.detail.is_some())?;
    let opacity = (d.opacity / 100.0).clamp(0.0, 1.0) as f32;
    let detail = d.detail.as_ref().filter(|d| d.is_readable())?;
    (opacity > 0.0).then_some((detail, opacity))
}

/// `#[serde(deserialize_with)]` for the list: its first [`MAX_DEBLUR`] areas.
pub(crate) fn de_list<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Deblur>, D::Error> {
    crate::segmask::de_capped::<D, Deblur, MAX_DEBLUR>(d)
}

/// The pixels a model restored, encoded as a [`crate::SpotFill`]'s and always in the photo's plain light (its `plain`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct DeblurFill {
    pub w: u32,
    pub h: u32,
    /// The part of the photo they cover, normalized `[x0, y0, x1, y1]`.
    pub rect: [f64; 4],
    /// Linear value of code 255.
    pub scale: f32,
    /// (shared: every undo step of the photo holds the whole settings)
    #[serde(default)]
    pub data: Arc<str>,
    /// Index into a snapshot's shared table in place of `data`, as [`SegMask::grid`].
    #[serde(default)]
    pub grid: Option<u32>,
}

impl Serialize for DeblurFill {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(6))?;
        map.serialize_entry("w", &self.w)?;
        map.serialize_entry("h", &self.h)?;
        map.serialize_entry("rect", &self.rect)?;
        map.serialize_entry("scale", &self.scale)?;
        // (only a snapshot being written refers to its table: anywhere else the data is written, and a `grid` that came from
        // some document is dropped)
        match interned(&self.data) {
            Some(id) => map.serialize_entry("grid", &id)?,
            None => map.serialize_entry("data", &*self.data)?,
        }
        map.serialize_entry("plain", &true)?;
        map.end()
    }
}

impl DeblurFill {
    /// From `w × h` linear pixels over `rect`; `None` for an empty or oversized picture.
    pub fn from_linear(w: usize, h: usize, rect: [f64; 4], px: &[[f32; 3]]) -> Option<DeblurFill> {
        let (scale, codes) = fill_codes(w, h, MAX_DEBLUR_SIDE, px)?;
        Some(DeblurFill { w: w as u32, h: h as u32, rect, scale, data: pack_codes(w, &codes), grid: None })
    }

    /// The linear pixels, or `None` when the data is damaged or claims an absurd size.
    pub fn pixels(&self) -> Option<Vec<[f32; 3]>> {
        linear_of(&self.codes()?, self.scale)
    }

    fn codes(&self) -> Option<Vec<u8>> {
        unpack_codes(self.w as usize, self.h as usize, MAX_DEBLUR_SIDE, &self.data)
    }

    /// The covered part, normalized; `None` when damaged.
    pub fn bounds(&self) -> Option<[f64; 4]> {
        let r = self.rect;
        (r.iter().all(|v| v.is_finite()) && r[2] > r[0] && r[3] > r[1]).then_some(r)
    }

    /// A stable 64-bit digest of the data (cache keys: the text is megabytes).
    pub fn digest(&self) -> u64 {
        digest(&self.data)
    }

    /// The same pixels on the photo turned by `o` (their codes, moved: nothing is lost). `None` when damaged.
    pub fn turned(&self, o: Orientation) -> Option<DeblurFill> {
        let codes = self.codes()?;
        let r = self.bounds()?;
        let (w, h) = (self.w as usize, self.h as usize);
        let (tw, th) = if o.swaps_axes() { (h, w) } else { (w, h) };
        let mut out = vec![0u8; codes.len()];
        for (i, p) in codes.as_chunks::<3>().0.iter().enumerate() {
            let (x, y) = o.map((i % w) as f64 + 0.5, (i / w) as f64 + 0.5, w as f64, h as f64);
            let to = (y as usize * tw + x as usize) * 3;
            if let Some(q) = out.get_mut(to..to + 3) {
                q.copy_from_slice(p);
            }
        }
        let b = o.map_norm_rect(lightcraft_geom::Rect::new(r[0], r[1], r[2], r[3]));
        Some(DeblurFill { w: tw as u32, h: th as u32, rect: [b.x0, b.y0, b.x1, b.y1], scale: self.scale, data: pack_codes(tw, &out), grid: None })
    }
}

/// A stable 64-bit digest of `data`, eight bytes at a time.
fn digest(data: &str) -> u64 {
    let (words, rest) = data.as_bytes().as_chunks::<8>();
    let step = |h: u64, v: u64| (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29);
    let h = words.iter().fold(0xcbf2_9ce4_8422_2325 ^ data.len() as u64, |h, w| step(h, u64::from_le_bytes(*w)));
    rest.iter().fold(h, |h, b| step(h, u64::from(*b)))
}

/// What a model changed in the whole photo: how many stops brighter or darker it made each pixel of the original. Restored
/// pixels would be tens of megabytes; this is a grey JPEG of a megabyte or so.
///
/// It lies on the original as its file has it (the EXIF orientation applied, before the turns, crop and lens correction of the
/// settings), so nothing about it changes when the photo is turned.
///
/// The JPEG holds the changes in its first [`Self::map_size`] rows and columns: code 128 is no change, 255 is `range` stops
/// brighter, 1 as many darker. From row [`Self::marks_row`] on it holds, side by side, a [`MARK_SIDE`] square of the original's own
/// light at each of `marks`: a renderer that decodes the raw otherwise finds them in its own picture and so where the
/// changes belong.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct DeblurDetail {
    /// The original's size.
    pub w: u32,
    pub h: u32,
    /// The original's pixels to one of the picture's, along each side.
    #[serde(default = "one")]
    pub step: u32,
    pub range: f32,
    /// Where the squares were, their top left pixel in the original.
    #[serde(default, deserialize_with = "de_marks")]
    pub marks: Vec<[u32; 2]>,
    /// The JPEG in base64 (shared: every undo step of the photo holds the whole settings).
    #[serde(default)]
    pub data: Arc<str>,
    /// Index into a snapshot's shared table in place of `data`, as [`SegMask::grid`].
    #[serde(default)]
    pub grid: Option<u32>,
}

fn one() -> u32 {
    1
}

fn de_marks<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<[u32; 2]>, D::Error> {
    crate::segmask::de_capped::<D, [u32; 2], MAX_MARKS>(d)
}

impl Serialize for DeblurDetail {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(6))?;
        map.serialize_entry("w", &self.w)?;
        map.serialize_entry("h", &self.h)?;
        map.serialize_entry("step", &self.step)?;
        map.serialize_entry("range", &self.range)?;
        map.serialize_entry("marks", &self.marks)?;
        // (as a [`DeblurFill`]'s)
        match interned(&self.data) {
            Some(id) => map.serialize_entry("grid", &id)?,
            None => map.serialize_entry("data", &*self.data)?,
        }
        map.end()
    }
}

impl DeblurDetail {
    /// From the encoded picture.
    pub fn from_jpeg(size: (u32, u32), step: u32, range: f32, marks: Vec<[u32; 2]>, jpeg: &[u8]) -> Option<DeblurDetail> {
        let d = DeblurDetail { w: size.0, h: size.1, step, range, marks, data: base64_encode(jpeg).into(), grid: None };
        d.is_readable().then_some(d)
    }

    /// Whether the numbers are ones a picture can have (its data is not looked at).
    pub fn is_readable(&self) -> bool {
        let side = |v: u32| (1..=MAX_DETAIL_SIDE).contains(&v);
        side(self.w)
            && side(self.h)
            && u64::from(self.w) * u64::from(self.h) <= MAX_DETAIL_PIXELS
            && (1..=8).contains(&self.step)
            && self.range.is_finite()
            && self.range > 0.0
            && self.range <= 8.0
            && self.marks.len() <= MAX_MARKS
    }

    /// The encoded picture; `None` when the text is damaged.
    pub fn jpeg(&self) -> Option<Vec<u8>> {
        base64_decode(&self.data)
    }

    /// The size of the changes in the picture.
    pub fn map_size(&self) -> (usize, usize) {
        let step = self.step.max(1);
        (self.w.div_ceil(step) as usize, self.h.div_ceil(step) as usize)
    }

    /// The picture's row where the squares start (past the changes, at the next of the JPEG's 8 pixel blocks).
    pub fn marks_row(&self) -> usize {
        self.map_size().1.next_multiple_of(8)
    }

    /// The size of the whole picture.
    pub fn picture_size(&self) -> (usize, usize) {
        let (w, h) = self.map_size();
        if self.marks.is_empty() { (w, h) } else { (w.max(self.marks.len() * MARK_SIDE), self.marks_row() + MARK_SIDE) }
    }

    /// A stable 64-bit digest of the data (cache keys: the text is megabytes).
    pub fn digest(&self) -> u64 {
        digest(&self.data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DevelopSettings, SettingsGroup, extract_groups};
    use serde_json::json;

    fn picture(w: usize, h: usize) -> Vec<[f32; 3]> {
        (0..w * h).map(|i| [(i % w) as f32 / w as f32, (i / w) as f32 / h as f32, 0.25]).collect()
    }

    fn area() -> Deblur {
        Deblur {
            kind: DeblurKind::Shake,
            points: vec![Point::new(0.4, 0.5), Point::new(0.45, 0.55)],
            shape: Some(SegMask::from_logits(4, &[3.0; 16])),
            fill: DeblurFill::from_linear(6, 4, [0.3, 0.4, 0.6, 0.6], &picture(6, 4)),
            ..Default::default()
        }
    }

    #[test]
    fn an_area_comes_back_as_it_was_written() {
        let mut s = DevelopSettings::default();
        s.deblur.push(area());
        let v = s.to_json();
        assert_eq!((&v["deblur"][0]["kind"], &v["deblur"][0]["fill"]["plain"]), (&json!("shake"), &json!(true)));
        assert!(v["deblur"][0]["fill"].get("grid").is_none());
        assert_eq!(DevelopSettings::from_json(&v).unwrap(), s);
        let px = s.deblur[0].fill.as_ref().unwrap().pixels().unwrap();
        for (a, b) in px.iter().flatten().zip(picture(6, 4).iter().flatten()) {
            assert!((a - b).abs() < 0.01, "{a} {b}");
        }
    }

    #[test]
    fn without_areas_the_settings_keep_their_json_and_hash() {
        let s = DevelopSettings::default();
        assert!(s.to_json().get("deblur").is_none());
        let mut with = s.clone();
        with.deblur.push(area());
        assert_ne!(with.hash64(), s.hash64());
        // the hash follows the picture, not only its size
        let mut other = with.clone();
        let mut px = picture(6, 4);
        px[7][1] = 0.9;
        other.deblur[0].fill = DeblurFill::from_linear(6, 4, [0.3, 0.4, 0.6, 0.6], &px);
        assert_ne!(other.hash64(), with.hash64());
        with.deblur.clear();
        assert_eq!(with.hash64(), s.hash64());
        with.deblur.push(Deblur::default());
        assert!(s.is_unedited() && !with.is_unedited());
    }

    #[test]
    fn hostile_areas_are_bounded_and_never_fail_the_settings() {
        let many: Vec<_> = (0..100).map(|_| json!({"kind": "motion", "points": [[0.5, 0.5]]})).collect();
        let s = DevelopSettings::from_json(&json!({"deblur": many})).unwrap();
        assert_eq!((s.deblur.len(), s.deblur[0].kind), (MAX_DEBLUR, DeblurKind::Focus));
        assert_eq!(DevelopSettings::from_json(&json!({"deblur": [{"kind": 7}]})).unwrap().deblur[0].kind, DeblurKind::Focus);

        let fill = |w: u64, rect: [f64; 4]| json!({"w": w, "h": 4, "rect": rect, "scale": 1.0, "data": "AAAA", "plain": true});
        let v = json!({"deblur": [
            {"size": 1e9, "feather": -5.0, "opacity": 1e300, "fill": fill(1 << 31, [0.0, 0.0, 1.0, 1.0])},
            {"fill": fill(4, [0.5, 0.0, 0.5, 1.0])},
        ]});
        let raw = DevelopSettings::from_json(&v).unwrap();
        assert!(raw.deblur.iter().all(|d| d.fill.as_ref().is_some_and(|f| f.pixels().is_none())));
        assert!(raw.deblur[1].fill.as_ref().unwrap().turned(Orientation::Rotate90).is_none());
        let s = DevelopSettings::from_untrusted_json(&v).unwrap();
        assert_eq!((s.deblur[0].size, s.deblur[0].feather, s.deblur[0].opacity), (Deblur::MAX_SIZE, 0.0, 100.0));
        assert!(s.deblur.iter().all(|d| d.fill.is_none()));
        let bad_scale = DeblurFill { scale: f32::NAN, ..area().fill.unwrap() };
        assert!(bad_scale.pixels().is_none());
    }

    #[test]
    fn a_picture_may_be_larger_than_a_spots_but_not_past_its_own_cap() {
        let side = crate::segmask::MAX_FILL_SIDE + 1;
        let flat = vec![[0.5; 3]; side];
        assert!(crate::SpotFill::from_linear(side, 1, [0.0, 0.0, 1.0, 1.0], &flat).is_none(), "a spot's cap stays");
        assert!(DeblurFill::from_linear(side, 1, [0.0, 0.0, 1.0, 1.0], &flat).unwrap().pixels().is_some());
        let side = MAX_DEBLUR_SIDE + 1;
        assert!(DeblurFill::from_linear(side, 1, [0.0, 0.0, 1.0, 1.0], &vec![[0.5; 3]; side]).is_none());
    }

    #[test]
    fn no_copy_or_preset_carries_an_area() {
        let mut s = DevelopSettings::default();
        s.deblur.push(area());
        assert!(extract_groups(&s, &SettingsGroup::ALL).get("deblur").is_none());
        let pasted = s.merged(&extract_groups(&DevelopSettings::default(), &SettingsGroup::ALL)).unwrap();
        assert_eq!(pasted.deblur, s.deblur, "and what is pasted leaves the photo's own");
        // a partial made by hand that names one
        for amount in [1.0, 0.7] {
            assert_eq!(crate::apply_partial(&s, &json!({"deblur": [], "light": {"exposure": 1.0}}), amount).deblur, s.deblur);
        }
    }

    fn whole() -> Deblur {
        let detail = DeblurDetail::from_jpeg((600, 401), 1, 2.0, vec![[8, 16], [300, 200]], &[1, 2, 3, 4, 5]).unwrap();
        Deblur { kind: DeblurKind::Shake, whole: true, detail: Some(detail), ..Default::default() }
    }

    #[test]
    fn the_whole_photo_comes_back_as_it_was_written() {
        let s = DevelopSettings { deblur: vec![whole(), area()], ..Default::default() };
        let v = s.to_json();
        assert_eq!(v["deblur"][0]["whole"], json!(true));
        assert!(v["deblur"][1].get("whole").is_none() && v["deblur"][1].get("detail").is_none(), "an area's JSON stays as it was");
        assert!(v["deblur"][0]["detail"].get("grid").is_none());
        assert_eq!(DevelopSettings::from_json(&v).unwrap(), s);
        assert_eq!(DevelopSettings::from_untrusted_json(&v).unwrap().deblur, s.deblur);
        let d = s.deblur[0].detail.as_ref().unwrap();
        assert_eq!((d.jpeg().unwrap(), d.map_size(), d.marks_row(), d.picture_size()), (vec![1, 2, 3, 4, 5], (600, 401), 408, (600, 472)));
        assert_eq!(DeblurDetail { step: 2, marks: Vec::new(), ..d.clone() }.picture_size(), (300, 201));
        // the hash follows the picture
        let mut other = s.clone();
        other.deblur[0].detail = DeblurDetail::from_jpeg((600, 401), 1, 2.0, d.marks.clone(), &[1, 2, 3, 4, 6]);
        assert_ne!(other.hash64(), s.hash64());
    }

    #[test]
    fn what_the_whole_photo_draws_is_the_first_result_and_never_nonsense() {
        let empty = Deblur { whole: true, ..Default::default() };
        assert!(whole_of(&[area(), empty.clone()]).is_none(), "an area, and one still being made");
        assert!(!empty.is_made() && whole().is_made() && area().is_made());
        let half = Deblur { opacity: 50.0, ..whole() };
        assert_eq!(whole_of(&[empty, half, whole()]).unwrap().1, 0.5);
        for d in [Deblur { opacity: 0.0, ..whole() }, Deblur { opacity: f64::NAN, ..whole() }] {
            assert!(whole_of(&[d]).is_none());
        }
        let good = whole().detail.unwrap();
        for bad in [
            DeblurDetail { w: 0, ..good.clone() },
            DeblurDetail { h: u32::MAX, ..good.clone() },
            DeblurDetail { w: 60_000, h: 60_000, ..good.clone() },
            DeblurDetail { step: 0, ..good.clone() },
            DeblurDetail { range: f32::NAN, ..good.clone() },
            DeblurDetail { range: 1e30, ..good },
        ] {
            let mut d = Deblur { detail: Some(bad), ..whole() };
            assert!(whole_of(std::slice::from_ref(&d)).is_none());
            d.sane();
            assert!(d.detail.is_none() && d.whole);
        }
        let marks: Vec<_> = (0..50).map(|i| [i, i]).collect();
        let v = json!({"deblur": [{"whole": true, "detail": {"w": 9, "h": 9, "range": 1.0, "marks": marks}}]});
        let s = DevelopSettings::from_json(&v).unwrap();
        assert_eq!((s.deblur[0].detail.as_ref().unwrap().marks.len(), s.deblur[0].detail.as_ref().unwrap().step), (MAX_MARKS, 1));
    }

    #[test]
    fn a_turned_picture_keeps_its_pixels() {
        let f = area().fill.unwrap();
        let t = f.turned(Orientation::Rotate90).unwrap();
        assert_eq!((t.w, t.h), (4, 6));
        // clockwise: (x, y) to (1 - y, x)
        for (a, b) in t.rect.iter().zip([0.4, 0.3, 0.6, 0.6]) {
            assert!((a - b).abs() < 1e-12, "{:?}", t.rect);
        }
        let (old, new) = (f.pixels().unwrap(), t.pixels().unwrap());
        assert_eq!(new[3], old[0], "the top left pixel is now the top right one");
        for o in (0..8).map(|k| Orientation::from_parts(k >= 4, k % 4)) {
            let back = f.turned(o).and_then(|t| t.turned(o.inverse())).unwrap();
            assert_eq!((back.w, back.h, &back.data), (f.w, f.h, &f.data), "{o:?}");
        }
    }
}
