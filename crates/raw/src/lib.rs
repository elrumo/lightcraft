//! RAW decoding for LightCraft.
//!
//! - [`probe`] recognises raw containers; [`decode`] turns a file into a [`RawImage`] (sensor data + everything
//!   needed to render it: CFA, black/white levels, active area, default crop, orientation, DNG colour tags,
//!   opcode lists, [`Metadata`]); [`embedded_preview`] returns the largest embedded JPEG (or DNG 1.7 JPEG XL) preview;
//!   [`semantic_masks`] reads a DNG's semantic masks (segmentation mattes, e.g. iPhone ProRAW's sky matte).
//! - [`RawImage::normalized`] subtracts black, scales white to 1.0 and crops to the active area (applying DNG
//!   `OpcodeList1`/`OpcodeList2`); [`demosaic`] turns CFA data into camera-RGB [`Rgb32f`];
//!   [`RawImage::develop`] does all of it plus `OpcodeList3` and the default crop; [`RawImage::develop_balanced`]
//!   and [`RawImage::develop_balanced_masked`] do the same after white-balancing the mosaic (the 1:1 view and unbinned
//!   engine loads, including ordinary exports; lossy DNG export and Photo Merge frames still use [`RawImage::develop`]);
//!   [`RawImage::develop_binned`] produces the development at 1/k of the size straight from the mosaic
//!   (previews, thumbnails; [`RawImage::develop_binned_masked`] with the mask of blocks holding clipped samples, for [`highlight`]).
//! - [`color`] implements the DNG colour model (dual-illuminant interpolation, forward matrices, white balance)
//!   and produces camera → linear Rec.2020 D65 matrices; [`profile`] reads and applies a DNG's own profile
//!   look tables and tone curve, and [`gaintable`] its gain table map (Apple ProRAW's local tone mapping).
//!
//! Formats: DNG (uncompressed, lossless JPEG, lossy JPEG (Smart Previews), Deflate incl. floating point, JPEG XL (DNG 1.7,
//! `jxl` feature, on by default), tiled/stripped, CFA and LinearRaw),
//! Canon CR2 / CR3 (lossless CRX Bayer and version 0x100/0x200 C-RAW) / CRW (the CIFF bodies of 2000–2004; clean-room-derived
//! compression, `vendor::crw`; the PowerShot G5's anomalous coding is refused), Nikon NEF/NRW (uncompressed, Huffman lossless / lossy compressed), Sony ARW (uncompressed, ARW2, lossless), Fujifilm RAF (uncompressed Bayer
//! and X-Trans, lossless and lossy compressed), Panasonic RW2 / Leica RWL / Panasonic RAW (every raw format: compressed 4 and 6, the prefix-coded strips of 8,
//! packed 2/5/7, the 16-bit words of the oldest bodies), Pentax PEF (uncompressed, Huffman), Olympus/OM System ORF (supported uncompressed and compressed sensor files through `craft-raw`).
//! [`embedded_preview`] covers these containers' JPEG previews. Variants we can't decode yet (CR3 unverified marker families / C-RAW configurations) return [`RawError::Unsupported`]; each vendor module documents its sources
//! (public specifications, tag-name documentation, black-box analysis of CC0 samples) and gaps. Non-DNG files carry no
//! colour matrix: [`spectral`] has matrices fitted to measured spectral sensitivities for 52 models, and
//! otherwise [`color`] falls back to a documented neutral model. The decoders never panic on malformed input.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod binned;
mod bridge;
pub mod color;
mod convert;
mod cr3roll;
pub mod dcp;
pub mod demosaic;
pub mod depth;
mod dngextra;
mod dngjxl;
pub mod dngwrite;
pub mod gaintable;
pub mod highlight;
mod hotpixel;
pub mod kelvin_builtin;
pub mod kelvin_presets;
pub mod made_from;
mod makernote;
pub use craft_raw::lens_metadata;
pub mod opcodes;
pub mod profile;
mod saturation;
pub mod semantic;
pub use craft_raw::sparse;
pub mod spectral;
mod wb_estimate;

