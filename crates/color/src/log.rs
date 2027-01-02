//! Camera log profiles: the curves and primaries video cameras record with, so a flat clip can be read back to the light
//! of the scene.
//!
//! A log clip is the sensor's light through a logarithmic curve in primaries wider than a screen's: shown as it is, it is
//! grey and washed out. [`LogProfile::decode`] undoes the curve (code value → scene reflectance, 0.18 = an 18 % grey card,
//! diffuse white near 0.9, highlights far above 1) and [`LogProfile::gamut`] names the primaries, which together give the
//! scene-linear picture a raw file's decoder gives: the develop stages then treat the clip as they treat a raw.
//!
//! Every curve and every set of primaries is its maker's own published one (the white papers named at each), but for
//! D-Log M, which DJI never published: that one is a measurement, and says so. Code values are normalised over the whole
//! container (`code / 1023` at 10 bits), as the papers define them; [`LogProfile::signal_to_code`] turns a video-range
//! picture's signal into one.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{D65, Mat3, REC2020, RgbSpace, SRGB, WORKING, Xy};

const fn d65(name: &'static str, r: (f64, f64), g: (f64, f64), b: (f64, f64)) -> RgbSpace {
    RgbSpace { name, r: Xy::new(r.0, r.1), g: Xy::new(g.0, g.1), b: Xy::new(b.0, b.1), white: D65 }
}

/// Canon, *Canon Log Gamma Curves* (2018).
pub const CINEMA_GAMUT: RgbSpace = d65("Cinema Gamut", (0.740, 0.270), (0.170, 1.140), (0.080, -0.100));
/// Sony, *Technical Summary for S-Gamut3.Cine/S-Log3 and S-Gamut3/S-Log3*. S-Gamut (S-Log2) has the same primaries.
pub const S_GAMUT3: RgbSpace = d65("S-Gamut3", (0.730, 0.280), (0.140, 0.855), (0.100, -0.050));
pub const S_GAMUT3_CINE: RgbSpace = d65("S-Gamut3.Cine", (0.766, 0.275), (0.225, 0.800), (0.089, -0.087));
/// Panasonic, *V-Log/V-Gamut Reference Manual* (2014).
pub const V_GAMUT: RgbSpace = d65("V-Gamut", (0.730, 0.280), (0.165, 0.840), (0.100, -0.030));
/// Fujifilm, *F-Log2 C Data Sheet*. (F-Gamut, of F-Log and F-Log2, is Rec.2020.)
pub const F_GAMUT_C: RgbSpace = d65("F-Gamut C", (0.7347, 0.2653), (0.0263, 0.9737), (0.1173, -0.0224));
/// DJI, *White Paper on D-Log and D-Gamut of DJI Cinema Color System* (2017).
pub const D_GAMUT: RgbSpace = d65("D-Gamut", (0.71, 0.31), (0.21, 0.88), (0.09, -0.08));
/// Apple, *Apple Log 2 Profile White Paper* (2025).
pub const APPLE_WIDE_GAMUT: RgbSpace = d65("Apple Wide Gamut", (0.725, 0.301), (0.221, 0.814), (0.068, -0.076));
/// ARRI, *ALEXA Log C Curve* (2017) and *ARRI LogC4 Logarithmic Color Space Specification* (2022).
pub const ARRI_WIDE_GAMUT3: RgbSpace = d65("ARRI Wide Gamut 3", (0.6840, 0.3130), (0.2210, 0.8480), (0.0861, -0.1020));
pub const ARRI_WIDE_GAMUT4: RgbSpace = d65("ARRI Wide Gamut 4", (0.7347, 0.2653), (0.1424, 0.8576), (0.0991, -0.0308));
/// RED, *REDWideGamutRGB and Log3G10* (2017).
pub const RED_WIDE_GAMUT: RgbSpace = d65("REDWideGamutRGB", (0.780308, 0.304253), (0.121595, 1.493994), (0.095612, -0.084589));
/// Blackmagic Design, *Blackmagic Generation 5 Color Science* (2021).
pub const BLACKMAGIC_WIDE_GAMUT: RgbSpace = RgbSpace {
    name: "Blackmagic Wide Gamut",
    r: Xy::new(0.7177215, 0.3171181),
    g: Xy::new(0.2280410, 0.8615690),
    b: Xy::new(0.1005841, -0.0820452),
    white: Xy::new(0.3127170, 0.3290312),
};

