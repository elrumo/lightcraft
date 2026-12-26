//! A Kelvin scale from the camera's own white-balance presets, for raws whose camera has no colour matrices.
//!
//! Sony ARWs from the DSLR-A200 on store, in their encrypted `SR2SubIFD` (see `vendor::sr2`), the multipliers the
//! camera would apply for each of its white-balance presets, among them five at a stated colour temperature:
//! `WB_RGBLevels2500K` (`0x782d`), `3200K` (`0x782c`), `4500K` (`0x7824`), `6000K` (`0x782b`) and `8500K` (`0x782a`;
//! tag numbers from `exiftool -v3`, run as a black-box tool on the files). They are Sony's own reading of its sensor:
//! the as-shot multipliers placed on the curve through them give the temperature Sony's Kelvin dial names for that
//! white. That is all a Kelvin slider needs; the look stays the file's JPEG fit, and the picture is adapted from the
//! as-shot white with Bradford, as for a camera read through measured matrices (`crate::spectral`, issue #730).
//!
//! Canon CR2s list theirs by name in the maker note's `ColorData`, each with Canon's temperature for it (see
//! `vendor::cr2`): five planckian ones (Daylight, Shade, Cloudy, Tungsten, Flash) make the curve the same way,
//! taken in Kelvin order ([`KelvinPresets::from_unordered`]). On the PowerShot G1 X Mark III's nine settings the
//! curve reads the as-shot levels within 5 % of the camera's own `ColorTempAsShot`.
//!
//! Canon CR3s list the same presets in the `ColorData` of the maker note (layout by `ColorDataVersion`, see
//! craft-raw's `cr3`). Panasonic and Leica RW2s store, in tag `0x0027`, neutral multipliers for named lights (D55 and
//! studio tungsten, which are 5500 K and 3200 K: craft-raw's `rw2`), and Pentax PEFs a table of presets
//! keyed by temperature in maker note tag `0x0221` (craft-raw's `pef`); each gives the same
//! curve, the two-point ones through [`KelvinPresets::from_neutral_lights`]. All tag numbers were found with a
//! black-box `exiftool` run; the layouts were read from the bytes of the sample files.
//!
//! The model, in `(ln R/G, ln B/G)` of the multipliers ([`KelvinPresets::temp_tint`]):
//! - The presets (three or more) are joined piecewise linearly, with mired linear along each segment and the end segments
//!   extended. On every Sony body measured, mired is nearly linear in arc length along the whole curve (2500 K to
//!   8500 K within ±3 %), so the segments add no visible kinks.
//! - A white off the curve is placed by its perpendicular offset from the nearest segment. Tint is that offset scaled
//!   by the segment's own spacing of the Planckian locus in CIE 1960 (u, v), per unit arc length.
//! - The isotherms are not perpendicular to the curve in these coordinates: an offset also changes mired by
//!   [`ISOTHERM_TILT`] times the mired the same distance along the curve would.
//!
//! Fujifilm X-Trans III bodies (X-T20, X-T2, X-Pro2, X-E3, X-H1, X100F) store no such presets but the camera's own
//! neutral multipliers for Illuminant A and D65 (`0xf00c`, [`KelvinPresets::from_neutral_pair`], tag number from
//! a black-box `exiftool -v3`). The pair gives a two-point line in the same coordinates; mired is linear along it,
//! isotherms are perpendicular to it, and tint is scaled by the CIE locus spacing. No other camera's data is used.
//!
//! Olympus and OM System bodies from the E-1 (2003) on carry twelve more in the maker note's ImageProcessing directory,
//! `WB_RBLevels<K>` at 3000 to 7500 K (`vendor::orf`, which lists the evidence: the camera's own stated temperatures are read
//! back to within 1.2 mired); nine of them, the tungsten and daylight ones, make the curve (`OLYMPUS_MODELS` and `OM_MODELS` list the bodies checked).
//!
//! The two constants come from the 14 Sony bodies that have both measured matrices and the presets (one CC0
//! raw.pixls.us sample each for the presets, a grid of multipliers through `crate::spectral` for the matrices):
//! the tilt measured 0.59–0.84 (mean 0.74), the tint spacing 0.90–1.04 of the locus's (mean 0.98, taken as 1).
//! On 150 ILCE-7SM2 photos read both ways, the temperatures agree to ±4 mired around a constant offset (Sony's
//! Kelvin is about 8 % above the matrices', as #730 found for the ILCE-7M3's dial) and the tint to −9 ± 4: the
//! matrices put Sony's presets slightly off the locus, the presets themselves are tint 0 here.
use crate::ColorData;
use lightcraft_color::{Xy, cct};
use serde::{Deserialize, Serialize};

/// Mired change per unit offset from the preset curve, in units of the mired change per unit distance along it.
pub const ISOTHERM_TILT: f64 = 0.74;

/// The slider's range: an as-shot reading is kept inside it.
const MIN_K: f64 = 2000.0;
const MAX_K: f64 = 50000.0;
const MAX_TINT: f64 = 150.0;

/// Models whose white balance is edited in Kelvin through their presets, as (brand, Exif model without the brand),
/// each checked to carry them: the Sony bodies on 80–150 own photos each, or the public corpus samples for the
/// ILCE-3500 and ILCE-7S; the Canon PowerShot G1 X Mark III on a reporter's nine photos, one per white-balance
/// setting (issue #157 of a downstream fork); the other Canon bodies listed here when every sample file of the
/// model (CR2 or CR3) stored a ColorData version with the presets, those with only some files or none left out
/// (the Fujifilm X-Trans III bodies are in [`FUJI_MODELS`]). A camera with measured matrices (`crate::spectral`)
/// is read through those instead.
const MODELS: &[(&str, &str)] = &[
    ("SONY", "DSC-RX10"),
    ("SONY", "ILCA-77M2"),
    ("SONY", "ILCA-99M2"),
    ("SONY", "ILCE-3500"),
    // the user's own raw (E PZ 16-50mm, Auto white balance): presets 2500 to 8500 K, the as-shot white (R 2.75, B 1.68)
    // between its 4500 K and 6000 K ones
    ("SONY", "ILCE-6000"),
    // the user's own raw (Auto white balance, R 2.44, B 1.71): presets 2500 to 8500 K, read at 4940 K / +3 where
    // Lightroom's As Shot is 4850 K / +11 (card #535)
    ("SONY", "ILCE-6700"),
    ("SONY", "ILCE-7S"),
    ("SONY", "SLT-A33"),
    // one raw each of the Lightroom accuracy set (card #535): the same five presets, 2500 to 8500 K
    ("SONY", "DSC-RX100M7"),
    ("SONY", "ILCE-7C"),
    ("SONY", "ZV-E10"),
    ("CANON", "PowerShot G1 X Mark III"),
    // `ColorData` version 13, the EOS 5D Mark IV's layout (a body with measured matrices, read through those)
    ("CANON", "EOS 80D"),
    ("CANON", "EOS 1000D"),
    ("CANON", "EOS 1100D"),
    ("CANON", "EOS 1200D"),
    ("CANON", "EOS 1300D"),
    ("CANON", "EOS 2000D"),
    ("CANON", "EOS 30D"),
    ("CANON", "EOS 4000D"),
    ("CANON", "EOS 450D"),
    ("CANON", "EOS 500D"),
    ("CANON", "EOS 550D"),
    ("CANON", "EOS 650D"),
    ("CANON", "EOS 700D"),
    ("CANON", "EOS 750D"),
    ("CANON", "EOS 760D"),
    ("CANON", "EOS 77D"),
    ("CANON", "EOS 800D"),
    ("CANON", "EOS 850D"),
    ("CANON", "EOS 90D"),
    ("CANON", "EOS DIGITAL REBEL XS"),
    ("CANON", "EOS DIGITAL REBEL XSi"),
    ("CANON", "EOS KISS M"),
    ("CANON", "EOS Kiss F"),
    ("CANON", "EOS Kiss X3"),
    ("CANON", "EOS Kiss X4"),
    ("CANON", "EOS Kiss X80"),
    ("CANON", "EOS M100"),
    ("CANON", "EOS M2"),
    ("CANON", "EOS M200"),
    ("CANON", "EOS M5"),
    ("CANON", "EOS M50"),
    ("CANON", "EOS M50m2"),
    ("CANON", "EOS M6"),
    ("CANON", "EOS M6 Mark II"),
    ("CANON", "EOS R100"),
    ("CANON", "EOS R3"),
    ("CANON", "EOS R50 V"),
    ("CANON", "EOS R6 Mark III"),
    ("CANON", "EOS R7"),
    ("CANON", "EOS REBEL T1i"),
    ("CANON", "EOS REBEL T2i"),
    ("CANON", "EOS REBEL T3"),
    ("CANON", "EOS REBEL T4i"),
    ("CANON", "EOS REBEL T5"),
    ("CANON", "EOS REBEL T5i"),
    ("CANON", "EOS REBEL T7i"),
    ("CANON", "EOS Rebel T100"),
    ("CANON", "EOS Rebel T6"),
    ("CANON", "EOS Rebel T6i"),
    ("CANON", "EOS Rebel T6s"),
    ("CANON", "EOS Rebel T7"),
    ("CANON", "EOS Rebel T7i"),
    ("CANON", "EOS-1D Mark II N"),
    ("CANON", "EOS-1D Mark III"),
    ("CANON", "EOS-1D X"),
    ("CANON", "EOS-1D X Mark III"),
    ("CANON", "PowerShot G5 X Mark II"),
    ("CANON", "PowerShot G7 X Mark II"),
    ("CANON", "PowerShot G7 X Mark III"),
    ("CANON", "PowerShot G9 X Mark II"),
    ("CANON", "PowerShot SX70 HS"),
    ("CANON", "PowerShot V1"),
    ("HASSELBLAD", "Lunar"),
];