/// Synthetic inputs for other crates' tests (craft-raw's, where the decoders they exercise live).
#[cfg(feature = "testdata")]
pub mod testdata {
    pub use craft_raw::testdata::{OlympusOrf, PRESET_KELVIN, PanasonicRw2, vc5_stream};
}

pub use cr3roll::cr3_pictures;
pub use craft_raw::preview::jpeg_frame;
pub use craft_raw::{
    BlackLevel, Cfa, MAX_SAMPLES, PREVIEW_PREFIX, PreviewColorSpace, PreviewRange, RawData, RawError, RawFormat, Rect, Result, SemanticMask,
    bounded_preview, embedded_preview, embedded_preview_color_space, embedded_preview_covering, embedded_preview_dynamic_range_optimized,
    embedded_preview_from_range, ljpeg, probe, semantic_masks, set_max_parallel_tiles, stretched_height,
};
pub use demosaic::{Method, demosaic};
pub use dngextra::{DngCarry, RewriteError, SmallerDng, verify_rewrite, write_dng_smaller};
pub use dngwrite::{
    DngCompression, DngWriteOptions, LinearDngLook, write_dng, write_dng_carrying, write_dng_with_size, write_linear_dng, write_rendered_dng,
};
pub use hotpixel::HOT_PIXEL_MAX_SHARE;
pub use lens_metadata::LensMetadata;
pub use lightcraft_color::Mat3;
pub use lightcraft_geom::Orientation;
pub use lightcraft_meta::Metadata;
pub use lightcraft_raster::Rgb32f;
pub use made_from::{MadeFrom, SourceFile, made_from};
pub use opcodes::{Opcode, OpcodeLists};

/// Compatibility identity for ORF support checks and cached sensor pixels. Change this when
/// ORF support or its pixel interpretation changes, including within the same app version.
pub const ORF_DECODER_VERSION: &str = "orf-shared-sensor-v1";

use lightcraft_color::Xy;
use serde::{Deserialize, Serialize};

/// Checked product of input-derived dimensions, in u64 so it cannot wrap
/// on either 32-bit (wasm32) or 64-bit targets. The arguments are u64 too, so callers can feed
/// unchecked products of header values (row bytes, sample counts) without truncating on 32-bit.
///
/// Returns `None` on overflow, zero, or when the product exceeds [`MAX_SAMPLES`].
pub(crate) fn checked_pixel_count(width: u64, height: u64) -> Option<u64> {
    width.checked_mul(height).filter(|&n| n > 0 && n <= MAX_SAMPLES as u64)
}

/// Whether [`decode`] reads this container (possibly not every compression inside it): `craft-raw`'s makers and
/// the ones still decoded here (Canon CR3, Sony ARW, Fujifilm RAF, Panasonic RW2).
pub fn is_supported(format: RawFormat) -> bool {
    format.is_supported()
}

#[cfg(test)]
pub(crate) fn bayer(s: &'static str) -> Cfa {
    Cfa::bayer(s).unwrap_or(Cfa { width: 2, height: 2, origin_x: 0, origin_y: 0, pattern: vec![0, 1, 1, 2] })
}

/// A CFA pattern this crate can address: 1 to 16 sites a side, one colour index per site.
pub(crate) fn cfa_valid(c: &Cfa) -> bool {
    c.width > 0 && c.height > 0 && c.width <= 16 && c.height <= 16 && c.pattern.len() == c.width * c.height
}

/// The frame an Olympus / OM System body's aspect-ratio setting (3:2, 16:9, 1:1, …) cuts from its 4:3 picture, as `[x0, y0, x1, y1]`
/// fractions of the picture the sensor data and the embedded JPEG show; `None` for 4:3 and for files that don't say
/// (craft-raw's ORF reader). It works on every ORF, decodable or not.
pub fn olympus_aspect_frame(bytes: &[u8]) -> Option<[f64; 4]> {
    craft_raw::olympus_aspect_frame(bytes)
}