/// The colours a profile records: primaries, or (D-Log M) a measured matrix to linear sRGB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LogGamut {
    Primaries(RgbSpace),
    ToSrgb(Mat3),
}

/// D-Log M's colours. DJI publishes neither its curve nor its primaries; these numbers describe what DJI's own conversion to
/// Rec.709 does to its mid-tones, as measured by Luttie (*what is d-log m?*, 2026), mean error 2 of 255.
const DLOG_M_TO_SRGB: Mat3 = Mat3([[1.2308, -0.2436, 0.0128], [-0.0524, 1.0790, -0.0266], [-0.0408, -0.2031, 1.2439]]);

macro_rules! profiles {
    ($($variant:ident, $id:literal, $name:literal, $maker:literal, $gamut:expr;)*) => {
        /// How a clip was recorded: a camera's log curve and the primaries beside it.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum LogProfile { $($variant,)* }

        impl LogProfile {
            /// Every profile, in the order a menu lists them (makers together).
            pub const ALL: &'static [LogProfile] = &[$(LogProfile::$variant,)*];

            /// The name settings, commands and frontends use.
            pub const fn id(self) -> &'static str {
                match self { $(LogProfile::$variant => $id,)* }
            }

            /// The name people know it by, as the camera's menu writes it.
            pub const fn name(self) -> &'static str {
                match self { $(LogProfile::$variant => $name,)* }
            }

            /// Who makes the cameras that record it.
            pub const fn maker(self) -> &'static str {
                match self { $(LogProfile::$variant => $maker,)* }
            }

            /// The colours it records.
            pub const fn gamut(self) -> LogGamut {
                match self { $(LogProfile::$variant => $gamut,)* }
            }
        }
    };
}

use LogGamut::{Primaries, ToSrgb};

profiles! {
    CanonLog3, "canon-log3", "Canon Log 3", "Canon", Primaries(CINEMA_GAMUT);
    CanonLog3Bt2020, "canon-log3-bt2020", "Canon Log 3 (BT.2020)", "Canon", Primaries(REC2020);
    CanonLog3Bt709, "canon-log3-bt709", "Canon Log 3 (BT.709)", "Canon", Primaries(SRGB);
    CanonLog2, "canon-log2", "Canon Log 2", "Canon", Primaries(CINEMA_GAMUT);
    CanonLog, "canon-log", "Canon Log", "Canon", Primaries(CINEMA_GAMUT);
    CanonLogBt709, "canon-log-bt709", "Canon Log (BT.709)", "Canon", Primaries(SRGB);
    SLog3Cine, "s-log3-cine", "S-Log3 (S-Gamut3.Cine)", "Sony", Primaries(S_GAMUT3_CINE);
    SLog3, "s-log3", "S-Log3 (S-Gamut3)", "Sony", Primaries(S_GAMUT3);
    SLog2, "s-log2", "S-Log2", "Sony", Primaries(S_GAMUT3);
    VLog, "v-log", "V-Log", "Panasonic", Primaries(V_GAMUT);
    NLog, "n-log", "N-Log", "Nikon", Primaries(REC2020);
    FLog, "f-log", "F-Log", "Fujifilm", Primaries(REC2020);
    FLog2, "f-log2", "F-Log2", "Fujifilm", Primaries(REC2020);
    FLog2C, "f-log2c", "F-Log2 C", "Fujifilm", Primaries(F_GAMUT_C);
    DLog, "d-log", "D-Log", "DJI", Primaries(D_GAMUT);
    DLogM, "d-log-m", "D-Log M", "DJI", ToSrgb(DLOG_M_TO_SRGB);
    AppleLog, "apple-log", "Apple Log", "Apple", Primaries(REC2020);
    AppleLog2, "apple-log2", "Apple Log 2", "Apple", Primaries(APPLE_WIDE_GAMUT);
    SamsungLog, "samsung-log", "Samsung Log", "Samsung", Primaries(REC2020);
    LLog, "l-log", "L-Log", "Leica", Primaries(REC2020);
    LogC3, "logc3", "LogC3", "ARRI", Primaries(ARRI_WIDE_GAMUT3);
    LogC4, "logc4", "LogC4", "ARRI", Primaries(ARRI_WIDE_GAMUT4);
    Log3G10, "log3g10", "Log3G10", "RED", Primaries(RED_WIDE_GAMUT);
    BmdFilm5, "bmd-film5", "Blackmagic Film (Gen 5)", "Blackmagic", Primaries(BLACKMAGIC_WIDE_GAMUT);
}