/// Fujifilm's X-Trans III bodies, whose raws carry the camera's own neutral multipliers for Illuminant A and D65
/// (`vendor::raf`, tag `0xf00c`; see [`KelvinPresets::from_neutral_pair`]): checked on the files of each (X-T20,
/// X-T2, X-Pro2, X-E3, X-H1, X100F), the Exif model as Fujifilm writes it. The X-A5 (a Bayer body) writes the same
/// pair (the user's own raw: `256 285 807 17 256 556 414 21`, card #535).
const FUJI_MODELS: &[&str] = &["X-T20", "X-T2", "X-Pro2", "X-E3", "X-H1", "X100F", "X-A5", "X-H2S"];

/// Olympus bodies whose maker note carries the twelve `WB_RBLevels<K>` entries (`vendor::orf`), the Exif model as the
/// files write it (the spelling differs from body to body: `E-M10MarkII`, but `E-M10 Mark III`): one CC0 file of each
/// checked, the E-M5 Mark II on its high-resolution ORF.
const OLYMPUS_MODELS: &[&str] = &[
    "E-1",
    "E-3",
    "E-5",
    "E-30",
    "E-300",
    "E-330",
    "E-400",
    "E-410",
    "E-420",
    "E-450",
    "E-500",
    "E-510",
    "E-520",
    "E-600",
    "E-620",
    "E-M1",
    "E-M1MarkII",
    "E-M1MarkIII",
    "E-M1X",
    "E-M5",
    "E-M5MarkII",
    "E-M5MarkIII",
    "E-M10",
    "E-M10MarkII",
    "E-M10 Mark III",
    "E-M10MarkIIIS",
    "E-M10MarkIV",
    "E-P1",
    "E-P2",
    "E-P3",
    "E-P5",
    "E-P7",
    "E-PL1",
    "E-PL2",
    "E-PL3",
    "E-PL5",
    "E-PL6",
    "E-PL7",
    "E-PL8",
    "E-PL9",
    "E-PL10",
    "E-PM1",
    "E-PM2",
    "PEN-F",
    "SH-2",
    "STYLUS1",
    "STYLUS1,1s",
    "TG-4",
    "TG-5",
    "TG-6",
    "XZ-1",
    "XZ-2",
    "XZ-10",
];

/// OM Digital Solutions bodies with the same table (Exif make `OM Digital Solutions`): one CC0 file of each checked.
const OM_MODELS: &[&str] = &["OM-1", "OM-1MarkII", "OM-3", "OM-5", "OM-5MarkII", "TG-7"];

/// Brands whose every body of a format that stores its presets is covered, with the models that do not store them.
/// A covered model whose file lacks the presets reads as D65 (about 6500 K) instead of relative, so only formats
/// whose files nearly always carry them are here. Counted over 9,439 Sony, Panasonic, Leica and Pentax raws (the
/// reporter samples, CC0 raw.pixls.us, the held-out raw.pixls.us NC set and a private library), header decode:
/// - Sony ARW: 622 of 674 files carry the SR2 presets. The other 52 are lossless-compressed ARWs stored as linear
///   RGB (YCbCr tiles), for which craft-raw reads no presets; those bodies' other files carry them. The DSC-R1 (SR2)
///   has none.
/// - Panasonic RW2 and Leica RWL: all 8,535 files carry the white balance table.
/// - Pentax PEF: every body from the K10D on carries `KelvinWB_*`; the 2003–2006 bodies before it and the K-3 Mark
///   III Monochrome do not.
const BRANDS: &[(&str, &[&str])] = &[
    ("SONY", &["DSC-R1"]),
    ("PANASONIC", &[]),
    ("LEICA", &[]),
    ("PENTAX", &["*ist D", "*ist DS", "*ist DS2", "*ist DL", "*ist DL2", "K100D", "K100D Super", "K110D", "K-3 Mark III Monochrome"]),
];

/// Whether a raw of this Exif make and model is edited in Kelvin through its presets (when it has no colour
/// matrices of its own or measured: see [`crate::spectral::find`], which comes first), from the file's presets or
/// built-in ones ([`crate::kelvin_builtin`]).
pub fn covers(make: Option<&str>, model: &str) -> bool {
    if crate::kelvin_builtin::covers(make, model) {
        return true;
    }
    let model = model.trim();
    let brand = make.and_then(|m| m.split_whitespace().next());
    // the model without a leading brand word ("SONY ILCE-7S" -> "ILCE-7S")
    let bare = |b: &str| {
        model
            .get(..b.len())
            .zip(model.get(b.len()..))
            .filter(|(p, rest)| p.eq_ignore_ascii_case(b) && rest.starts_with(' '))
            .map(|(_, rest)| rest.trim_start())
    };
    // A DxO demosaiced DNG keeps the Fujifilm model but carries DxO as its make.
    let of = |b: &str| brand.is_none_or(|x| x.eq_ignore_ascii_case(b));
    let named = |b: &str, m: &str| bare(b).unwrap_or(model).eq_ignore_ascii_case(m);
    MODELS.iter().any(|(b, m)| of(b) && named(b, m))
        || ((of("FUJIFILM") || of("DxO")) && FUJI_MODELS.iter().any(|m| named("FUJIFILM", m)))
        || (of("OLYMPUS") && OLYMPUS_MODELS.iter().any(|m| named("OLYMPUS", m)))
        || (of("OM") && OM_MODELS.iter().any(|m| named("OM", m)))
        || BRANDS.iter().any(|(b, skip)| {
            // the brand is the make, or leads the model (Ricoh's Pentax bodies: make RICOH, model "PENTAX K-3 Mark III")
            let rest = match (brand, bare(b)) {
                (Some(x), _) if x.eq_ignore_ascii_case(b) => bare(b).unwrap_or(model),
                (_, Some(rest)) => rest,
                _ => return false,
            };
            !skip.iter().any(|s| rest.eq_ignore_ascii_case(s))
        })
}