/// The temperature (K) and tint of the white an Olympus / OM System body balanced a shot to, read from its maker note: the
/// as-shot gains placed on the curve through the body's own white-balance presets (craft-raw's ORF reader). It works on every
/// ORF, decodable or not; `None` for a file without the presets (the E-10, E-20, C-series and compacts with two fields).
pub fn olympus_as_shot_kelvin(bytes: &[u8]) -> Option<(f64, f64)> {
    let (presets, gains) = craft_raw::olympus_as_shot_white_balance(bytes)?;
    convert::kelvin_presets(&presets)?.temp_tint(gains)
}

/// Decode a raw file. A DNG this program made of a camera's raw on import comes back as that raw ([`made_from`]).
pub fn decode(bytes: &[u8]) -> Result<RawImage> {
    decode_with(bytes, Mode::Full)
}

/// [`decode`] at a smaller size, for a picture whose default crop needs a long edge of only `min_long` px: a DNG
/// that keeps reduced-resolution copies of its LinearRaw image (Lightroom's HDR and panorama merges keep 256 to 2048
/// px ones) decodes the smallest that covers it. The image has the full one's levels, colour and metadata; its
/// active area and crop are scaled to its size. `Ok(None)` when the file keeps no such copy: decode it whole.
pub fn decode_reduced(bytes: &[u8], min_long: usize) -> Result<Option<RawImage>> {
    convert::decode_reduced(bytes, min_long)
}

/// Everything [`decode`] learns about a raw file except its samples: geometry, orientation, CFA,
/// colour data, as-shot white balance, opcode lists (embedded lens corrections), metadata — read
/// from the headers without decompressing the pixel data, for imports. Equal to
/// [`RawImage::info`] of the decoded image. Black and white levels are not included (some formats
/// measure them from the samples).
///
/// A few formats derive part of this from the samples themselves (Nikon NEF: optically masked trailing columns;
/// Olympus ORF: the bit depth of 16-bit files, and the CFA phase of files without an Exif `CFAPattern`; Pentax PEF
/// without crop tags: dark borders; Epson ERF and Mamiya MEF: the white balance, estimated from the samples).
/// Those read the samples they need and drop them; a compressed NEF reads only the rows its masked columns are
/// judged from (issue #708).
pub fn probe_info(bytes: &[u8]) -> Result<RawInfo> {
    decode_with(bytes, Mode::Header).map(RawImage::into_info)
}

/// Decode a file already reduced to `k × k` blocks: each block is the mean of its (normalised, linearized) samples, or
/// their maximum where one reaches `clip` of the sensor range, as [`RawImage::develop_binned`] makes them, but the
/// full-size samples are never held, so a thumbnail or preview of a 48 MP file takes a fraction of the memory. The
/// result is an ordinary, smaller [`RawImage`] (default crop applied; `develop` it as usual). `None` when the file
/// can't be read that way (today three-samples-per-pixel integer DNGs, Apple ProRAW and Adobe's linear DNGs, with a flat
/// black level, no opcodes and no row/column interleave), and the caller decodes it in full.
pub fn decode_binned(bytes: &[u8], k: usize, clip: f32) -> Result<Option<RawImage>> {
    match probe(bytes).ok_or(RawError::NotRaw)? {
        RawFormat::Dng => convert::decode_binned(bytes, k, clip),
        _ => Ok(None),
    }
}

/// How much of a file a decoder reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Headers and samples.
    Full,
    /// Headers only: the returned image has no samples, and black/white levels measured from
    /// the samples are placeholders. Only [`RawImage::into_info`] may look at it.
    Header,
}

fn decode_with(bytes: &[u8], mode: Mode) -> Result<RawImage> {
    if probe(bytes).is_none() {
        return Err(RawError::NotRaw);
    }
    convert::decode(bytes, mode)
}

