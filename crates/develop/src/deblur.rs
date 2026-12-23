//! Deblur's setting: areas of the photo a model restored detail in, each with the pixels it answered, so rendering never
//! needs the model (`docs/deblur.md`).

use std::sync::Arc;

use lightcraft_geom::{Orientation, Point};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::segmask::{SegMask, fill_codes, interned, linear_of, pack_codes, unpack_codes};

/// Most Deblur areas a photo keeps (the rest of a longer list is not read).
pub const MAX_DEBLUR: usize = 32;
/// Largest side of a [`DeblurFill`], in pixels of the original: it is stored one to one, unlike a
/// [`crate::SpotFill`], and an area over it is refused.
pub const MAX_DEBLUR_SIDE: usize = 2048;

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
}

impl Default for Deblur {
    fn default() -> Self {
        Self { kind: DeblurKind::Focus, points: Vec::new(), size: 0.05, feather: 50.0, opacity: 100.0, shape: None, fill: None }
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
    }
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

    /// A stable 64-bit digest of the data, eight bytes at a time (cache keys: the text is megabytes).
    pub fn digest(&self) -> u64 {
        let (words, rest) = self.data.as_bytes().as_chunks::<8>();
        let step = |h: u64, v: u64| (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29);
        let h = words.iter().fold(0xcbf2_9ce4_8422_2325 ^ self.data.len() as u64, |h, w| step(h, u64::from_le_bytes(*w)));
        rest.iter().fold(h, |h, b| step(h, u64::from(*b)))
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