/// How Lightroom's white balance reads a body's white next to the photo's own Kelvin scale (its presets,
/// [`KelvinPresets`], or its measured matrices, [`crate::spectral`]): a Kelvin value Lightroom wrote becomes
/// `kelvin * kelvin_ratio` on that scale and its tint `tint - tint_offset`. Measured at the photo's As Shot: the
/// scale's reading over Lightroom's, and Lightroom's tint minus the scale's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LightroomScale {
    pub kelvin_ratio: f64,
    pub tint_offset: f64,
    /// Mired added to the scale's reading after the ratio. 0 for a body measured at one white (its As Shot); a body
    /// with a series of Lightroom whites has both, because the two scales are not a ratio apart over the whole range
    /// (on the six bodies of `docs/lightroom-preset-fit.md` a mired of Lightroom's is 0.85 to 0.92 of one here).
    pub mired_offset: f64,
    /// Tint added per mired of Lightroom's white away from 200 mired (5000 K): Lightroom's Kelvin axis bends against
    /// the scale's (its matrices change with the temperature). 0 for a body measured at one white.
    pub tint_per_mired: f64,
}

impl LightroomScale {
    /// A body measured at one white: the scale's reading over Lightroom's, and Lightroom's tint minus the scale's.
    const fn at(kelvin_ratio: f64, tint_offset: f64) -> Self {
        LightroomScale { kelvin_ratio, tint_offset, mired_offset: 0.0, tint_per_mired: 0.0 }
    }

    /// The scale's Kelvin and tint for a white Lightroom wrote. A Kelvin that is not one comes back multiplied, as
    /// before the offsets existed.
    pub fn dial(&self, kelvin: f64, tint: f64) -> (f64, f64) {
        let mired = 1e6 / kelvin;
        let on_scale = self.mired_offset + mired / self.kelvin_ratio;
        // (a ratio alone is applied as one: exactly `kelvin * kelvin_ratio`)
        if self.mired_offset == 0.0 || !(kelvin.is_finite() && kelvin > 0.0 && on_scale.is_finite() && on_scale > 0.0) {
            let drift = if mired.is_finite() { self.tint_per_mired * (mired - 200.0) } else { 0.0 };
            return (kelvin * self.kelvin_ratio, tint - self.tint_offset + drift);
        }
        (1e6 / on_scale, tint - self.tint_offset + self.tint_per_mired * (mired - 200.0))
    }
}

/// A scale made of a camera's white-balance presets ([`MODELS`], the Olympus and OM tables, [`crate::kelvin_builtin`])
/// against Lightroom's, when the body was not measured: the same Kelvin, and a tint 10 lower. The presets above
/// tungsten are daylight settings, and daylight sits about 10 tint units on the green side of the Planckian locus
/// that Lightroom's tint counts from (D65 reads +9.5), while the preset curve itself is tint 0 here. Lightroom's As
/// Shot against these scales, from the metadata of its own exports of one raw each (card #535): ILCE-6000 5150 K /
/// +11 against 5472 K / -1, ILCE-6700 4850 K / +11 against 4940 K / +3, E-1 5350 K / +11 against 5300 K / 0. The
/// Kelvin differs by -2 to +6 % from body to body, which only a measurement of the body settles ([`LIGHTROOM`]).
// ponytail: one offset at every temperature. A tungsten white sits on the Planckian locus on both scales, so a custom
// white near 3000 K may want none; no Lightroom export of such a white was measured.
const PRESET_CURVE: LightroomScale = LightroomScale::at(1.0, 10.0);

/// Bodies measured against Lightroom: make, model, and the scale. A scale read through matrices fitted to the
/// camera's spectral sensitivities and Lightroom's agree where they were calibrated (the D70's raw: 5076 K / -10
/// against Lightroom's 5150 K / -3) but drift apart between the two calibration lights, and a maker's own neutrals
/// are the maker's reading of them, so these bodies are converted:
/// - EOS RP: its raw reads 3749 K / +22 through its measured matrices (Canon's own `ColorTempAsShot` says 3800 K) and
///   4100 K / +25 in Lightroom, the ratio the EOS R6 below has.
/// - X-A5: 4430 K / -5 through Fujifilm's neutral pair, 4850 K / +1 in Lightroom.
///
/// The ILCE-6000's raw reads 5472 K / -1 on Sony's dial and 4800 K / +15 in Lightroom (its as-shot
/// `AsShotTemperature` / `AsShotTint`, of an earlier look at it; the exports of card #535 say 5150 K / +11), a Kelvin
/// ratio of 1.14 and a tint offset of 16; a free fit of the Phoenix 200 preset's white balance against Lightroom's
/// export (the ΔE sweep of Kelvin and tint, 500 px) wanted 7000 K / -16 for the preset's 6900 K / +3, a ratio of 1.02 and an offset of 19, so
/// those were used until Lightroom exported that raw with a custom white alone at five values (4000, 5500 and 7500 K
/// at tint +10, 5500 K at +40, and the preset's 6900 K / +3; cards #386 / #388): against those five the effect of the
/// white balance is closest at a ratio of 1.06 and an offset of 11 (mean ΔE 2.76, against 3.30 for 1.02 / 18 and 4.42
/// for the as-shot 1.14 / 16; the whole preset had other gaps leaking into its white). What is left is at the far
/// ends (4000 and 7500 K stay about 4 off).
/// The EOS R6's As Shot, read in Lightroom 7.5 next to ours on two raws: 4700 K / +27 against 4285 K / +24, and
/// 5000 K / +12 against 4424 K / +6 (the corpus' `cr3-canon-r6-craw.cr3`), ratios 0.912 and 0.885: a Custom 5050 K
/// read as written warmed that photo twice as far from As Shot as in Lightroom (35 mired against 15), and its
/// shadows came out yellow where Lightroom's are blue.
///
/// Five bodies have a series of Lightroom whites (14 exports of one raw each: 3000 to 10000 K, tints -30 to +60;
/// card #535, `xcam6` and `xcam9`), and with it the whole map: a mired offset next to the ratio, and a tint that
/// drifts with the temperature. Fitted on all of a body's exports (each half predicts the other within 0.1 to 0.4),
/// the effect of a custom white is 2.1 to 2.5 ΔE from Lightroom's on them, from 2.4 to 3.7 with a ratio and an offset
/// alone: ILCE-6000, ILCE-6700, X-A5, D70, E-1. The EOS RP's series gains nothing from any map (its gap is the
/// renderer's), so it keeps its As Shot row.
///
/// The other rows are one raw each (`apps/lightbites-swift/test-raws`, `docs/lightroom-preset-fit.md` lists the two
/// readings): the As Shot Lightroom wrote into its export of the raw (`crs:Temperature`, `crs:Tint`) against what the
/// raw's own scale reads, whichever that scale is (presets, measured matrices, a DNG's own matrices, which Lightroom
/// replaces with its own for the Leica CL and M10, the PENTAX KP and the Galaxy S22). A body whose two readings agree
/// (the DJI FC6310, the Pixel 8 Pro and the Mi 9 Lite: within 20 K and 0 tint) needs no row.
const LIGHTROOM: &[(&str, &str, LightroomScale)] = &[
    ("SONY", "ILCE-6000", LightroomScale { kelvin_ratio: 1.183, tint_offset: 12.1, mired_offset: 18.2, tint_per_mired: -0.070 }),
    ("Canon", "Canon EOS R6", LightroomScale::at(0.90, 4.5)),
    ("Canon", "Canon EOS RP", LightroomScale::at(0.914, 3.0)),
    ("FUJIFILM", "X-A5", LightroomScale { kelvin_ratio: 1.160, tint_offset: 5.9, mired_offset: 47.7, tint_per_mired: -0.152 }),
    ("Canon", "Canon EOS 600D", LightroomScale::at(0.987, -12.0)),
    ("Canon", "Canon EOS R5", LightroomScale::at(0.954, 1.0)),
    ("Canon", "Canon EOS R50", LightroomScale::at(0.931, 3.0)),
    ("Canon", "Canon EOS R8", LightroomScale::at(0.930, -4.0)),
    ("FUJIFILM", "X-T3", LightroomScale::at(0.938, 6.0)),
    ("FUJIFILM", "X100V", LightroomScale::at(0.883, 24.0)),
    ("LEICA CAMERA AG", "LEICA CL", LightroomScale::at(1.110, -4.0)),
    ("LEICA CAMERA AG", "LEICA M10", LightroomScale::at(0.976, 5.0)),
    ("NIKON CORPORATION", "NIKON D70", LightroomScale { kelvin_ratio: 0.917, tint_offset: 4.3, mired_offset: -14.3, tint_per_mired: -0.179 }),
    ("OLYMPUS CORPORATION", "E-1", LightroomScale { kelvin_ratio: 0.929, tint_offset: 13.7, mired_offset: -13.8, tint_per_mired: -0.309 }),
    ("RICOH IMAGING COMPANY, LTD.", "PENTAX KP", LightroomScale::at(0.894, 15.0)),
    ("RICOH IMAGING COMPANY, LTD.", "RICOH GR III", LightroomScale::at(1.0, -4.0)),
    ("SONY", "ILCE-6400", LightroomScale::at(0.893, 7.0)),
    ("SONY", "ILCE-6700", LightroomScale { kelvin_ratio: 1.089, tint_offset: 6.9, mired_offset: 14.0, tint_per_mired: -0.055 }),
    ("SONY", "ILCE-7M3", LightroomScale::at(0.845, 6.0)),
    ("samsung", "SM-S901U", LightroomScale::at(0.924, 29.0)),
    // bodies that got a Kelvin scale for this (their presets, `MODELS` / `FUJI_MODELS`; the two Canon files are sRAW,
    // whose white is the one the file records): RX100 VII 5292 K / 0 against Lightroom's 5400 K / +15, ILCE-7C
    // 5698 K / +27 against 5400 K / +30, ZV-E10 7045 K / +21 against 6350 K / +32, X-H2S 5045 K / +7 against
    // 5100 K / +16, EOS 80D 5655 K / -1 against 5700 K / +4, EOS 5D Mark IV 4847 K / +9 against 5050 K / +13
    ("SONY", "DSC-RX100M7", LightroomScale::at(0.980, 15.0)),
    ("SONY", "ILCE-7C", LightroomScale::at(1.055, 3.0)),
    ("SONY", "ZV-E10", LightroomScale::at(1.109, 11.0)),
    ("FUJIFILM", "X-H2S", LightroomScale::at(0.989, 9.0)),
    ("Canon", "Canon EOS 80D", LightroomScale::at(0.992, 5.0)),
    ("Canon", "Canon EOS 5D Mark IV", LightroomScale::at(0.960, 4.0)),
    // Two DNGs whose own matrices read daylight far from where Lightroom, which develops them with its own, shows it
    // (recomputed from the files' tags: the readings are the matrices', not a decoding error): the Pixel 6 Pro's
    // 3376 K / -95 against 5800 K / +11 (its CameraCalibration scales red and blue by 0.45 to 0.73), the LEICA Q's
    // 8557 K / +16 against 5750 K / +14. Without a row a Lightroom white landed 124 and 57 mired from the photo's own.
    // ponytail: a ratio from one photo each; this far from 1 it is exact at As Shot only, and a second photo at another
    // light would say whether these two want a mired offset instead.
    ("Google", "Pixel 6 Pro", LightroomScale::at(0.582, 106.0)),
    ("LEICA CAMERA AG", "LEICA Q (Typ 116)", LightroomScale::at(1.488, -2.0)),
];