/// A raw file's description without its samples (see [`probe_info`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RawInfo {
    pub format: RawFormat,
    /// Full sensor data dimensions (including masked borders).
    pub width: usize,
    pub height: usize,
    pub cpp: usize,
    pub cfa: Option<Cfa>,
    pub bits: u32,
    pub active_area: Rect,
    /// Default crop relative to the active area.
    pub crop: Rect,
    pub orientation: Orientation,
    pub color: ColorData,
    pub wb_multipliers: Option<[f32; 3]>,
    pub opcodes: OpcodeLists,
    pub metadata: Metadata,
    /// Lens-correction tables the file records, decoded but not necessarily applied (see [`crate::lens_metadata`]).
    #[serde(default)]
    pub lens_metadata: LensMetadata,
    /// See [`RawImage::pixel_aspect`].
    #[serde(default = "square_pixels")]
    pub pixel_aspect: f32,
}

fn square_pixels() -> f32 {
    1.0
}

impl RawInfo {
    /// Size of the developed image before orientation: the default crop, else the active area, with the rows
    /// stretched for non-square pixels.
    pub fn developed_size(&self) -> (usize, usize) {
        let c = self.crop.clipped(self.active_area.width, self.active_area.height);
        let (w, h) = if c.width > 1 && c.height > 1 { (c.width, c.height) } else { (self.active_area.width, self.active_area.height) };
        (w, stretched_height(h, self.pixel_aspect))
    }
}

/// DNG colour tags (DNG 1.7 chapter 6). Matrices are 3×3 (three-colour cameras).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ColorData {
    /// `CalibrationIlluminant1/2` (Exif LightSource codes; 0 = unknown).
    pub illuminant: [u16; 2],
    /// `ColorMatrix1/2`: XYZ → reference camera.
    pub color_matrix: [Option<Mat3>; 2],
    /// `ForwardMatrix1/2`: white-balanced camera → XYZ D50.
    pub forward_matrix: [Option<Mat3>; 2],
    /// `CameraCalibration1/2`.
    pub camera_calibration: [Option<Mat3>; 2],
    pub analog_balance: Option<[f64; 3]>,
    pub as_shot_neutral: Option<[f64; 3]>,
    pub as_shot_white_xy: Option<Xy>,
    /// EV to add for a "normal" rendering (`BaselineExposure` + `BaselineExposureOffset`).
    /// A full CR3 decode also includes compensation for sample-derived white headroom;
    /// a header-only probe cannot determine that adjustment.
    pub baseline_exposure: f64,
    /// `BaselineSharpness`: sharpening relative to a reference camera (`None`: the DNG default,
    /// 1). Read and written back by DNG export; rendering doesn't use it yet.
    #[serde(default)]
    pub baseline_sharpness: Option<f64>,
    /// The file's own camera-profile look (`ProfileHueSatMap*`, `ProfileLookTable*`,
    /// `ProfileToneCurve`), applied by [`color`]'s users at render time, and its
    /// `ProfileGainTableMap*`, kept (a DNG export writes it back) and rendered only when a photo's
    /// "Camera local tone mapping" option asks for it (`lightcraft_pipeline::local_tone`).
    #[serde(default)]
    pub profile: profile::ProfileLook,
    /// The camera's white-balance presets at stated temperatures (Sony ARW, Canon CR2), which give a raw without colour
    /// matrices a Kelvin scale ([`kelvin_presets`]). Not a DNG tag: nothing else reads it.
    #[serde(default)]
    pub kelvin_presets: Option<kelvin_presets::KelvinPresets>,
    /// The as-shot white-balance multipliers `[red, 1, blue]` of a file whose samples are stored white-balanced (Canon
    /// sRAW / mRAW, where `wb_multipliers` is 1): what a Kelvin scale reads the as-shot white from. Not a DNG tag.
    #[serde(default)]
    pub recorded_wb: Option<[f32; 3]>,
    /// The as-shot multipliers (green = 1) the samples were already balanced with: Sony's downsized lossless (M / S)
    /// ARWs store white-balanced linear YCbCr, so their `wb_multipliers` are unit and render as delivered. A white
    /// balance scale reads As Shot from these instead. Not a DNG tag.
    ///
    /// Preparatory (issue #4078): nothing sets this for a decoded file yet. The RAW converter (`convert::color`)
    /// passes `None` until a follow-up maps the value `craft-raw` reads, so real M / S files still read As Shot from
    /// their unit multipliers. (`recorded_wb` is the same idea for Canon's files, whose reading is in use.)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balanced_with: Option<[f32; 3]>,
}