/// `10^((y - d) / c)`, the log segment every curve has.
fn ten(y: f64, d: f64, c: f64) -> f64 {
    10f64.powf((y - d) / c)
}

/// Canon's curves: the log of `gain` times the light, mirrored under black with an offset of its own. Canon's light is 1 at 90 %
/// reflectance.
fn canon(y: f64, slope: f64, gain: f64, offset: f64) -> f64 {
    0.9 * if y < offset { -(ten(offset, y, slope) - 1.0) / gain } else { (ten(y, offset, slope) - 1.0) / gain }
}

fn canon_log3(y: f64) -> f64 {
    const SLOPE: f64 = 0.367_268_45;
    const GAIN: f64 = 14.983_25;
    0.9 * if y < 0.097_465_47 {
        -(ten(0.127_839_01, y, SLOPE) - 1.0) / GAIN
    } else if y <= 0.152_778_91 {
        (y - 0.125_122_19) / 1.975_479_8
    } else {
        (ten(y, 0.122_405_37, SLOPE) - 1.0) / GAIN
    }
}

/// Fujifilm's: `a x + b` under a log, over a straight toe.
fn f_log(y: f64, [cut, a, b, c, d, e, f]: [f64; 7]) -> f64 {
    if y < cut { (y - f) / e } else { (ten(y, d, c) - b) / a }
}

/// Apple's: a square-root toe from `r0` (the darkest light it records) under a base-2 log.
fn apple_log(y: f64) -> f64 {
    const R0: f64 = -0.056_410_88;
    const RT: f64 = 0.01;
    const TOE: f64 = 47.287_112_36;
    if y < 0.0 {
        R0
    } else if y < TOE * (RT - R0) * (RT - R0) {
        (y / TOE).sqrt() + R0
    } else {
        2f64.powf((y - 0.693_369_45) / 0.085_504_79) - 0.009_640_52
    }
}

fn logc4(y: f64) -> f64 {
    const A: f64 = (262_144.0 - 16.0) / 117.45;
    const B: f64 = (1023.0 - 95.0) / 1023.0;
    const C: f64 = 95.0 / 1023.0;
    if y >= 0.0 {
        (2f64.powf(14.0 * (y - C) / B + 6.0) - 64.0) / A
    } else {
        let s = 7.0 * std::f64::consts::LN_2 * 2f64.powf(7.0 - 14.0 * C / B) / (A * B);
        let t = (2f64.powf(14.0 * (-C / B) + 6.0) - 64.0) / A;
        y * s + t
    }
}

impl LogProfile {
    /// The profile an id names ([`Self::id`]); `None` for one this version doesn't know.
    pub fn from_id(id: &str) -> Option<LogProfile> {
        Self::ALL.iter().copied().find(|p| p.id() == id)
    }

