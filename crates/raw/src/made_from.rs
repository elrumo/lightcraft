//! The camera's raw a DNG was made of, as far as DNG has no words for it.
//!
//! Most camera raws hold no colour matrices: what they look like here comes from the camera's model, its own JPEG and rules that go by
//! the maker's format (which white-balance scale, which tone, how black levels are read). DNG tags can only come close to that, and are
//! what other programs read. So that a raw made into a DNG on import stays the photo it was, the DNG also carries a [`MadeFrom`] in its
//! `DNGPrivateData`, the tag DNG has for what one program tells itself, and the decoder gives such a file back as the raw it was: the
//! maker's format, its white balance and levels, no matrices. A DNG without one, or whose record doesn't fit its picture, is a DNG like
//! any other.
//!
//! The record comes from a file, so it is taken as hostile: its size is bounded, its numbers are finite and in range, and it can't say
//! anything of the picture's geometry.

use craft_tiff::{ParseOptions, Tiff, Value, tags as t};
use serde::{Deserialize, Serialize};

use crate::{BlackLevel, ColorData, DngCarry, RawFormat, RawImage, kelvin_presets::KelvinPresets};

/// What the record's bytes start with (DNG: the name of the maker of the data, ending in a zero), before the deflated JSON.
const SIGNATURE: &[u8] = b"LightCraft camera raw 1\0";
/// The most bytes read of it, packed and unpacked (a record is some 10 to 100 kB).
const MAX_PACKED: usize = 2 << 20;
const MAX_JSON: usize = 16 << 20;
/// No number a record holds is as big as this: every one of them fits an `f32`.
const MAX_NUMBER: f64 = 1e30;

/// The file a DNG was made of.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFile {
    pub name: String,
    pub size: u64,
    /// Hash of its bytes, as the library that made the DNG knew it.
    pub hash: String,
    /// Its format as a photo's (`NEF`).
    pub format: String,
}

/// The camera's raw a DNG was made of (see the module docs).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MadeFrom {
    pub file: SourceFile,
    format: RawFormat,
    /// The samples it was made with: a file that holds other ones isn't that raw any more.
    width: usize,
    height: usize,
    cpp: usize,
    black: BlackLevel,
    white: Vec<f32>,
    wb_multipliers: Option<[f32; 3]>,
    /// The raw's colour, without its profile look: `profile` says that it has one, which is in the DNG's own tags.
    color: ColorData,
    profile: bool,
    /// How many of the DNG's `OpcodeList3` are the raw's own; those after them are there for other programs.
    own_opcodes: usize,
    /// What the engine works out from the raw and its camera JPEG when it opens it (its own JSON).
    pub look: Option<String>,
}

impl MadeFrom {
    /// The record for `raw`, decoded from `file`.
    pub fn new(file: SourceFile, raw: &RawImage) -> Self {
        let profile = raw.color.profile != Default::default();
        Self {
            file,
            format: raw.format,
            width: raw.width,
            height: raw.height,
            cpp: raw.cpp,
            black: raw.black.clone(),
            white: raw.white.clone(),
            wb_multipliers: raw.wb_multipliers,
            color: ColorData { profile: Default::default(), ..raw.color.clone() },
            profile,
            own_opcodes: raw.opcodes.list3.len(),
            look: None,
        }
    }

    fn pack(&self) -> Option<Vec<u8>> {
        let json = serde_json::to_vec(self).ok().filter(|j| j.len() <= MAX_JSON)?;
        let packed = [SIGNATURE, &miniz_oxide::deflate::compress_to_vec_zlib(&json, 8)].concat();
        (packed.len() <= MAX_PACKED).then_some(packed)
    }

    fn unpack(bytes: &[u8]) -> Option<Self> {
        let packed = bytes.strip_prefix(SIGNATURE).filter(|_| bytes.len() <= MAX_PACKED)?;
        let json = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(packed, MAX_JSON).ok()?;
        let mut of: Self = read_json(&json)?;
        of.color = of.color.checked()?;
        of.usable().then_some(of)
    }

    fn usable(&self) -> bool {
        let b = &self.black;
        let sites = b.repeat_rows.checked_mul(b.repeat_cols).and_then(|n| n.checked_mul(self.cpp));
        self.format != RawFormat::Dng
            && self.format.is_supported()
            && (b.values.len() == 1 || sites == Some(b.values.len()))
            && (1..=64).contains(&b.repeat_rows)
            && (1..=64).contains(&b.repeat_cols)
            && (self.white.len() == 1 || self.white.len() == self.cpp)
            && self.white.iter().all(|w| *w > 0.0)
            && self.wb_multipliers.is_none_or(|m| m.iter().all(|v| *v > 0.0))
    }