/// A decoded raw image.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RawImage {
    pub format: RawFormat,
    /// Full sensor data dimensions (including masked borders).
    pub width: usize,
    pub height: usize,
    /// Samples per pixel: 1 = CFA or monochrome, 3 = linear RGB (LinearRaw / demosaiced DNG).
    pub cpp: usize,
    pub data: RawData,
    /// CFA pattern anchored at pixel (0, 0) of the full data; `None` for linear / monochrome data.
    pub cfa: Option<Cfa>,
    /// Significant bits of the stored samples (informational).
    pub bits: u32,
    pub black: BlackLevel,
    /// White (clip) level per sample (after linearization).
    pub white: Vec<f32>,
    /// Area of valid image data within the full data.
    pub active_area: Rect,
    /// Default crop relative to the active area.
    pub crop: Rect,
    pub orientation: Orientation,
    pub color: ColorData,
    /// As-shot white-balance multipliers from vendor maker notes (green = 1), when known (non-DNG).
    pub wb_multipliers: Option<[f32; 3]>,
    /// Whether a `LinearizationTable` was applied to `data`.
    pub linearized: bool,
    /// Height of a sensor pixel over its width (1.0 for square pixels). The D1X and D1H write 2.0: their frame is
    /// 4028 x 1324 and the picture is 3:2 only once the rows are doubled. [`Self::develop`] stretches the rows by
    /// this factor.
    pub pixel_aspect: f32,
    pub opcodes: OpcodeLists,
    pub metadata: Metadata,
    /// Lens-correction tables the file records, decoded but not necessarily applied (see [`crate::lens_metadata`]); only
    /// validated components are in `opcodes`.
    #[serde(default)]
    pub lens_metadata: LensMetadata,
}

pub use craft_develop::sensor::Normalized;

impl RawImage {
    /// The description without the samples (what [`probe_info`] returns for the same file).
    pub fn info(&self) -> RawInfo {
        RawInfo {
            format: self.format,
            width: self.width,
            height: self.height,
            cpp: self.cpp,
            cfa: self.cfa.clone(),
            bits: self.bits,
            active_area: self.active_area,
            crop: self.crop,
            orientation: self.orientation,
            color: self.color.clone(),
            wb_multipliers: self.wb_multipliers,
            opcodes: self.opcodes.clone(),
            metadata: self.metadata.clone(),
            lens_metadata: self.lens_metadata.clone(),
            pixel_aspect: self.pixel_aspect,
        }
    }

    /// [`Self::info`], dropping the samples.
    pub fn into_info(self) -> RawInfo {
        RawInfo {
            format: self.format,
            width: self.width,
            height: self.height,
            cpp: self.cpp,
            cfa: self.cfa,
            bits: self.bits,
            active_area: self.active_area,
            crop: self.crop,
            orientation: self.orientation,
            color: self.color,
            wb_multipliers: self.wb_multipliers,
            opcodes: self.opcodes,
            metadata: self.metadata,
            lens_metadata: self.lens_metadata,
            pixel_aspect: self.pixel_aspect,
        }
    }

    /// Validate internal consistency (dimensions vs data length, CFA shape, rectangles).
    pub fn validate(&self) -> Result<()> {
        self.check(true)
    }