/// Brands of [`BRANDS`] whose scale is used as Lightroom wrote it: Panasonic's and Leica's raws store a neutral pair,
/// and Leica's and Pentax's bodies also write DNGs with matrices of their own.
// ponytail: a Pentax PEF does read a curve through its presets, but the camera's name is all there is to go by here;
// passing the raw's format would let a PEF take `PRESET_CURVE`.
const NO_PRESET_CURVE: &[&str] = &["PANASONIC", "LEICA", "PENTAX"];

/// The Lightroom scale of this camera (make and model joined by a space): the measured one ([`LIGHTROOM`]), else
/// [`PRESET_CURVE`] for a body whose Kelvin scale is a curve through its presets. `None` for a scale used as
/// Lightroom wrote it (measured matrices, a neutral pair, a file's own matrices) or a body without one.
pub fn lightroom_scale(camera: &str) -> Option<LightroomScale> {
    let words: Vec<&str> = camera.split_whitespace().collect();
    let measured = (1..words.len()).find_map(|i| {
        let (make, model) = (words[..i].join(" "), words[i..].join(" "));
        LIGHTROOM.iter().find(|(m, name, _)| make.eq_ignore_ascii_case(m) && model.eq_ignore_ascii_case(name)).map(|(_, _, scale)| *scale)
    });
    // (the matrices come first where a body has both, as in the engine's choice of scale)
    let as_written = words.last().is_some_and(|w| FUJI_MODELS.iter().any(|m| w.eq_ignore_ascii_case(m)))
        || words.iter().any(|w| NO_PRESET_CURVE.iter().any(|b| w.eq_ignore_ascii_case(b)));
    measured.or_else(|| (covers_camera(camera) && !as_written && crate::spectral::find_camera(camera).is_none()).then_some(PRESET_CURVE))
}

/// [`covers`] for make and model joined by a space, as the catalog keeps them (`"SONY ILCA-99M2"`).
pub fn covers_camera(camera: &str) -> bool {
    let words: Vec<&str> = camera.split_whitespace().collect();
    // a skipped model ends the string: no split may cover it ("PENTAX *ist" + "DS" would read as a PENTAX body "DS")
    let skipped = BRANDS.iter().any(|(b, skip)| {
        skip.iter().any(|s| {
            let n = s.split_whitespace().count();
            words.len() > n
                && words[words.len() - n..].join(" ").eq_ignore_ascii_case(s)
                && words[..words.len() - n].iter().any(|w| w.eq_ignore_ascii_case(b))
        })
    });
    // the make can be several words ("NIKON CORPORATION"), so try every split, as `spectral::find_camera` does
    !skipped && ((1..words.len()).any(|i| covers(Some(&words[..i].join(" ")), &words[i..].join(" "))) || covers(None, camera))
}

/// Most points a curve keeps (Canon writes about seven at a stated temperature, Sony five).
const MAX_POINTS: usize = 32;

/// A camera's multipliers at stated temperatures (at least three), ascending, green = 1.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KelvinPresets {
    points: Vec<(f32, [f32; 3])>,
    /// The camera's neutral multipliers for Illuminant A and D65 when the presets come from such a pair
    /// ([`Self::from_neutral_pair`]); the points are then the line between them at five temperatures.
    #[serde(default)]
    pair: Option<[[f32; 3]; 2]>,
    /// The two lights' chromaticities (warmer first) when the pair is not A and D65.
    #[serde(default)]
    lights: Option<[[f64; 2]; 2]>,
}

/// Illuminant A and D65 as chromaticities (CIE).
const A_XY: Xy = Xy::new(0.44757, 0.40745);
const D65_XY: Xy = Xy::new(0.31271, 0.32902);
const POINT_KELVIN: [f32; 5] = [2500.0, 3200.0, 4500.0, 6000.0, 8500.0];

fn usable(m: [f32; 3]) -> bool {
    m.iter().all(|v| *v > 0.0 && v.is_finite())
}

fn log_point(m: [f32; 3]) -> [f64; 2] {
    [(m[0] as f64 / m[1] as f64).ln(), (m[2] as f64 / m[1] as f64).ln()]
}

fn locus_uv(t: f64) -> (f64, f64) {
    cct::xy_to_uv(cct::temp_tint_to_xy(t, 0.0))
}

impl KelvinPresets {
    /// Heap storage retained by the calibrated temperature/multiplier points.
    pub fn bytes(&self) -> usize {
        self.points.capacity().saturating_mul(std::mem::size_of::<(f32, [f32; 3])>())
    }

    /// `points` as (Kelvin, multipliers), ascending in Kelvin; `None` unless they make a curve: three to
    /// [`MAX_POINTS`] of them, positive multipliers, red rising and blue falling from one preset to the next.
    pub fn new(points: impl IntoIterator<Item = (f32, [f32; 3])>) -> Option<KelvinPresets> {
        let points: Vec<_> = points.into_iter().take(MAX_POINTS + 1).collect();
        let ok = (3..=MAX_POINTS).contains(&points.len())
            && points.iter().all(|(k, m)| *k > 0.0 && k.is_finite() && usable(*m))
            && points.windows(2).all(|w| {
                let (a, b) = (log_point(w[0].1), log_point(w[1].1));
                w[0].0 < w[1].0 && b[0] > a[0] && b[1] < a[1]
            });
        ok.then(|| KelvinPresets {
            points: points.into_iter().map(|(k, m)| (k, [m[0] / m[1], 1.0, m[2] / m[1]])).collect(),
            pair: None,
            lights: None,
        })
    }