    /// Scene reflectance (0.18: an 18 % grey card) of the code value `y`, 0 to 1 over the whole container. Slightly negative under
    /// the curve's black, as the curves are: noise around black averages out to black.
    pub fn decode(self, y: f64) -> f64 {
        use LogProfile as P;
        let y = if y.is_finite() { y.clamp(-0.1, 1.1) } else { 0.0 };
        match self {
            P::CanonLog3 | P::CanonLog3Bt2020 | P::CanonLog3Bt709 => canon_log3(y),
            P::CanonLog2 => canon(y, 0.241_360_77, 87.099_375_46, 0.092_864_125),
            P::CanonLog | P::CanonLogBt709 => canon(y, 0.453_101_79, 10.1596, 0.125_122_48),
            P::SLog3 | P::SLog3Cine => {
                let code = y * 1023.0;
                if code >= 171.210_294_692_9 { ten(code, 420.0, 261.5) * 0.19 - 0.01 } else { (code - 95.0) * 0.011_25 / (171.210_294_692_9 - 95.0) }
            }
            P::SLog2 => {
                // (S-Log's curve, over the video range, with the light scaled by 219 / 155)
                let ire = (y * 1023.0 - 64.0) / 876.0;
                let x = if ire >= 0.030_001_222_851_889_303 {
                    ten(ire, 0.646_596, 0.432_699) - 0.037_584
                } else {
                    (ire - 0.030_001_222_851_889_303) / 5.0
                };
                0.9 * x * 219.0 / 155.0
            }
            P::VLog => {
                if y < 0.181 {
                    (y - 0.125) / 5.6
                } else {
                    ten(y, 0.598_206, 0.241_514) - 0.008_73
                }
            }
            P::NLog => {
                const A: f64 = 650.0 / 1023.0;
                if y < 452.0 / 1023.0 { (y / A).powi(3) - 0.0075 } else { ((y - 619.0 / 1023.0) / (150.0 / 1023.0)).exp() }
            }
            P::FLog => f_log(y, [0.100_537_775_223_865, 0.555_556, 0.009_468, 0.344_676, 0.790_453, 8.735_631, 0.092_864]),
            P::FLog2 | P::FLog2C => f_log(y, [0.100_686_685_370_811, 5.555_556, 0.064_829, 0.245_281, 0.384_316, 8.799_461, 0.092_864]),
            P::DLog => {
                if y <= 0.14 {
                    (y - 0.0929) / 6.025
                } else {
                    (10f64.powf(3.896_16 * y - 2.277_52) - 0.0108) / 0.9892
                }
            }
            P::DLogM => ten(y, 0.652, 0.35) - 0.0193,
            P::AppleLog | P::AppleLog2 => apple_log(y),
            P::SamsungLog => {
                if y < 0.0 {
                    -0.05
                } else if y < 0.206_561_909 {
                    0.016_904 - ten(y, -0.245_97, -0.209_42)
                } else {
                    ten(y, 0.720_504_856, 0.258_984_868) - 0.000_364_5
                }
            }
            P::LLog => {
                if y <= 0.138 {
                    (y - 0.09) / 8.0
                } else {
                    (ten(y, 0.6, 0.27) - 0.0115) / 1.3
                }
            }
            P::LogC3 => {
                // (exposure index 800, the camera's own)
                const E: f64 = 5.367_655;
                const F: f64 = 0.092_809;
                if y > E * 0.010_591 + F { (ten(y, 0.385_537, 0.247_190) - 0.052_272) / 5.555_556 } else { (y - F) / E }
            }
            P::LogC4 => logc4(y),
            P::Log3G10 => {
                if y < 0.0 {
                    y / 15.1927 - 0.01
                } else {
                    (10f64.powf(y / 0.224_282) - 1.0) / 155.975_327 - 0.01
                }
            }
            P::BmdFilm5 => {
                const A: f64 = 0.086_928_760_654_912_24;
                const B: f64 = 0.005_494_072_432_257_808;
                const C: f64 = 0.530_013_339_229_193_9;
                const D: f64 = 8.283_605_932_402_494;
                const E: f64 = 0.092_465_753_424_657_53;
                if y < D * 0.005 + E { (y - E) / D } else { ((y - C) / A).exp() - B }
            }
        }
    }

    /// The code value of a picture's signal `v` (black 0 to white 1 as its range defines them): a full-range picture's samples are
    /// code values, a video-range one's sit between 64 and 940 of 1023.
    pub fn signal_to_code(v: f64, full_range: bool) -> f64 {
        if full_range { v } else { (v * 876.0 + 64.0) / 1023.0 }
    }