    fn check(&self, samples: bool) -> Result<()> {
        if self.width == 0 || self.height == 0 || !(1..=4).contains(&self.cpp) {
            return Err(RawError::Corrupt("bad dimensions".into()));
        }
        // two samples a pixel are neither one colour nor RGB: nothing downstream can develop them (issue #1511)
        if self.cpp == 2 {
            return Err(RawError::Unsupported("2 samples per pixel".into()));
        }
        if samples {
            let expected = crate::checked_pixel_count(self.width as u64, self.height as u64)
                .and_then(|n| n.checked_mul(self.cpp as u64))
                .ok_or_else(|| RawError::Corrupt("data length mismatch".into()))?;
            let actual = u64::try_from(self.data.len()).map_err(|_| RawError::Corrupt("data length mismatch".into()))?;
            if actual != expected {
                return Err(RawError::Corrupt("data length mismatch".into()));
            }
        }
        if let Some(c) = &self.cfa
            && (!cfa_valid(c) || c.pattern.iter().any(|&p| p > 2))
        {
            return Err(RawError::Unsupported(format!("CFA pattern {}", c.name())));
        }
        let a = self.active_area;
        // checked: a crop origin from a maker note can be `u64::MAX`, and `x + width` would wrap
        // back inside the image here and again in `normalized`'s index arithmetic.
        let fits = |x: usize, len: usize, limit: usize| x.checked_add(len).is_some_and(|end| end <= limit);
        if a.width == 0 || a.height == 0 || !fits(a.x, a.width, self.width) || !fits(a.y, a.height, self.height) {
            return Err(RawError::Corrupt("active area outside image".into()));
        }
        Ok(())
    }

    /// White level for sample `s`.
    pub fn white_at(&self, s: usize) -> f32 {
        self.white.get(s).or_else(|| self.white.first()).copied().unwrap_or(65535.0)
    }

    /// Shared by full-resolution and binned development. DNG's scale uses the maximum computed
    /// black independently for each sample plane; vendor formats keep their existing scaling.
    pub(crate) fn normalization_scales(&self) -> Vec<f32> {
        let dng = matches!(self.format, RawFormat::Dng | RawFormat::CfaTiff);
        (0..self.cpp)
            .map(|s| {
                let black =
                    if dng { black_maximum(&self.black, self.active_area.width, self.active_area.height, s, self.cpp) } else { self.black.mean() };
                let range = self.white_at(s) - black;
                if range.is_finite() && range > 0.0 && range.recip().is_finite() { range.recip() } else { 1.0 }
            })
            .collect()
    }

    /// Black-subtract, white-scale and crop to the active area, applying `OpcodeList1` (on raw values) first and
    /// `OpcodeList2` (on normalised values) after. 1.0 = white level.
    pub fn normalized(&self) -> Result<Normalized> {
        self.validate()?;
        let (w, cpp) = (self.width, self.cpp);
        let a = self.active_area;
        // stage 1 (full image) opcodes need a mutable float copy only when present
        let stage1: Option<Vec<f32>> = if self.opcodes.list1.is_empty() {
            None
        } else {
            let mut v: Vec<f32> = (0..self.data.len()).map(|i| self.data.get(i)).collect();
            opcodes::apply_list(&self.opcodes.list1, &mut v, self.width, self.height, cpp, self.cfa.as_ref(), 65535.0);
            Some(v)
        };
        let src = |i: usize| match &stage1 {
            Some(v) => v[i],
            None => self.data.get(i),
        };
        let scale = self.normalization_scales();
        let mut out = vec![0f32; a.width * a.height * cpp];
        let row_len = a.width * cpp;
        // One sample per photosite in 16 bits, no stage 1 and no per-row black: a row's black levels are those of its
        // row of the black pattern (`BlackLevel::at` adds a missing `delta_v` as 0), taken once, and the loop below
        // has no per-sample branch or lookup, so it is vectorised (HB-936).
        let fast = match (&self.data, &stage1, scale.as_slice()) {
            (RawData::U16(d), None, &[sc]) if cpp == 1 && self.black.delta_v.is_empty() => {
                let rows = self.black.repeat_rows.max(1);
                Some((d, sc, (0..rows).map(|ry| (0..a.width).map(|x| self.black.at(x, ry, 0, 1)).collect::<Vec<f32>>()).collect::<Vec<_>>()))
            }
            _ => None,
        };
        use rayon::prelude::*;
        out.par_chunks_mut(row_len).enumerate().for_each(|(y, row)| {
            let base = ((a.y + y) * w + a.x) * cpp;
            if let Some((d, sc, blacks)) = &fast
                && let (Some(src), Some(black)) = (d.get(base..base + row_len), blacks.get(y % blacks.len().max(1)))
            {
                for ((o, &v), &b) in row.iter_mut().zip(src).zip(black) {
                    let n = (f32::from(v) - b) * sc;
                    *o = if n.is_finite() { n } else { 0.0 };
                }
                return;
            }
            for x in 0..a.width {
                for s in 0..cpp {
                    let v = src(base + x * cpp + s);
                    let b = self.black.at(x, y, s, cpp);
                    // a NaN or infinite sample (a float DNG's, or a black level a file got wrong)
                    // reads as black, so the demosaic and every stage after it see numbers
                    let n = (v - b) * scale[s];
                    row[x * cpp + s] = if n.is_finite() { n } else { 0.0 };
                }
            }
        });
        let cfa = self.cfa.as_ref().map(|c| c.shifted(a.x, a.y));
        opcodes::apply_list(&self.opcodes.list2, &mut out, a.width, a.height, cpp, cfa.as_ref(), 1.0);
        Ok(Normalized { width: a.width, height: a.height, cpp, data: out, cfa })
    }