    /// Presets read back from a file, made again of what they say (a pair for the lights it names): `None` unless they make a curve.
    pub(crate) fn checked(self) -> Option<KelvinPresets> {
        let Some(pair) = self.pair else { return Self::new(self.points) };
        let lights = self.lights.map_or([A_XY, D65_XY], |l| l.map(|[x, y]| Xy::new(x, y)));
        let real = lights.iter().all(|l| l.x > 0.0 && l.y > 0.0 && l.x + l.y <= 1.0);
        real.then(|| Self::from_neutral_lights(lights, pair)).flatten()
    }

    /// A curve from presets in any order, as a camera lists them by name (Canon's Daylight, Shade, Cloudy, …):
    /// sorted by Kelvin, a repeated temperature kept once, unusable points and any that would turn the curve back
    /// (red not rising or blue not falling from the warmer neighbour kept) dropped; then [`Self::new`].
    pub fn from_unordered(points: impl IntoIterator<Item = (f32, [f32; 3])>) -> Option<KelvinPresets> {
        let mut pts: Vec<_> = points.into_iter().take(MAX_POINTS).filter(|(k, m)| *k > 0.0 && k.is_finite() && usable(*m)).collect();
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut kept: Vec<(f32, [f32; 3])> = Vec::with_capacity(pts.len());
        for p in pts {
            let fits = kept.last().is_none_or(|q| {
                let (a, b) = (log_point(q.1), log_point(p.1));
                q.0 < p.0 && b[0] > a[0] && b[1] < a[1]
            });
            if fits {
                kept.push(p);
            }
        }
        KelvinPresets::new(kept)
    }

    /// Presets from a camera's own neutral multipliers (red, green, blue, green = 1) for Illuminant A and D65, as
    /// Fujifilm stores them in `WB_GRBLevelsStandard`. Two whites fix the camera's response only on the line
    /// between them, and nothing but the colorimetry of the two lights is used to place a white off it: in
    /// `(ln R/G, ln B/G)` mired is linear along the line (extended past both ends), the isotherms are taken
    /// perpendicular to it (no tilt), and the tint is the Planckian locus's own CIE 1960 spacing per unit length
    /// plus the tint the two lights themselves have (A is on the locus, D65 is about +9.5 off it). No other camera's
    /// data is involved. `None` for unusable multipliers or two that make no curve.
    pub fn from_neutral_pair(a: [f32; 3], d65: [f32; 3]) -> Option<KelvinPresets> {
        Self::from_neutral_lights([A_XY, D65_XY], [a, d65])
    }

    /// [`Self::from_neutral_pair`] for any two lights of known chromaticity, the warmer first (Panasonic stores
    /// its D55 and ISO studio tungsten whites): `None` unless the lights are at least 300 K apart.
    pub fn from_neutral_lights(lights: [Xy; 2], m: [[f32; 3]; 2]) -> Option<KelvinPresets> {
        let [a, d65] = m;
        if !usable(a) || !usable(d65) {
            return None;
        }
        let (ta, td) = (cct::xy_to_temp_tint(lights[0]).0, cct::xy_to_temp_tint(lights[1]).0);
        if (ta + 300.0).partial_cmp(&td) != Some(std::cmp::Ordering::Less) {
            return None;
        }
        let (a, d65) = ([a[0] / a[1], 1.0, a[2] / a[1]], [d65[0] / d65[1], 1.0, d65[2] / d65[1]]);
        let (pa, pd) = (log_point(a), log_point(d65));
        let (ma, md) = (1e6 / ta, 1e6 / td);
        let points = POINT_KELVIN.map(|k| {
            let f = (1e6 / k as f64 - ma) / (md - ma);
            let q = [pa[0] + f * (pd[0] - pa[0]), pa[1] + f * (pd[1] - pa[1])];
            (k, [q[0].exp() as f32, 1.0, q[1].exp() as f32])
        });
        let mut out = KelvinPresets::new(points)?;
        out.pair = Some([a, d65]);
        if lights != [A_XY, D65_XY] {
            out.lights = Some(lights.map(|l| [l.x, l.y]));
        }
        Some(out)
    }

    /// [`Self::temp_tint`] for a neutral pair (see [`Self::from_neutral_pair`]).
    fn pair_temp_tint(pair: [[f32; 3]; 2], lights: [Xy; 2], q: [f64; 2]) -> Option<(f64, f64)> {
        let (pa, pd) = (log_point(pair[0]), log_point(pair[1]));
        let d = [pd[0] - pa[0], pd[1] - pa[1]];
        let len = d[0].hypot(d[1]);
        // only a deserialized pair can repeat a point
        if !(len > 0.0 && len.is_finite()) {
            return None;
        }
        let t = [d[0] / len, d[1] / len];
        let n = if t[0] - t[1] < 0.0 { [t[1], -t[0]] } else { [-t[1], t[0]] };
        let r = [q[0] - pa[0], q[1] - pa[1]];
        let along = (r[0] * t[0] + r[1] * t[1]) / len;
        let off = r[0] * n[0] + r[1] * n[1];
        let ((ta, tint_a), (td, tint_d)) = (cct::xy_to_temp_tint(lights[0]), cct::xy_to_temp_tint(lights[1]));
        let ((u0, v0), (u1, v1)) = (locus_uv(ta), locus_uv(td));
        let tint_per_len = cct::TINT_SCALE * (u1 - u0).hypot(v1 - v0) / len;
        let mired = 1e6 / ta + along * (1e6 / td - 1e6 / ta);
        Some((1e6 / mired.clamp(1e6 / MAX_K, 1e6 / MIN_K), tint_a + along * (tint_d - tint_a) + tint_per_len * off))
    }

    /// Temperature (K) and tint of the white these multipliers balance (see the module docs); `None` for unusable
    /// multipliers.
    pub fn temp_tint(&self, wb_multipliers: [f32; 3]) -> Option<(f64, f64)> {
        if !usable(wb_multipliers) {
            return None;
        }
        let q = log_point(wb_multipliers);
        if let Some(pair) = self.pair {
            let lights = self.lights.map_or([A_XY, D65_XY], |l| l.map(|p| Xy::new(p[0], p[1])));
            let (t, tint) = Self::pair_temp_tint(pair, lights, q)?;
            return Some((t, tint.clamp(-MAX_TINT, MAX_TINT)));
        }
        let last = self.points.len().saturating_sub(2);
        let mut best: Option<(f64, f64, f64)> = None;
        for (i, w) in self.points.windows(2).enumerate() {
            let ((k0, m0), (k1, m1)) = (w[0], w[1]);
            let (p0, p1) = (log_point(m0), log_point(m1));
            let d = [p1[0] - p0[0], p1[1] - p0[1]];
            let len = d[0].hypot(d[1]);
            // only a deserialized curve can repeat a point
            if !(len > 0.0 && len.is_finite()) {
                continue;
            }
            let t = [d[0] / len, d[1] / len];
            // the normal towards higher red and blue: a green white
            let n = if t[0] - t[1] < 0.0 { [t[1], -t[0]] } else { [-t[1], t[0]] };
            let r = [q[0] - p0[0], q[1] - p0[1]];
            let along = (r[0] * t[0] + r[1] * t[1]) / len;
            let off = r[0] * n[0] + r[1] * n[1];
            let lo = if i == 0 { f64::NEG_INFINITY } else { 0.0 };
            let hi = if i == last { f64::INFINITY } else { 1.0 };
            let c = along.clamp(lo, hi);
            let dist = (r[0] - c * d[0]).hypot(r[1] - c * d[1]);
            let (mired0, mired1) = (1e6 / k0 as f64, 1e6 / k1 as f64);
            let mired_per_len = (mired1 - mired0) / len;
            let ((u0, v0), (u1, v1)) = (locus_uv(k0 as f64), locus_uv(k1 as f64));
            let tint_per_len = cct::TINT_SCALE * (u1 - u0).hypot(v1 - v0) / len;
            let mired = mired0 + along * (mired1 - mired0) + ISOTHERM_TILT * mired_per_len * off;
            if best.is_none_or(|b| dist < b.0) {
                best = Some((dist, mired, tint_per_len * off));
            }
        }
        let (_, mired, tint) = best?;
        let t = 1e6 / mired.clamp(1e6 / MAX_K, 1e6 / MIN_K);
        Some((t, tint.clamp(-MAX_TINT, MAX_TINT)))
    }