    /// The profile the cameras of `make` (Exif's maker) record by default, or most people set on them: what to offer first for a log clip
    /// whose file doesn't name its own. `None` for a maker without one here.
    pub fn usual(make: &str) -> Option<LogProfile> {
        let make = make.to_lowercase();
        let has = |name: &str| make.split(|c: char| !c.is_alphanumeric()).any(|word| word == name);
        Some(match () {
            () if has("canon") => LogProfile::CanonLog3,
            () if has("sony") => LogProfile::SLog3Cine,
            () if has("panasonic") || has("lumix") => LogProfile::VLog,
            () if has("nikon") => LogProfile::NLog,
            () if has("fujifilm") => LogProfile::FLog2,
            () if has("dji") || has("hasselblad") => LogProfile::DLogM,
            () if has("apple") => LogProfile::AppleLog,
            () if has("samsung") => LogProfile::SamsungLog,
            () if has("leica") => LogProfile::LLog,
            () if has("arri") => LogProfile::LogC3,
            () if has("red") => LogProfile::Log3G10,
            () if has("blackmagic") => LogProfile::BmdFilm5,
            () => return None,
        })
    }

    /// Linear light in the profile's primaries → the develop working space (linear Rec.2020).
    pub fn to_working(self) -> Mat3 {
        match self.gamut() {
            Primaries(space) => space.to_space(&WORKING),
            ToSrgb(m) => SRGB.to_space(&WORKING).mul(&m),
        }
    }
}

/// A working-space colour a log clip's wide primaries put outside Rec.2020 (a blue LED, a neon sign), brought back to its edge:
/// its chroma is reduced towards the grey of its own luminance until no channel is negative, which keeps its hue and lightness where
/// clipping the channel would turn both.
#[inline]
pub fn hold_gamut(c: [f32; 3]) -> [f32; 3] {
    let low = c[0].min(c[1]).min(c[2]);
    if low >= 0.0 {
        return c;
    }
    let y = crate::luminance_2020(c);
    if y <= 0.0 {
        return [0.0; 3];
    }
    let k = y / (y - low);
    [y + (c[0] - y) * k, y + (c[1] - y) * k, y + (c[2] - y) * k].map(|v| v.max(0.0))
}

/// Whether a picture shown as it was recorded (display code values, 0 to 1) looks like log footage: no black in it (a log curve keeps the
/// dark at a tenth of its range), nothing near white, and hardly any colour (wide primaries shown as a screen's). A guess to ask a person
/// about, never to act on: a foggy day filmed in an ordinary profile looks the same.
pub fn looks_like_log(pixels: &[[f32; 3]]) -> bool {
    let mut light: Vec<f32> = pixels.iter().map(|p| 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]).filter(|v| v.is_finite()).collect();
    if light.len() < 64 {
        return false;
    }
    light.sort_by(f32::total_cmp);
    let at = |q: f64| light.get(((light.len() - 1) as f64 * q) as usize).copied().unwrap_or(0.0);
    let (low, high) = (at(0.005), at(0.995));
    let chroma =
        pixels.iter().map(|p| p[0].max(p[1]).max(p[2]) - p[0].min(p[1]).min(p[2])).filter(|v| v.is_finite()).sum::<f32>() / light.len() as f32;
    // (a plain card or a lens cap is no evidence of anything)
    (0.06..0.45).contains(&low) && high < 0.9 && (0.06..0.74).contains(&(high - low)) && chroma < 0.1
}

impl Serialize for LogProfile {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.id())
    }
}

/// `Option<LogProfile>` for settings: an id this version doesn't know (a newer app's) reads as none rather than failing the whole
/// edit.
pub fn lenient<'de, D: Deserializer<'de>>(d: D) -> Result<Option<LogProfile>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Any {
        Id(String),
        Other(serde::de::IgnoredAny),
    }
    Ok(match Any::deserialize(d)? {
        Any::Id(id) => LogProfile::from_id(&id),
        Any::Other(_) => None,
    })
}

#[cfg(test)]
mod tests;