    /// Full "raw → camera RGB" path: normalise, demosaic with `method`, apply `OpcodeList3`, then the default crop.
    /// The result is camera RGB (not white balanced), white level = 1.0, not oriented.
    pub fn develop(&self, method: Method) -> Result<Rgb32f> {
        let n = self.normalized()?;
        let rgb = demosaic(&n, method);
        drop(n);
        Ok(self.finish_demosaiced(rgb))
    }

    /// [`Self::develop`] with white balance `wb` applied to the mosaic before directional demosaicing,
    /// then divided back to camera RGB.
    pub fn develop_balanced(&self, method: Method, wb: [f32; 3]) -> Result<Rgb32f> {
        let mut craft = bridge::to_craft_raw_header(self);
        craft.data = self.data.clone();
        craft_develop::sensor::RawDevelopExt::develop_balanced(&craft, method, wb).map(bridge::from_craft_rgb32f)
    }

    /// [`Self::develop_balanced`] with a per-pixel sensor clip mask for [`highlight::reconstruct_masked`].
    pub fn develop_balanced_masked(&self, method: Method, wb: [f32; 3], clip: f32) -> Result<(Rgb32f, Option<Vec<u8>>)> {
        let mut craft = bridge::to_craft_raw_header(self);
        craft.data = self.data.clone();
        let (rgb, mask) = craft_develop::sensor::RawDevelopExt::develop_balanced_masked(&craft, method, wb, clip)?;
        Ok((bridge::from_craft_rgb32f(rgb), mask))
    }

    /// Like [`Self::develop_balanced_masked`], moving `self.data` temporarily to avoid cloning raw samples.
    pub fn take_develop_balanced_masked(&mut self, method: Method, wb: [f32; 3], clip: f32) -> Result<(Rgb32f, Option<Vec<u8>>)> {
        let mut craft = bridge::to_craft_raw_header(self);
        craft.data = std::mem::replace(&mut self.data, RawData::U16(Vec::new()));
        let res = craft_develop::sensor::RawDevelopExt::develop_balanced_masked(&craft, method, wb, clip);
        self.data = craft.data;
        let (rgb, mask) = res?;
        Ok((bridge::from_craft_rgb32f(rgb), mask))
    }

    /// The last steps of [`Self::develop`] for camera RGB made some other way (a denoiser that demosaics too) from
    /// [`Self::normalized`]'s mosaic: apply `OpcodeList3`, then the default crop.
    pub fn finish_demosaiced(&self, mut rgb: Rgb32f) -> Rgb32f {
        opcodes::apply_list3(&self.opcodes.list3, &mut rgb);
        let c = self.develop_crop(rgb.width, rgb.height);
        let rgb =
            if c.x == 0 && c.y == 0 && c.width == rgb.width && c.height == rgb.height { rgb } else { rgb.into_crop(c.x, c.y, c.width, c.height) };
        self.stretched(rgb)
    }