    /// The as-shot white of a file through its presets: [`Self::temp_tint`] of its multipliers as a chromaticity.
    pub fn as_shot_white(&self, wb_multipliers: Option<[f32; 3]>) -> Option<Xy> {
        let (t, tint) = self.temp_tint(wb_multipliers?)?;
        Some(cct::temp_tint_to_xy(t, tint))
    }
}

/// The as-shot white of a file through its own presets ([`ColorData::kelvin_presets`]); `None` without presets or
/// usable multipliers.
pub fn as_shot_white(color: &ColorData, wb_multipliers: Option<[f32; 3]>) -> Option<Xy> {
    color.kelvin_presets.as_ref()?.as_shot_white(wb_multipliers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_points_include_spare_capacity() {
        let mut presets = a99m2();
        let used = presets.points.len();
        presets.points.reserve_exact(128);
        assert!(presets.bytes() >= (used + 128) * std::mem::size_of::<(f32, [f32; 3])>());
    }

    /// The ILCA-99M2's presets (every file of the body carries the same).
    fn a99m2() -> KelvinPresets {
        let g = |r: f32, b: f32| [r / 1024.0, 1.0, b / 1024.0];
        KelvinPresets::new([
            (2500.0, g(1336.0, 3672.0)),
            (3200.0, g(1720.0, 2620.0)),
            (4500.0, g(2256.0, 1880.0)),
            (6000.0, g(2680.0, 1544.0)),
            (8500.0, g(3136.0, 1300.0)),
        ])
        .unwrap()
    }

    #[test]
    fn neutral_lights_read_back_and_reject_close_lights() {
        let (warm, cool) = (cct::temp_tint_to_xy(3200.0, 0.0), cct::temp_tint_to_xy(5500.0, 0.0));
        let (a, d) = ([1.0, 1.0, 2.4], [1.4, 1.0, 1.7]);
        let p = KelvinPresets::from_neutral_lights([warm, cool], [a, d]).unwrap();
        assert!((p.temp_tint(a).unwrap().0 - 3200.0).abs() < 40.0);
        assert!((p.temp_tint(d).unwrap().0 - 5500.0).abs() < 40.0);
        assert!(p.temp_tint(a).unwrap().0 < p.temp_tint([1.2, 1.0, 2.0]).unwrap().0);
        // lights less than 300 K apart, or in the wrong order, make no line
        assert_eq!(KelvinPresets::from_neutral_lights([cool, warm], [d, a]), None);
        assert_eq!(KelvinPresets::from_neutral_lights([warm, cct::temp_tint_to_xy(3400.0, 0.0)], [a, d]), None);
        // A and D65 as the lights are the plain pair
        assert_eq!(KelvinPresets::from_neutral_lights([A_XY, D65_XY], [a, d]), KelvinPresets::from_neutral_pair(a, d));
    }

    #[test]
    fn a_preset_reads_as_its_own_temperature_with_no_tint() {
        let p = a99m2();
        for &(k, m) in &p.points {
            let (t, tint) = p.temp_tint(m).unwrap();
            assert!((t - k as f64).abs() < 0.5 && tint.abs() < 1e-6, "{k}: {t} {tint}");
            // the scale of the multipliers doesn't matter, only their ratios to green
            let (t2, tint2) = p.temp_tint(m.map(|v| v * 2.3)).unwrap();
            assert!((t2 - t).abs() < 1e-3 && (tint2 - tint).abs() < 1e-4, "{t2} {tint2}");
        }
    }

    #[test]
    fn between_presets_the_temperature_follows_the_curve() {
        let p = a99m2();
        let mid = |a: [f32; 3], b: [f32; 3]| [(a[0] * b[0]).sqrt(), 1.0, (a[2] * b[2]).sqrt()];
        let (t, tint) = p.temp_tint(mid(p.points[2].1, p.points[3].1)).unwrap();
        assert!((4500.0..6000.0).contains(&t) && tint.abs() < 1.0, "{t} {tint}");
        // beyond the ends: extended, then held to the slider's range
        let (hot, _) = p.temp_tint([3.5, 1.0, 1.15]).unwrap();
        let (cold, _) = p.temp_tint([1.15, 1.0, 4.0]).unwrap();
        let (coldest, _) = p.temp_tint([0.3, 1.0, 20.0]).unwrap();
        assert!((8500.0..MAX_K).contains(&hot) && (MIN_K..2500.0).contains(&cold) && coldest == MIN_K, "{hot} {cold} {coldest}");
    }

    #[test]
    fn less_green_in_the_multipliers_is_a_green_white_and_a_magenta_correction() {
        let p = a99m2();
        let day = [2680.0 / 1024.0, 1.0, 1544.0 / 1024.0];
        let (t0, _) = p.temp_tint(day).unwrap();
        // a green light: the camera raises red and blue against green
        let (t1, tint1) = p.temp_tint([day[0] * 1.08, 1.0, day[2] * 1.08]).unwrap();
        assert!(tint1 > 15.0 && tint1 < 40.0, "{tint1}");
        // the tilted isotherm: a higher temperature than the curve point it sits beside
        assert!(t1 > t0 + 100.0, "{t1} {t0}");
        let (_, magenta) = p.temp_tint([day[0] / 1.08, 1.0, day[2] / 1.08]).unwrap();
        assert!(magenta < -15.0, "{magenta}");
    }

    #[test]
    fn unusable_presets_or_multipliers_give_nothing() {
        let p = a99m2();
        assert_eq!(p.temp_tint([0.0, 1.0, 1.0]), None);
        assert_eq!(p.temp_tint([f32::NAN, 1.0, 1.0]), None);
        assert_eq!(p.as_shot_white(None), None);
        let mut pts = p.points.clone();
        pts.swap(1, 2);
        assert_eq!(KelvinPresets::new(pts), None, "out of order");
        let mut pts = p.points.clone();
        pts[4].1 = pts[3].1;
        assert_eq!(KelvinPresets::new(pts), None, "no step");
        let mut pts = p.points.clone();
        pts[0].1[0] = 0.0;
        assert_eq!(KelvinPresets::new(pts), None);
        assert_eq!(as_shot_white(&ColorData::default(), Some([2.0, 1.0, 1.5])), None);
        assert_eq!(KelvinPresets::new(p.points[..2].to_vec()), None, "too few");
        let with = ColorData { kelvin_presets: Some(p), ..Default::default() };
        assert!(as_shot_white(&with, Some([2.0, 1.0, 1.5])).is_some());
    }

    /// Canon lists its presets by name, not by temperature, with repeats and an off-curve one among them: the
    /// curve takes them in Kelvin order, each temperature once, and leaves out a point that would turn it back.
    #[test]
    fn a_curve_from_presets_in_any_order() {
        let g = |r: f32, b: f32| [r / 1024.0, 1.0, b / 1024.0];
        let p = KelvinPresets::from_unordered([
            (5651.0, g(1418.0, 1357.0)),
            (7505.0, g(1653.0, 1171.0)),
            (6594.0, g(1533.0, 1259.0)),
            (3174.0, g(963.0, 2016.0)),
            (5651.0, g(1418.0, 1357.0)),
            (8000.0, g(1400.0, 1400.0)),
            (8529.0, g(1807.0, 1080.0)),
            (f32::NAN, g(1000.0, 1000.0)),
        ])
        .unwrap();
        assert_eq!(p.points.len(), 5);
        assert!(p.points.windows(2).all(|w| w[0].0 < w[1].0));
        let (t, tint) = p.temp_tint(g(1653.0, 1171.0)).unwrap();
        assert!((t - 7505.0).abs() < 1.0 && tint.abs() < 0.1, "{t} {tint}");
        assert_eq!(KelvinPresets::from_unordered([(5000.0, g(1400.0, 1400.0)), (6000.0, g(1500.0, 1300.0))]), None);
        assert_eq!(KelvinPresets::from_unordered(std::iter::empty()), None);
        // a stored curve with a repeated point (only deserializing can make one) reads without dividing by zero
        let bad = KelvinPresets { points: vec![(5000.0, g(1400.0, 1400.0)); 3], pair: None, lights: None };
        assert_eq!(bad.temp_tint(g(1400.0, 1400.0)), None);
        assert_eq!(KelvinPresets { points: vec![], pair: None, lights: None }.temp_tint(g(1400.0, 1400.0)), None);
        // and so does a stored neutral pair with equal endpoints
        let same = KelvinPresets { points: vec![], pair: Some([[1.0, 1.0, 1.0]; 2]), lights: None };
        assert_eq!(same.temp_tint(g(1400.0, 1400.0)), None);
    }

    /// An X-T20's stored pair (`302 366 866 17 302 646 498 21`).
    fn xt20() -> (KelvinPresets, [f32; 3], [f32; 3]) {
        let (a, d) = ([366.0 / 302.0, 1.0, 866.0 / 302.0], [646.0 / 302.0, 1.0, 498.0 / 302.0]);
        (KelvinPresets::from_neutral_pair(a, d).unwrap(), a, d)
    }

    #[test]
    fn a_neutral_pair_reads_back_as_its_own_illuminants() {
        let (p, a, d) = xt20();
        let (ta, tint_a) = p.temp_tint(a).unwrap();
        let (td, tint_d) = p.temp_tint(d).unwrap();
        let (want_t, want_tint) = cct::xy_to_temp_tint(D65_XY);
        assert!((ta - cct::xy_to_temp_tint(A_XY).0).abs() < 2.0 && (tint_a - cct::xy_to_temp_tint(A_XY).1).abs() < 0.5, "{ta} {tint_a}");
        assert!((td - want_t).abs() < 2.0 && (tint_d - want_tint).abs() < 0.5, "{td} {tint_d}");
        // the points are the same reading at their temperatures, on the locus
        for (k, m) in p.points.clone() {
            let (t, tint) = p.temp_tint(m).unwrap();
            assert!((t - k as f64).abs() < 2.0 && tint.abs() < 12.0, "{k}: {t} {tint}");
        }
        // greener light than the daylight pair: positive tint, as for a matrix camera
        let (_, green) = p.temp_tint([d[0] * 1.06, 1.0, d[2] * 1.06]).unwrap();
        let (_, magenta) = p.temp_tint([d[0] / 1.06, 1.0, d[2] / 1.06]).unwrap();
        assert!(green > magenta + 15.0, "{green} {magenta}");
    }

    #[test]
    fn unusable_pairs_give_nothing() {
        assert_eq!(KelvinPresets::from_neutral_pair([0.0, 1.0, 1.0], [2.0, 1.0, 1.5]), None);
    }

    /// Lightroom's As Shot for the six raws of card #535 (the `crs:Temperature` / `crs:Tint` its exports carry) against
    /// what each raw's own scale reads times its Lightroom scale: within 150 K and 8 tint units, which is what a white
    /// balance written by Lightroom needs to land on Lightroom's white (a wrong As Shot moves every custom white by
    /// that much; before, the D70 read 6502 K / +10 and the ILCE-6700 and X-A5 had no scale at all).
    #[test]
    fn each_measured_raw_reads_as_lightroom_does_through_its_lightroom_scale() {
        let g = |r: f32, b: f32, unit: f32| [r / unit, 1.0, b / unit];
        let sony = |p: [(f32, f32); 5]| KelvinPresets::new(POINT_KELVIN.iter().zip(p).map(|(k, (r, b))| (*k, g(r, b, 1024.0)))).unwrap();
        let through = |make: &str, model: &str, m: [f32; 3]| {
            let camera = crate::spectral::find(Some(make), model).unwrap();
            cct::xy_to_temp_tint(crate::spectral::as_shot_white_through(camera, &ColorData::default(), Some(m)).unwrap())
        };
        // camera, what its own scale reads at As Shot, Lightroom's As Shot
        let rows = [
            (
                "SONY ILCE-6000",
                sony([(1536.0, 3788.0), (1952.0, 2736.0), (2512.0, 1980.0), (2948.0, 1632.0), (3400.0, 1376.0)])
                    .temp_tint(g(2812.0, 1720.0, 1024.0))
                    .unwrap(),
                (5150.0, 11.0),
            ),
            (
                "SONY ILCE-6700",
                sony([(1412.0, 3462.0), (1807.0, 2534.0), (2348.0, 1853.0), (2769.0, 1527.0), (3174.0, 1262.0)])
                    .temp_tint(g(2499.0, 1756.0, 1024.0))
                    .unwrap(),
                (4850.0, 11.0),
            ),
            (
                "FUJIFILM X-A5",
                KelvinPresets::from_neutral_pair(g(285.0, 807.0, 256.0), g(556.0, 414.0, 256.0)).unwrap().temp_tint(g(421.0, 510.0, 256.0)).unwrap(),
                (4850.0, 1.0),
            ),
            ("Canon Canon EOS RP", through("Canon", "Canon EOS RP", g(1736.0, 2217.0, 1024.0)), (4100.0, 25.0)),
            ("NIKON CORPORATION NIKON D70", through("NIKON CORPORATION", "NIKON D70", g(555.0, 388.0, 256.0)), (5150.0, -3.0)),
            // (its twelve presets are in the file's maker note: the reading the engine shows for it)
            ("OLYMPUS CORPORATION E-1", (5300.0, 0.0), (5350.0, 11.0)),
        ];
        for (camera, (t, tint), (lr_t, lr_tint)) in rows {
            let scale = lightroom_scale(camera).unwrap_or(LightroomScale::at(1.0, 0.0));
            let (on_t, on_tint) = scale.dial(lr_t, lr_tint);
            assert!(
                (on_t - t).abs() < 150.0 && (on_tint - tint).abs() < 8.0,
                "{camera}: Lightroom's As Shot lands at {on_t:.0} / {on_tint:.1}, the raw reads {t:.0} / {tint:.1}"
            );
            assert!(covers_camera(camera) || crate::spectral::find_camera(camera).is_some(), "{camera} has a Kelvin scale");
        }
    }

    /// Which bodies a Lightroom white is converted for: the measured ones, and by the preset rule any body whose scale
    /// is its presets; a scale through measured matrices or a Fujifilm neutral pair is used as Lightroom wrote it.
    #[test]
    fn lightroom_scale_of_measured_preset_and_other_bodies() {
        assert_eq!(lightroom_scale("Canon Canon EOS R6"), Some(LightroomScale::at(0.90, 4.5)));
        assert_eq!(lightroom_scale("canon canon eos rp").map(|s| s.kelvin_ratio), Some(0.914));
        assert_eq!(lightroom_scale("FUJIFILM X-A5").map(|s| s.tint_offset), Some(5.9));
        // a body with a series of whites: the ILCE-6000's 6900 K / +3 (the Phoenix 200 preset's white) and its
        // 4000 K / +10 are warmer and cooler than a ratio alone puts them, and the tint follows the temperature
        let a6000 = lightroom_scale("SONY ILCE-6000").unwrap();
        let (warm, cool) = (a6000.dial(6900.0, 3.0), a6000.dial(4000.0, 10.0));
        assert!((warm.0 - 7107.0).abs() < 5.0 && (warm.1 + 5.2).abs() < 0.1, "{warm:?}");
        assert!((cool.0 - 4354.0).abs() < 5.0 && (cool.1 + 5.6).abs() < 0.1, "{cool:?}");
        // a ratio alone is applied exactly, and a Kelvin that is not one comes back without a panic
        assert_eq!(LightroomScale::at(0.914, 3.0).dial(5500.0, 10.0), (5500.0 * 0.914, 7.0));
        assert_eq!(a6000.dial(0.0, 0.0), (0.0, -12.1));
        assert!(a6000.dial(f64::NAN, 0.0).0.is_nan() && a6000.dial(f64::NAN, 0.0).1.is_finite());
        for c in ["SONY ILCA-99M2", "OLYMPUS CORPORATION E-3", "NIKON CORPORATION NIKON Z5_2", "Canon Canon PowerShot G1 X Mark III"] {
            assert_eq!(lightroom_scale(c), Some(PRESET_CURVE), "{c}");
        }
        for c in ["FUJIFILM X-T20", "DxO X-T2", "NIKON CORPORATION NIKON D200", "Canon Canon EOS 5D Mark III", "SONY DSC-R1", "SONY", ""] {
            assert_eq!(lightroom_scale(c), None, "{c}");
        }
        // bodies covered by their brand: Sony's are curves through presets, the others neutral pairs or DNGs' matrices
        for c in ["SONY DSC-RX10M4", "SONY ILCE-7M2"] {
            assert_eq!(lightroom_scale(c), Some(PRESET_CURVE), "{c}");
        }
        for c in ["Panasonic DC-G9M2", "LEICA CAMERA AG D-LUX 7", "Leica Camera AG LEICA M11", "RICOH PENTAX K-1 Mark II"] {
            assert!(covers_camera(c) && lightroom_scale(c).is_none(), "{c}");
        }
        // a DNG's make as its file writes it, in either case
        assert_eq!(lightroom_scale("Leica Camera AG LEICA M10").map(|s| s.kelvin_ratio), Some(0.976));
        assert_eq!(lightroom_scale("RICOH IMAGING COMPANY, LTD. PENTAX KP").map(|s| s.tint_offset), Some(15.0));
    }

    /// Every row is a body once, with a scale a white balance can have. A reading far outside these bounds is a broken
    /// one, not a scale (the EOS 5D Mark IV sRAW's 1785 K / -189 was: its samples are stored white-balanced).
    #[test]
    fn lightroom_rows_are_one_per_body_and_plausible() {
        for (i, (make, model, scale)) in LIGHTROOM.iter().enumerate() {
            assert!((0.5..=1.6).contains(&scale.kelvin_ratio) && scale.tint_offset.abs() <= 120.0, "{make} {model}: {scale:?}");
            assert!(scale.mired_offset.abs() <= 60.0 && scale.tint_per_mired.abs() <= 0.5, "{make} {model}: {scale:?}");
            assert!(!LIGHTROOM[..i].iter().any(|(m, n, _)| m.eq_ignore_ascii_case(make) && n.eq_ignore_ascii_case(model)), "{make} {model} twice");
            assert_eq!(lightroom_scale(&format!("{make} {model}")), Some(*scale));
        }
    }

    #[test]
    fn fujifilm_x_trans_iii_models_are_covered() {
        for c in ["FUJIFILM X-T20", "Fujifilm X-T2", "FUJIFILM X100F", "FUJIFILM X-H1", "FUJIFILM X-Pro2", "FUJIFILM X-E3", "FUJIFILM X-A5"] {
            assert!(covers_camera(c), "{c}");
        }
        for c in ["FUJIFILM X-T3", "FUJIFILM X-T30", "Canon X-T20", "FUJIFILM GFX 100"] {
            assert!(!covers_camera(c), "{c}");
        }
    }

    #[test]
    fn dxo_dng_fujifilm_model_is_covered_for_kelvin() {
        // A DxO demosaiced DNG carries DxO as its make, not FUJIFILM, but it is still a Fujifilm model.
        assert!(covers(Some("DxO"), "X-T2"));
        assert!(covers(Some("DxO"), "FUJIFILM X-T2"));
        assert!(covers_camera("DxO X-T2"));
    }

    #[test]
    fn covered_models() {
        assert!(covers_camera("NIKON CORPORATION NIKON Z5_2") && covers_camera("NIKON Z5_2") && !covers_camera("NIKON CORPORATION NIKON Z6"));
        for c in [
            "SONY ILCA-99M2",
            "SONY DSC-RX10",
            "SONY ILCA-77M2",
            "SONY SLT-A33",
            "ILCA-99M2",
            "SONY ILCE-7M3",
            "SONY DSC-RX10M4",
            "Panasonic DC-G9M2",
            "LEICA CAMERA AG D-LUX 7",
            "Sony ilca-99m2",
            "Canon Canon PowerShot G1 X Mark III",
            "Canon PowerShot G1 X Mark III",
            "Canon EOS R7",
            "Canon EOS DIGITAL REBEL XSi",
            "RICOH PENTAX K-1 Mark II",
            "PENTAX K-7",
            "PENTAX K10D",
        ] {
            assert!(covers_camera(c), "{c}");
        }
        for c in [
            "SONY DSC-R1",
            "Sony DSC-R1",
            "DSC-R1",
            "NIKON Z6",
            "Canon SLT-A33",
            "",
            "SONY",
            "Canon Canon PowerShot G1 X Mark II",
            "NIKON PowerShot G1 X Mark III",
            "PENTAX *ist DS",
            "PENTAX K100D Super",
            "RICOH PENTAX K-3 Mark III Monochrome",
            "PENTAX K-3 Mark III Monochrome",
            "PENTAX Corporation PENTAX K110D",
        ] {
            assert!(!covers_camera(c), "{c}");
        }
        assert!(covers(Some("SONY"), "ILCA-99M2") && covers(None, "ILCA-99M2") && !covers(Some("NIKON CORPORATION"), "ILCA-99M2"));
        // the Pentax bodies before the K10D write no Kelvin presets, so they stay relative
        assert!(!covers(Some("PENTAX Corporation"), "PENTAX *ist DS") && !covers(Some("PENTAX Corporation"), "PENTAX K110D"));
        assert!(covers(Some("PENTAX Corporation"), "PENTAX K10D"));
    }

    /// Olympus and OM System bodies whose files carry the preset table are covered, under any of their makes; the older bodies
    /// without it (E-10, E-20, C-series, SP-series) are not, nor is another maker's model of the same name.
    #[test]
    fn olympus_and_om_system_bodies_with_the_table_are_covered() {
        for c in [
            "OLYMPUS CORPORATION E-1",
            "OLYMPUS IMAGING CORP. E-500",
            "OLYMPUS IMAGING CORP. XZ-2",
            "OLYMPUS IMAGING CORP. E-M10 Mark III",
            "OLYMPUS CORPORATION E-M10MarkIV",
            "OLYMPUS CORPORATION PEN-F",
            "OLYMPUS IMAGING CORP. STYLUS1,1s",
            "OM Digital Solutions OM-3",
            "OM Digital Solutions OM-1MarkII",
            "olympus imaging corp. e-m5markii",
        ] {
            assert!(covers_camera(c), "{c}");
        }
        for c in [
            "OLYMPUS OPTICAL CO.,LTD E-10",
            "OLYMPUS OPTICAL CO.,LTD E-20,E-20N,E-20P",
            "OLYMPUS OPTICAL CO.,LTD C5050Z",
            "OLYMPUS IMAGING CORP. SP550UZ",
            "OLYMPUS IMAGING CORP. SP350",
            "OLYMPUS IMAGING CORP. C5060WZ",
            "Canon E-1",
            "Canon OM-1",
            "OM Digital Solutions E-1",
        ] {
            assert!(!covers_camera(c), "{c}");
        }
        assert!(covers(Some("OLYMPUS CORPORATION"), "E-1") && covers(None, "E-1") && !covers(Some("Canon"), "E-1"));
        for list in [OLYMPUS_MODELS, OM_MODELS] {
            let mut seen = std::collections::HashSet::new();
            assert!(list.iter().all(|m| !m.is_empty() && m.trim() == *m && seen.insert(*m)), "a blank or repeated model");
        }
    }
}