    /// Whether `img` is the picture this was written with.
    pub(crate) fn fits(&self, img: &RawImage) -> bool {
        let a = img.active_area;
        (img.width, img.height, img.cpp) == (self.width, self.height, self.cpp)
            && (self.black.delta_h.is_empty() || self.black.delta_h.len() == a.width)
            && (self.black.delta_v.is_empty() || self.black.delta_v.len() == a.height)
            && self.own_opcodes <= img.opcodes.list3.len()
    }

    /// Make `img`, the DNG as its tags describe it, the raw it was made of ([`Self::fits`]).
    pub(crate) fn restore(self, img: &mut RawImage) {
        let profile = if self.profile { std::mem::take(&mut img.color.profile) } else { Default::default() };
        img.color = ColorData { profile, ..self.color };
        (img.format, img.black, img.white, img.wb_multipliers) = (self.format, self.black, self.white, self.wb_multipliers);
        img.opcodes.list3.truncate(self.own_opcodes);
    }
}

/// The record in `dng`, when there is a sound one. What [`crate::decode`] gives for the file is that raw (its `format` says so) unless
/// the record doesn't fit the picture.
pub fn made_from(dng: &[u8]) -> Option<MadeFrom> {
    let tiff = Tiff::parse_with(dng, &ParseOptions { max_ifds: 256, ..Default::default() }).ok()?;
    let ifd = tiff.ifds.first()?;
    ifd.contains(t::DNG_VERSION).then(|| ifd.get(t::DNG_PRIVATE_DATA)?.value.as_bytes().and_then(MadeFrom::unpack)).flatten()
}

impl DngCarry {
    /// Have the DNG open here as the raw it is made of. (The raw's own private data, if it is a DNG's, gives way.)
    pub fn made_from(&mut self, of: &MadeFrom) {
        self.drop_made_from();
        if let Some(packed) = of.pack() {
            self.ifd0.retain(|(tag, _)| *tag != t::DNG_PRIVATE_DATA);
            self.ifd0.push((t::DNG_PRIVATE_DATA, Value::Byte(packed)));
        }
    }

    /// Leave such a record out: the picture written isn't that raw any more.
    pub(crate) fn drop_made_from(&mut self) {
        self.ifd0.retain(|(tag, value)| *tag != t::DNG_PRIVATE_DATA || !value.as_bytes().is_some_and(|b| b.starts_with(SIGNATURE)));
    }
}

/// `json` as a `T`, when every number in it is one an `f32` can hold (JSON has no infinity, but a number too big for a float reads as one).
pub fn read_json<T: serde::de::DeserializeOwned>(json: &[u8]) -> Option<T> {
    fn sound(v: &serde_json::Value) -> bool {
        match v {
            serde_json::Value::Number(n) => n.as_f64().is_some_and(|n| n.abs() < MAX_NUMBER),
            serde_json::Value::Array(a) => a.iter().all(sound),
            serde_json::Value::Object(o) => o.values().all(sound),
            _ => true,
        }
    }
    let value = serde_json::from_slice(json).ok().filter(sound)?;
    serde_json::from_value(value).ok()
}

impl ColorData {
    /// `self`, read from a record, if the colour model can work with it: gains above zero, a sane exposure and presets that make a curve.
    /// (Its matrices are looked at where they are used, as a DNG's are.)
    fn checked(mut self) -> Option<Self> {
        let gains = |g: Option<[f64; 3]>| g.is_none_or(|g| g.iter().all(|v| *v > 0.0));
        let white = self.as_shot_white_xy.is_none_or(|w| w.x > 0.0 && w.y > 0.0 && w.x + w.y <= 1.0);
        let recorded = self.recorded_wb.is_none_or(|m| m.iter().all(|v| *v > 0.0));
        if !(gains(self.analog_balance) && gains(self.as_shot_neutral) && white && recorded && self.baseline_exposure.abs() <= 32.0) {
            return None;
        }
        if let Some(presets) = self.kelvin_presets.take() {
            self.kelvin_presets = Some(KelvinPresets::checked(presets)?);
        }
        Some(self)
    }
}

#[cfg(test)]
mod tests;