    /// The cropped camera RGB with its rows stretched for non-square pixels.
    fn stretched(&self, rgb: Rgb32f) -> Rgb32f {
        let h = stretched_height(rgb.height, self.pixel_aspect);
        if h == rgb.height {
            return rgb;
        }
        lightcraft_raster::resample::resize(&rgb, rgb.width, h, lightcraft_raster::resample::Filter::Mitchell)
    }

    /// The part of a `width × height` demosaiced picture (the active area) that [`Self::develop`] keeps: the default
    /// crop, or all of it when there is none.
    pub fn develop_crop(&self, width: usize, height: usize) -> Rect {
        let c = self.crop.clipped(width, height);
        if c.width == 0 || c.height == 0 { Rect::new(0, 0, width, height) } else { c }
    }
}

/// Maximum computed black of one sample plane over the active area (DNG 1.7.1, p. 99).
/// Delta maxima must share the repeat-pattern phase of the base value: independent global
/// maxima can describe a black level that occurs nowhere in the image.
fn black_maximum(black: &BlackLevel, width: usize, height: usize, s: usize, cpp: usize) -> f32 {
    fn phase_maxima(deltas: &[f32], len: usize, period: usize) -> Vec<f32> {
        if deltas.is_empty() {
            return vec![0.0; len.min(period)];
        }
        let mut maxima = vec![f32::NEG_INFINITY; len.min(period)];
        for i in 0..len {
            if let Some(v) = maxima.get_mut(i % period) {
                *v = v.max(deltas.get(i).copied().unwrap_or(0.0));
            }
        }
        maxima
    }
    let (r, c) = (black.repeat_rows.max(1), black.repeat_cols.max(1));
    let dx = phase_maxima(&black.delta_h, width, c);
    let dy = phase_maxima(&black.delta_v, height, r);
    let mut max = f32::NEG_INFINITY;
    for (y, &v) in dy.iter().enumerate() {
        for (x, &h) in dx.iter().enumerate() {
            let idx = y.saturating_mul(c).saturating_add(x).saturating_mul(cpp).saturating_add(s);
            let base = black.values.get(idx).or_else(|| black.values.first()).copied().unwrap_or(0.0);
            max = max.max(base + h + v);
        }
    }
    max
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod checked_arithmetic_tests {
    use super::*;

    #[test]
    fn checked_pixel_count_wrap_inputs_rejected() {
        // 65536 × 65536 = 2^32 wraps to 0 on wasm32 usize; u64 math keeps it exact.
        assert_eq!(checked_pixel_count(65536, 65536), None);
        assert_eq!(checked_pixel_count(65536, 65537), None);
        // u32::MAX × 2 wraps on 32-bit usize.
        assert_eq!(checked_pixel_count(u64::from(u32::MAX), 2), None);
        // inputs wider than a 32-bit usize reach the gate untruncated (2^40 × 2^40 overflows u64).
        assert_eq!(checked_pixel_count(1 << 40, 1 << 40), None);
    }

    #[test]
    fn checked_pixel_count_over_cap_rejected() {
        // MAX_SAMPLES = 2^30; one over is rejected.
        assert_eq!(checked_pixel_count((1 << 30) + 1, 1), None);
        assert_eq!(checked_pixel_count(1, (1 << 30) + 1), None);
    }

    #[test]
    fn checked_pixel_count_at_cap_accepted() {
        assert_eq!(checked_pixel_count(1 << 30, 1), Some(1 << 30));
        assert_eq!(checked_pixel_count(1 << 15, 1 << 15), Some(1 << 30));
    }

    #[test]
    fn checked_pixel_count_small_accepted() {
        assert_eq!(checked_pixel_count(100, 100), Some(10_000));
        assert_eq!(checked_pixel_count(1, 1), Some(1));
        assert_eq!(checked_pixel_count(0, 100), None);
        assert_eq!(checked_pixel_count(100, 0), None);
    }
}
