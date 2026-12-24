//! Interchange: camera-raw-settings (`crs:`) develop fields from XMP → our develop settings.
//!
//! Other raw developers store their edits as `crs:` properties in XMP sidecars, in DNG-embedded
//! XMP and in XMP preset files. This module maps the commonly used, documented-by-observation
//! fields to a *partial* [`DevelopSettings`](lightcraft_develop::DevelopSettings) JSON object
//! (only the fields present in the packet), which is then merged like a preset. Our pipeline is
//! not theirs, so the result is a best-effort approximation of the look, not a pixel match.
//! The full table is in `docs/xmp-interop.md`.
//!
//! Implemented from the public XMP specification (ISO 16684-1) and black-box observation of what
//! each field means; no third-party code or preset content was used.

use std::collections::{BTreeMap, BTreeSet};

use lightcraft_develop::{MIXER_BANDS, Preset, Upright};
use lightcraft_geom::{Affine, Homography, Orientation, Point, Rect};
use serde_json::{Map, Value, json};

/// Properties keyed `prefix:name` (as produced by [`lightcraft_meta::parse_xmp`]).
pub type Props = BTreeMap<String, Vec<String>>;

/// What the mapped settings will develop. It decides how a `crs:` white balance is read: a raw
/// with a Kelvin scale (colour matrices in the file, or measured for its camera) takes `Temperature`
/// as Kelvin; everything developed relative to its as-shot look (rendered files, and raws without
/// matrices anywhere, [`lightcraft_catalog::relative_wb_camera`]) needs a shift from the other app's
/// as-shot white instead, because on that scale 6500 K / 0 means *as shot* (issue #510).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// A preset: raw or rendered unknown. Absolute Kelvin first, else the relative scale.
    Any,
    /// A rendered photo (or a raw shown from its embedded preview): `Incremental*` fields on our
    /// relative scale.
    Rendered,
    /// A raw developed with an absolute white balance (DNG and other files with matrices, and raws
    /// whose camera has measured matrices): Kelvin as written.
    RawAbsolute,
    /// A raw developed relative to its as-shot look ([`lightcraft_catalog::Photo::relative_wb`]).
    RawRelative,
}

impl Target {
    /// The target for a file of this media kind and format (its extension or Lightroom's
    /// `fileFormat` name) shot on `camera` (Exif make and model as the catalog keeps them, or
    /// empty when unknown); `preview_only` for a raw that can't be decoded yet.
    pub fn for_file(kind: lightcraft_catalog::MediaKind, format: &str, preview_only: bool, camera: &str) -> Target {
        if kind != lightcraft_catalog::MediaKind::Raw || preview_only {
            Target::Rendered
        } else if lightcraft_catalog::relative_wb_camera(format, camera) {
            Target::RawRelative
        } else {
            Target::RawAbsolute
        }
    }
    /// The target for a photo in the catalog.
    pub fn for_photo(p: &lightcraft_catalog::Photo) -> Target {
        // (the photo's own scale: a stored override of what its camera implies counts)
        if !p.develops_raw() {
            Target::Rendered
        } else if p.relative_wb() {
            Target::RawRelative
        } else {
            Target::RawAbsolute
        }
    }
}

/// Band names as they appear in `crs:` field names, in our mixer order.
const CRS_BANDS: [&str; 8] = ["Red", "Orange", "Yellow", "Green", "Aqua", "Blue", "Purple", "Magenta"];

/// The `crs:` sliders that are one of our settings as they are (field without `crs:`, settings path): read by
/// [`to_partial`] and written by [`write::lightroom_preset`], so the two can't drift apart. The colour mixer's are in
/// [`sliders`].
const SLIDERS: &[(&str, &str)] = &[
    // Light (process version 2012+ names)
    ("Exposure2012", "light.exposure"),
    ("Contrast2012", "light.contrast"),
    ("Highlights2012", "light.highlights"),
    ("Shadows2012", "light.shadows"),
    ("Whites2012", "light.whites"),
    ("Blacks2012", "light.blacks"),
    // Presence
    ("Texture", "effects.texture"),
    ("Clarity2012", "effects.clarity"),
    ("Dehaze", "effects.dehaze"),
    ("Vibrance", "color.vibrance"),
    ("Saturation", "color.saturation"),
    // Tone curve regions
    ("ParametricShadows", "curve.shadows"),
    ("ParametricDarks", "curve.darks"),
    ("ParametricLights", "curve.lights"),
    ("ParametricHighlights", "curve.highlights"),
    ("ParametricShadowSplit", "curve.split_shadows"),
    ("ParametricMidtoneSplit", "curve.split_mid"),
    ("ParametricHighlightSplit", "curve.split_highlights"),
    ("CurveRefineSaturation", "curve.refine_saturation"),
    // Color grading (split toning fields are shared with the older split-toning panel)
    ("SplitToningShadowHue", "grading.shadows.hue"),
    ("SplitToningShadowSaturation", "grading.shadows.sat"),
    ("ColorGradeShadowLum", "grading.shadows.lum"),
    ("SplitToningHighlightHue", "grading.highlights.hue"),
    ("SplitToningHighlightSaturation", "grading.highlights.sat"),
    ("ColorGradeHighlightLum", "grading.highlights.lum"),
    ("ColorGradeMidtoneHue", "grading.midtones.hue"),
    ("ColorGradeMidtoneSat", "grading.midtones.sat"),
    ("ColorGradeMidtoneLum", "grading.midtones.lum"),
    ("ColorGradeGlobalHue", "grading.global.hue"),
    ("ColorGradeGlobalSat", "grading.global.sat"),
    ("ColorGradeGlobalLum", "grading.global.lum"),
    ("ColorGradeBlending", "grading.blending"),
    ("SplitToningBalance", "grading.balance"),
    // Detail
    ("Sharpness", "detail.sharpen_amount"),
    ("SharpenRadius", "detail.sharpen_radius"),
    ("SharpenDetail", "detail.sharpen_detail"),
    ("SharpenEdgeMasking", "detail.sharpen_masking"),
    ("LuminanceSmoothing", "detail.nr_luminance"),
    ("LuminanceNoiseReductionDetail", "detail.nr_detail"),
    ("LuminanceNoiseReductionContrast", "detail.nr_contrast"),
    ("ColorNoiseReduction", "detail.nr_color"),
    ("ColorNoiseReductionDetail", "detail.nr_color_detail"),
    ("ColorNoiseReductionSmoothness", "detail.nr_color_smoothness"),
    // Effects: post-crop vignette + grain
    ("PostCropVignetteAmount", "vignette.amount"),
    ("PostCropVignetteMidpoint", "vignette.midpoint"),
    ("PostCropVignetteRoundness", "vignette.roundness"),
    ("PostCropVignetteFeather", "vignette.feather"),
    ("PostCropVignetteHighlightContrast", "vignette.highlights"),
    ("GrainAmount", "grain.amount"),
    ("GrainSize", "grain.size"),
    ("GrainFrequency", "grain.roughness"),
    // Optics (manual corrections)
    ("LensManualDistortionAmount", "optics.distortion"),
    ("VignetteAmount", "optics.vignetting"),
    ("VignetteMidpoint", "optics.vignetting_midpoint"),
    ("DefringePurpleAmount", "optics.defringe_purple_amount"),
    ("DefringePurpleHueLo", "optics.defringe_purple_hue_lo"),
    ("DefringePurpleHueHi", "optics.defringe_purple_hue_hi"),
    ("DefringeGreenAmount", "optics.defringe_green_amount"),
    ("DefringeGreenHueLo", "optics.defringe_green_hue_lo"),
    ("DefringeGreenHueHi", "optics.defringe_green_hue_hi"),
    // Calibration
    ("ShadowTint", "calibration.shadows_tint"),
    ("RedHue", "calibration.red_hue"),
    ("RedSaturation", "calibration.red_sat"),
    ("GreenHue", "calibration.green_hue"),
    ("GreenSaturation", "calibration.green_sat"),
    ("BlueHue", "calibration.blue_hue"),
    ("BlueSaturation", "calibration.blue_sat"),
    // Geometry (the Transform sliders)
    ("PerspectiveVertical", "geometry.vertical"),
    ("PerspectiveHorizontal", "geometry.horizontal"),
    ("PerspectiveRotate", "geometry.rotate"),
    ("PerspectiveScale", "geometry.scale"),
    ("PerspectiveAspect", "geometry.aspect"),
    ("PerspectiveX", "geometry.offset_x"),
    ("PerspectiveY", "geometry.offset_y"),
];

/// [`SLIDERS`] and the colour mixer's and B&W mixer's sliders per band.
fn sliders() -> impl Iterator<Item = (String, String)> {
    let mixer = MIXER_BANDS.iter().zip(CRS_BANDS).flat_map(|(band, crs)| {
        [
            (format!("HueAdjustment{crs}"), format!("mixer.{band}.hue")),
            (format!("SaturationAdjustment{crs}"), format!("mixer.{band}.sat")),
            (format!("LuminanceAdjustment{crs}"), format!("mixer.{band}.lum")),
            (format!("GrayMixer{crs}"), format!("bw_mix.{band}")),
        ]
    });
    SLIDERS.iter().map(|(crs, path)| (crs.to_string(), path.to_string())).chain(mixer)
}

/// `crs:PostCropVignetteStyle`'s numbers and our vignette styles.
const VIGNETTE_STYLES: [(i64, &str); 3] = [(1, "highlightPriority"), (2, "colorPriority"), (3, "paintOverlay")];

/// `crs:` fields that describe the packet rather than an adjustment.
const NON_ADJUSTMENT: &[&str] = &[
    "crs:Version",
    "crs:ProcessVersion",
    // Lightroom's own bookkeeping: the minimum version that reads the packet, a digest of the camera profile it was
    // made with, and the seed of its grain pattern
    "crs:CompatibleVersion",
    "crs:CameraProfileDigest",
    "crs:GrainSeed",
    "crs:Name",
    "crs:ShortName",
    "crs:Group",
    "crs:UUID",
    "crs:PresetType",
    "crs:SupportsAmount",
    "crs:SupportsColor",
    "crs:SupportsMonochrome",
    "crs:SupportsHighDynamicRange",
    "crs:SupportsNormalDynamicRange",
    "crs:SupportsSceneReferred",
    "crs:SupportsOutputReferred",
    "crs:CameraModelRestriction",
    "crs:Copyright",
    "crs:ContactInfo",
    "crs:HasSettings",
    "crs:AlreadyApplied",
    "crs:RawFileName",
    "crs:HasCrop",
    // preset/library bookkeeping and tool options that don't change the rendering
    "crs:Cluster",
    "crs:SupportsAmount2",
    "crs:RequiresRGBTables",
    "crs:SortName",
    "crs:Description",
    "crs:CropConstrainToWarp",
    "crs:OverrideLookVignette",
    // the file's as-shot white, recorded next to the edit (ours comes from the file itself)
    "crs:AsShotTemperature",
    "crs:AsShotTint",
    // which Lightroom version may read the edit, and checksums of the profiles it names
    "crs:CompatibleVersion",
    "crs:CameraProfileDigest",
    "crs:LensProfileDigest",
    // the lens profile Lightroom picked: ours is the file's own, only `LensProfileEnable` carries over
    "crs:LensProfileName",
    "crs:LensProfileFilename",
    "crs:LensProfileIsEmbedded",
    "crs:LensProfileSetup",
    // a crop tool option (keep the crop inside the photo), not the crop itself
    "crs:CropConstrainToUnitSquare",
    // how the file was written, which auto-defaults apply, and where the preview cache goes:
    // none of it changes this photo's rendering
    "crs:ClipboardAspectRatio",
    "crs:ClipboardOrientation",
    "crs:Converter",
    "crs:DNGIgnoreSidecars",
    "crs:JPEGHandling",
    "crs:TIFFHandling",
    "crs:DefaultAutoGray",
    "crs:DefaultAutoTone",
    "crs:DefaultsSpecificToISO",
    "crs:DefaultsSpecificToSerial",
    "crs:AutoWhiteVersion",
    "crs:What",
    "crs:NegativeCacheLargePreviewSize",
    "crs:NegativeCacheMaximumSize",
    "crs:NegativeCachePath",
    // how Lightroom matched the profile it names; only `LensProfileEnable` carries over
    "crs:LensProfileMatchKeyCameraModelName",
    "crs:LensProfileMatchKeyExifMake",
    "crs:LensProfileMatchKeyExifModel",
    "crs:LensProfileMatchKeyIsRaw",
    "crs:LensProfileMatchKeyLensID",
    "crs:LensProfileMatchKeyLensInfo",
    "crs:LensProfileMatchKeyLensName",
    "crs:LensProfileMatchKeySensorFormatFactor",
    // the crop's unit labels; its edges are normalized, so the units change nothing
    "crs:CropUnit",
    "crs:CropUnits",
];

/// Lightroom's default profiles are named by nearly every sidecar and preset pack (as `CameraProfile`
/// or as a stubbed `Look`). LightCraft's own starting look stands in for them, so naming one is not
/// worth a warning; any other profile or look is. The profile a DNG carries itself is one too: Lightroom names it
/// by the file's `ProfileName` (Apple ProRAW: "Apple Embedded Color Profile", whose look is "Apple ProRaw"; Adobe's
/// converter: "Embedded") and LightCraft renders exactly that profile, so warning that it "was not applied" is wrong.
// ponytail: matched by name, not against the file's own ProfileName (the sidecar parse has no file); add that when a
// phone writes another name.
pub fn is_default_profile(name: &str) -> bool {
    let name = name.trim();
    let lower = name.to_ascii_lowercase();
    matches!(name, "Adobe Standard" | "Adobe Color") || lower == "embedded" || lower == "apple proraw" || lower.ends_with("embedded color profile")
}

/// True if the packet carries any `crs:` adjustment (not just bookkeeping fields).
pub fn has_adjustments(props: &Props) -> bool {
    if props.get("crs:AlreadyApplied").and_then(|v| v.first()).is_some_and(|s| s.eq_ignore_ascii_case("true")) {
        // The pixels already contain these settings (e.g. an exported/rendered file).
        return false;
    }
    props.keys().any(|k| k.starts_with("crs:") && !NON_ADJUSTMENT.contains(&k.split('/').next().unwrap_or(k)))
}

/// What [`to_partial`] did with a packet's fields, gathered while [`traced`] runs.
#[derive(Default)]
struct Trace {
    /// Keys read.
    read: std::collections::BTreeSet<String>,
    /// Keys carried over, with the settings paths they were put at.
    mapped: BTreeMap<String, Vec<String>>,
    /// Adjustments read but deliberately left out: what the report says, and the keys.
    skipped: Vec<(String, Vec<String>)>,
}

/// An unmapped `crs:` field that cannot change how the photo renders: a digest of state
/// LightCraft does not reuse rather than an adjustment (#3050). Lightroom writes several
/// variants beside each other (`AutoToneDigestNoSat`, `InputDigestVersion`), so any field named
/// around a digest counts: a checksum carries no rendering data. Warnings split these out, so
/// skipped bookkeeping never reads like an adjustment that may make the photo differ. A dropped
/// mask or spot changes the render whatever its component is called, so its label never counts.
pub fn non_rendering(name: &str) -> bool {
    !name.starts_with("Mask:") && !name.starts_with("Spot:") && name.contains("Digest")
}

thread_local! {
    static TRACE: std::cell::RefCell<Option<Trace>> = const { std::cell::RefCell::new(None) };
}

fn trace(f: impl FnOnce(&mut Trace)) {
    TRACE.with(|t| {
        if let Some(t) = t.borrow_mut().as_mut() {
            f(t);
        }
    });
}

/// Every develop setting [`to_partial`] can write (dotted paths of a develop patch: `effects.clarity`,
/// `wb.temp`, `crop.geometry`), from the mapping itself: what a packet leaves out of these is at its
/// default where it is the whole of the photo's settings (a Lightroom catalog's develop text).
pub(crate) fn mapped_paths() -> &'static BTreeSet<String> {
    static PATHS: std::sync::OnceLock<BTreeSet<String>> = std::sync::OnceLock::new();
    PATHS.get_or_init(|| {
        let paths = std::cell::RefCell::new(BTreeSet::new());
        map_settings(&Props::new(), Target::Any, |path| {
            paths.borrow_mut().insert(path.to_string());
        });
        paths.into_inner()
    })
}

fn note(k: &str) {
    trace(|t| {
        t.read.insert(k.to_string());
    });
}

/// Key `k` was carried over to the settings at `path`.
fn mapped(k: &str, path: &str) {
    trace(|t| t.mapped.entry(k.to_string()).or_default().push(path.to_string()));
}

/// Keys `keys` were read and left out: `what` says why.
fn skipped(keys: &[&str], what: &str) {
    trace(|t| t.skipped.push((what.to_string(), keys.iter().map(|k| k.to_string()).collect())));
}

fn first<'a>(props: &'a Props, k: &str) -> Option<&'a str> {
    note(k);
    props.get(k).and_then(|v| v.first()).map(|s| s.trim()).filter(|s| !s.is_empty())
}

fn num(props: &Props, k: &str) -> Option<f64> {
    let value = parse_num(props.get(k)?.first()?)?;
    note(k);
    Some(value)
}

/// A CRS number, excluding Lightroom's deferred/unset sentinel before any mapping or clamping.
pub(crate) fn parse_num(s: &str) -> Option<f64> {
    let s = s.trim();
    let s = s.strip_prefix('+').unwrap_or(s);
    let value = if let Some((n, d)) = s.split_once('/') {
        let (n, d) = (n.trim().parse::<f64>().ok()?, d.trim().parse::<f64>().ok()?);
        (d != 0.0).then_some(n / d)?
    } else {
        s.parse::<f64>().ok()?
    };
    (value.is_finite() && value != -999999.0).then_some(value)
}

fn boolean(props: &Props, k: &str) -> Option<bool> {
    first(props, k).map(|s| s.eq_ignore_ascii_case("true") || s == "1")
}

/// Insert `v` at the dotted `path` of a JSON object, creating intermediate objects.
fn put(out: &mut Value, path: &str, v: Value) {
    let mut cur = out;
    let mut parts = path.split('.').peekable();
    while let Some(p) = parts.next() {
        let Value::Object(m) = cur else { return };
        if parts.peek().is_none() {
            m.insert(p.to_string(), v);
            return;
        }
        cur = m.entry(p.to_string()).or_insert_with(|| Value::Object(Map::new()));
    }
}

/// Relative temperature (used for rendered files) → Kelvin. Lightroom's incremental unit is
/// 100 K per step around 6500 K, not a mired shift, so -15 lands on 5000 K.
pub fn rel_to_kelvin(r: f64) -> f64 {
    (6500.0 + r.clamp(-100.0, 100.0) * 100.0).max(2000.0)
}

/// The relative scale's mired shift (our UI scale) → Kelvin, for carrying a mired difference
/// measured between two whites onto 6500 K.
pub(crate) fn mired_to_kelvin(r: f64) -> f64 {
    1e6 / (1e6 / 6500.0 - r.clamp(-100.0, 100.0) * 0.8)
}

/// Convert the white balance of a settings partial that Lightroom wrote (marked `wb.lightroom`, absolute Kelvin and tint) to
/// the scale of `camera` (make and model joined by a space) where that scale is not Lightroom's: a body measured against
/// Lightroom, or one whose Kelvin comes from its own presets ([`lightcraft_raw::kelvin_presets::lightroom_scale`]); the
/// marker is removed whatever the camera.
pub fn lightroom_white_to_dial(partial: &mut Value, camera: &str) {
    let Some(wb) = partial.get_mut("wb").and_then(Value::as_object_mut) else { return };
    if wb.remove("lightroom") != Some(json!(true)) {
        return;
    }
    let Some(scale) = lightcraft_raw::kelvin_presets::lightroom_scale(camera) else { return };
    let (temp, tint) = (wb.get("temp").and_then(Value::as_f64), wb.get("tint").and_then(Value::as_f64));
    // (a white that names only one of the two: the other is read at 5000 K / 0, where a tint drift is none)
    let (on_temp, on_tint) = scale.dial(temp.unwrap_or(5000.0), tint.unwrap_or(0.0));
    if temp.is_some() {
        wb.insert("temp".into(), json!(on_temp.clamp(2000.0, 50000.0)));
    }
    if tint.is_some() {
        wb.insert("tint".into(), json!(on_tint.clamp(-150.0, 150.0)));
    }
}

/// Lightroom's Shadows Tint on a camera body, as a multiple of this app's slider (the first word of the make, the
/// model). Lightroom's strength is a constant of the body that nothing in a file gives: at +50 green in the dark tones
/// falls by 0.29 log units on an ILCE-6000 raw, 0.19 on an EOS RP's, 0.13 on a D70's, 0.10 on an X-A5's and an
/// ILCE-6700's, 0.05 on an E-1's, and by 0.09 to 0.12 on six EOS R6 photos of different ISO, exposure and white
/// balance. The slider's own strength is the middle body's (`colorops::SHADOW_TINT_PLUS`); these were fitted with it
/// to Lightroom's exports of each body (card #534, `docs/lightroom-preset-fit.md`). A body that is not here reads
/// Lightroom's number as it is.
const LIGHTROOM_SHADOW_TINT: &[(&str, &str, f64)] = &[
    ("SONY", "ILCE-6000", 2.89),
    ("NIKON", "NIKON D70", 1.5),
    ("Canon", "Canon EOS RP", 1.35),
    ("Canon", "Canon EOS R6", 1.0),
    ("SONY", "ILCE-6700", 0.86),
    ("OLYMPUS", "E-1", 0.82),
    ("FUJIFILM", "X-A5", 0.77),
];

/// Scale the Shadows Tint of a settings partial that Lightroom wrote (marked `calibration.lightroom`) to this app's
/// slider for `camera` (make and model joined by a space, [`LIGHTROOM_SHADOW_TINT`]); the marker is removed whatever
/// the camera. Lightroom's value is held to its own ±100 first; scaled, it may pass this app's slider (Lightroom's +50
/// on an ILCE-6000 is 144), which stores up to ±300 (`controls::SHADOWS_TINT_STORED`).
pub fn lightroom_shadow_tint_to_slider(partial: &mut Value, camera: &str) {
    let Some(cal) = partial.get_mut("calibration").and_then(Value::as_object_mut) else { return };
    if cal.remove("lightroom") != Some(json!(true)) {
        return;
    }
    let Some(t) = cal.get("shadows_tint").and_then(Value::as_f64) else { return };
    let mut words = camera.split_whitespace();
    let (make, model) = (words.next().unwrap_or_default(), words.collect::<Vec<_>>().join(" "));
    // (the make can be several words, "NIKON CORPORATION NIKON D70": its first word and the end of the name tell the body)
    let body = |m: &str, name: &str| {
        make.eq_ignore_ascii_case(m)
            && (model.eq_ignore_ascii_case(name) || model.to_ascii_lowercase().ends_with(&format!(" {}", name.to_ascii_lowercase())))
    };
    let k = LIGHTROOM_SHADOW_TINT.iter().find(|(m, name, _)| body(m, name)).map_or(1.0, |(_, _, k)| *k);
    cal.insert("shadows_tint".into(), json!(t.clamp(-100.0, 100.0) * k));
}

/// Parse a point curve stored as an `rdf:Seq` of `"x, y"` strings in 0..255.
fn curve(props: &Props, k: &str) -> Option<Value> {
    let items = props.get(k)?;
    let mut pts = Vec::new();
    for it in items {
        let (x, y) = it.split_once(',')?;
        // (`parse` reads "NaN" and "inf" too: a curve with such a point is not a curve)
        let (x, y) = (parse_num(x)?, parse_num(y)?);
        pts.push(json!({"x": (x / 255.0).clamp(0.0, 1.0), "y": (y / 255.0).clamp(0.0, 1.0)}));
    }
    if pts.len() < 2 {
        return None;
    }
    note(k);
    // A straight 0,0 → 255,255 line is the identity: store it as "no curve".
    let identity = pts.len() == 2 && items.iter().all(|it| it.split(',').map(|v| v.trim()).collect::<Vec<_>>().windows(2).all(|w| w[0] == w[1]));
    Some(if identity { json!([]) } else { Value::Array(pts) })
}

/// A Point Color sample (hue in radians, HSV saturation, linear luminance, as `crs:PointColors` writes them) as an
/// OkLCh colour `(L, chroma, hue in degrees)`: the HSV colour on linear Rec. 2020's primaries, scaled to the luminance.
/// That is where Lightroom's exports put it (a sample at hue 30, 60 and 220 selects most the pixels whose hue on
/// those primaries is 30, 61 and 224; on sRGB's they are at 22, 60 and 216, on ProPhoto's at 36, 67 and 230:
/// `docs/lightroom-preset-fit.md`, 2026-11-23).
fn point_sample(hue: f64, sat: f64, y: f64) -> (f64, f64, f64) {
    use lightcraft_color::perceptual::{hsv_to_rgb, lab_to_lch, oklab_from_2020};
    let base = hsv_to_rgb(hue.to_degrees().rem_euclid(360.0) as f32, sat.clamp(0.0, 1.0) as f32, 1.0);
    let k = y.clamp(0.0, 1.0) as f32 / lightcraft_color::luminance_2020(base).max(1e-6);
    let [l, c, h] = lab_to_lch(oklab_from_2020(base.map(|v| v * k)));
    (f64::from(l), f64::from(c), f64::from(h).to_degrees().rem_euclid(360.0))
}

/// `crs:PointColors`: up to eight samples, each 19 numbers: the sample (hue in radians, saturation, linear
/// luminance), its hue, saturation and luminance shifts (−1..1), the overall range (0..1) and the hue, saturation and
/// luminance range curves (four points each, left at their defaults here). A slot without a sample is four −1s.
fn point_colors(props: &Props) -> Option<Value> {
    let samples: Vec<Value> = props
        .get("crs:PointColors")?
        .iter()
        .filter_map(|item| {
            let v: Vec<f64> = item.split(',').filter_map(|n| n.trim().parse::<f64>().ok().filter(|x| x.is_finite())).collect();
            if v.len() < 19 || v[0] < 0.0 {
                return None;
            }
            let (lum, chroma, hue) = point_sample(v[0], v[1], v[2]);
            let slider = |x: f64| (x * 100.0).clamp(-100.0, 100.0);
            Some(json!({
                "lum": lum, "chroma": chroma, "hue": hue,
                "hue_shift": slider(v[3]), "sat_shift": slider(v[4]), "lum_shift": slider(v[5]),
                "variance": 0.0, "range": (v[6] * 100.0).clamp(0.0, 100.0),
                "hue_range": 50.0, "sat_range": 50.0, "lum_range": 50.0
            }))
        })
        .take(lightcraft_develop::MAX_POINT_COLORS)
        .collect();
    // a packet of another layout stays in the report of what was not applied
    (!samples.is_empty()).then(|| {
        note("crs:PointColors");
        Value::Array(samples)
    })
}

/// Map the `crs:` fields of an XMP packet to a partial develop-settings JSON object.
///
/// `target` decides how the white balance is read (see [`Target`]).
#[allow(clippy::cognitive_complexity)] // fork code that predates the lint; split it when it is next reworked
pub fn to_partial(props: &Props, target: Target) -> Value {
    map_settings(props, target, |_| {})
}

// Register writable paths even when the packet leaves them out.
fn map_settings(props: &Props, target: Target, can: impl Fn(&str)) -> Value {
    let mut out = Value::Object(Map::new());
    let o = &mut out;
    let n = |o: &mut Value, crs: &str, path: &str| {
        can(path);
        let k = format!("crs:{crs}");
        if let Some(v) = num(props, &k) {
            put(o, path, json!(v));
            mapped(&k, path);
        }
    };
    // Lightroom renders with the Light sliders of the photo's process version and ignores the other
    // set, which newer versions store too (the `…2012` ones at 0 on an older-process photo, the
    // older ones a photo had before it moved to 2012). An explicit process version decides (2012
    // is 6.6 and later); a packet without one, such as a preset, is older when it has no `…2012`
    // fields.
    let pv2012 = props.keys().any(|k| k.ends_with("2012"));
    let older = num(props, "crs:ProcessVersion").map_or(!pv2012, |v| v < 6.6);
    let raw = matches!(target, Target::RawAbsolute | Target::RawRelative);
    // ---- the sliders that are ours as they are
    for (crs, path) in sliders() {
        // An older process version's raw sharpening default (25) is an untouched photo's, like its
        // tone sliders' defaults below: the photo keeps our own raw default. (Rendered files defaulted
        // to 0 there, and 25 under the 2012 process is a choice: both are read as written.)
        if older && (crs.ends_with("2012") || (raw && crs == "Sharpness" && num(props, "crs:Sharpness") == Some(25.0))) {
            // what Lightroom ignores is still read, so it isn't reported as unmapped
            can(&path);
            num(props, &format!("crs:{crs}"));
        } else {
            n(o, &crs, &path);
        }
    }
    // Lightroom's Light panel "HDR" button
    can("hdr.enabled");
    if let Some(on) = boolean(props, "crs:HDREditMode") {
        put(o, "hdr.enabled", json!(on));
        mapped("crs:HDREditMode", "hdr.enabled");
    }
    // older process versions (most `.lrtemplate` presets): approximate the 2012 sliders from the
    // earlier ones, relative to their defaults (contrast 25, blacks 5, brightness 50)
    let old = |o: &mut Value, crs: &str, path: &str, f: &dyn Fn(f64) -> f64| {
        can(path);
        let k = format!("crs:{crs}");
        if let Some(v) = num(props, &k)
            && older
        {
            put(o, path, json!(f(v).clamp(-100.0, 100.0)));
            mapped(&k, path);
        }
    };
    old(o, "Exposure", "light.exposure", &|v| v);
    old(o, "Contrast", "light.contrast", &|v| v - 25.0);
    old(o, "HighlightRecovery", "light.highlights", &|v| -v);
    old(o, "FillLight", "light.shadows", &|v| v);
    old(o, "Shadows", "light.blacks", &|v| -(v - 5.0) * 4.0);
    old(o, "Brightness", "light.whites", &|v| (v - 50.0) * 0.6);
    // ---- Presence
    old(o, "Clarity", "effects.clarity", &|v| v);

    // ---- White balance
    ["wb.mode", "wb.temp", "wb.tint", "wb.scale"].into_iter().for_each(&can);
    let mode = first(props, "crs:WhiteBalance").map(|m| match m.to_ascii_lowercase().replace(' ', "").as_str() {
        "asshot" => "asShot",
        "auto" => "auto",
        "daylight" => "daylight",
        "cloudy" => "cloudy",
        "shade" => "shade",
        "tungsten" => "tungsten",
        "fluorescent" => "fluorescent",
        "flash" => "flash",
        _ => "custom",
    });
    let abs = num(props, "crs:Temperature").map(|t| (t, num(props, "crs:Tint")));
    let rel = num(props, "crs:IncrementalTemperature")
        .or(num(props, "crs:IncrementalTint").map(|_| 0.0))
        .map(|t| (rel_to_kelvin(t), num(props, "crs:IncrementalTint")));
    // A Kelvin value for something we develop relative to its as-shot look: the other app's
    // as-shot white (`AsShotTemperature` / `AsShotTint`, written next to the edit) is the
    // reference, so the edit is the same mired shift from ours (issue #510).
    let shifted = || {
        let (t, tint) = abs?;
        let as_shot = num(props, "crs:AsShotTemperature").filter(|k| *k > 0.0)?;
        if t <= 0.0 {
            return None;
        }
        let r = (1e6 / as_shot - 1e6 / t) / 0.8;
        let tint = tint.map(|v| v - num(props, "crs:AsShotTint").unwrap_or(0.0));
        Some((mired_to_kelvin(r), tint))
    };
    let wb = match target {
        Target::RawAbsolute => abs,
        Target::Any => abs.or(rel),
        Target::Rendered => rel.or_else(shifted).or(abs),
        Target::RawRelative => rel.or_else(shifted),
    };
    let wb_keys: &[&str] =
        if wb.is_some() && wb == rel { &["crs:IncrementalTemperature", "crs:IncrementalTint"] } else { &["crs:Temperature", "crs:Tint"] };
    match (mode, wb) {
        (Some(m), _) if m != "custom" => {
            put(o, "wb.mode", json!(m));
            mapped("crs:WhiteBalance", "wb.mode");
        }
        (m, Some((t, tint))) => {
            put(o, "wb.mode", json!(m.unwrap_or("custom")));
            put(o, "wb.temp", json!(t));
            mapped("crs:WhiteBalance", "wb.mode");
            mapped(wb_keys[0], "wb.temp");
            if let Some(tint) = tint {
                put(o, "wb.tint", json!(tint));
                mapped(wb_keys[1], "wb.tint");
            }
            // Kelvin as the other app wrote it: say so, so the value stays Kelvin on a raw with that scale (a
            // preset's Kelvin is read as the relative scale on the files that have only that, as before)
            if wb == abs && matches!(target, Target::RawAbsolute | Target::Any) {
                put(o, "wb.scale", json!("kelvin"));
                // (a marker of the JSON only, never stored in the settings: Lightroom's Kelvin, which
                // [`lightroom_white_to_dial`] converts where the body's own scale differs)
                put(o, "wb.lightroom", json!(true));
            }
        }
        // a custom Kelvin with nothing to shift it from: read on the relative scale it would be a
        // large colour shift (ΔE 22 against Lightroom's export on the photos of issue #510), so
        // the photo stays As Shot (ΔE 12 there) and the report says so
        (_, None) if target == Target::RawRelative && abs.is_some() => {
            put(o, "wb.mode", json!("asShot"));
            skipped(
                &["crs:WhiteBalance", "crs:Temperature", "crs:Tint"],
                "Temperature, Tint (custom white balance without AsShotTemperature: kept As Shot)",
            );
        }
        (Some(m), None) => {
            put(o, "wb.mode", json!(m));
            mapped("crs:WhiteBalance", "wb.mode");
        }
        (None, None) => {}
    }

    // ---- Treatment + B&W mix
    can("treatment");
    if let Some(bw) = boolean(props, "crs:ConvertToGrayscale") {
        put(o, "treatment", json!(if bw { "bw" } else { "color" }));
        mapped("crs:ConvertToGrayscale", "treatment");
    }

    // ---- Tone curve: parametric regions + point curves
    ["curve.master", "curve.red", "curve.green", "curve.blue"].into_iter().for_each(&can);
    // Under the older process versions an untouched raw's curve is the one named "Medium
    // Contrast", as Contrast 25, Blacks 5 and Brightness 50 are its sliders' defaults (read
    // relative to them above): it is no edit, and our rendering has its own base contrast, so it
    // is not applied. A changed curve is named otherwise ("Custom", "Strong Contrast"). A rendered
    // file's default was "Linear", so there, as in a preset, "Medium Contrast" is a choice.
    let old_default_curve = raw && first(props, "crs:ToneCurveName").is_some_and(|n| n.eq_ignore_ascii_case("Medium Contrast"));
    if let Some(c) = curve(props, "crs:ToneCurve").filter(|c| c.as_array().is_some_and(|a| !a.is_empty())) {
        // the older single curve, used when no 2012 curve is present
        if !props.contains_key("crs:ToneCurvePV2012") && !old_default_curve {
            put(o, "curve.master", c);
            mapped("crs:ToneCurve", "curve.master");
        }
    }
    // Lightroom Classic reads the red / green / blue curves only when the packet holds the master
    // 2012 curve and all three channel curves (as its own packets always do): a packet missing any
    // of them imports without channel curves (master + red, master + red + green, or red / green /
    // blue without the master all leave the photo's channels unchanged there)
    if let Some(c) = curve(props, "crs:ToneCurvePV2012") {
        put(o, "curve.master", c);
        mapped("crs:ToneCurvePV2012", "curve.master");
        let channels = [("ToneCurvePV2012Red", "red"), ("ToneCurvePV2012Green", "green"), ("ToneCurvePV2012Blue", "blue")]
            .map(|(crs, ch)| (curve(props, &format!("crs:{crs}")), crs, ch));
        if channels.iter().all(|(c, ..)| c.is_some()) {
            for (c, crs, ch) in channels {
                if let Some(c) = c {
                    let path = format!("curve.{ch}");
                    put(o, &path, c);
                    mapped(&format!("crs:{crs}"), &path);
                }
            }
        }
    }

    can("point_colors");
    if let Some(points) = point_colors(props) {
        put(o, "point_colors", points);
        mapped("crs:PointColors", "point_colors");
    }

    // ---- Color grading (split toning fields are shared with the older split-toning panel)
    // A file with split toning and no Blending is from the older Split Toning panel, which Lightroom draws as
    // Blending 100: its export of a sidecar with only a shadows tint is pixel for pixel its export of the same sidecar
    // with `ColorGradeBlending="100"` (six cameras). Our own default is Lightroom's for new edits, 50.
    let toned = |k: &str| num(props, k).is_some_and(|v| v != 0.0);
    if num(props, "crs:ColorGradeBlending").is_none() && (toned("crs:SplitToningShadowSaturation") || toned("crs:SplitToningHighlightSaturation")) {
        put(o, "grading.blending", json!(100.0));
    }

    // ---- Effects: post-crop vignette + grain
    can("vignette.style");
    if let Some(st) = num(props, "crs:PostCropVignetteStyle") {
        let style = VIGNETTE_STYLES.iter().find(|(n, _)| *n == st as i64).map_or("highlightPriority", |(_, style)| style);
        put(o, "vignette.style", json!(style));
        mapped("crs:PostCropVignetteStyle", "vignette.style");
    }

    // ---- Optics (manual corrections; lens profiles are ours, only the switch carries over).
    // Our profile corrections are the file's own (DNG-embedded) ones, which Lightroom applies
    // whatever its "Enable Profile Corrections" box says [inferred]: so only an enabling switch
    // carries over, and `LensProfileEnable=0` (the default in most presets) leaves ours as it is.
    ["optics.lens_profile", "optics.remove_ca"].into_iter().for_each(&can);
    if boolean(props, "crs:LensProfileEnable") == Some(true) {
        put(o, "optics.lens_profile", json!(true));
        mapped("crs:LensProfileEnable", "optics.lens_profile");
    }
    if let Some(b) = boolean(props, "crs:AutoLateralCA") {
        put(o, "optics.remove_ca", json!(b));
        mapped("crs:AutoLateralCA", "optics.remove_ca");
    }

    // ---- Profile: Apple ProRAW's local tone mapping (`ProfileGainTableMap`, 0..100). Lightroom's "Apple ProRaw" look
    // sets it to 100 (its `Parameters`, scaled by the look's `Amount`); a look without it, or a packet that says 0,
    // renders the file without the map. We only have it on or off.
    can("profile.camera_local_tone");
    let own = num(props, "crs:ProfileGainTableMap");
    let map = own.or_else(|| {
        let look = num(props, "crs:Look/crs:Parameters/crs:ProfileGainTableMap")?;
        Some(look * num(props, "crs:Look/crs:Amount").unwrap_or(1.0).clamp(0.0, 1.0))
    });
    if let Some(amount) = map {
        put(o, "profile.camera_local_tone", json!(amount > 0.0));
        mapped(if own.is_some() { "crs:ProfileGainTableMap" } else { "crs:Look" }, "profile.camera_local_tone");
    }

    // ---- Calibration
    if o.pointer("/calibration/shadows_tint").and_then(Value::as_f64).is_some_and(|t| t != 0.0) {
        // (a marker of the JSON only, as `wb.lightroom`: Lightroom's strength, which [`lightroom_shadow_tint_to_slider`]
        // scales for the photo's body)
        put(o, "calibration.lightroom", json!(true));
    }

    // ---- Geometry
    can("geometry.upright");
    can("geometry.upright_transform");
    if let Some(u) = num(props, "crs:PerspectiveUpright") {
        put(o, "geometry.upright", json!(upright_mode(u).unwrap_or(Upright::Off)));
        mapped("crs:PerspectiveUpright", "geometry.upright");
        // a stated mode never keeps a transform solved for another one: it is solved again for this
        // photo, unless the photo's frame is known and Lightroom's own saved matrix is placed
        // ([`saved_upright`], [`crate::sidecar::SidecarData::set_frame`])
        put(o, "geometry.upright_transform", Value::Null);
    }

    can("crop.geometry");
    crop(props, o);
    out
}

pub(crate) const CROP_FIELDS: [&str; 5] = ["crs:CropLeft", "crs:CropTop", "crs:CropRight", "crs:CropBottom", "crs:CropAngle"];

/// The crop fields of `to_partial`: normalized edges of the unrotated image plus the straighten angle.
fn crop(props: &Props, o: &mut Value) {
    // Catalogs and some sidecars omit HasCrop: a valid crop edge or angle still supplies a crop, and a
    // missing edge is the frame's own edge (the rule catalog import has always used).
    // The full-frame rectangle with angle zero is already our identity (no crop).
    // Validate before marking fields read or applying defaults. A supplied invalid value (including
    // Lightroom's deferred sentinel) must not replace an existing crop, even with HasCrop=True.
    let crop = CROP_FIELDS.map(|k| props.get(k).and_then(|v| v.first()).and_then(|s| parse_num(s)));
    let valid_crop = CROP_FIELDS.iter().zip(crop).all(|(k, v)| !props.contains_key(*k) || v.is_some());
    let stated = boolean(props, "crs:HasCrop");
    match stated.or_else(|| crop.iter().any(Option::is_some).then_some(true)) {
        Some(true) if valid_crop => {
            let [l, t, r, b, angle] = crop;
            let (l, t, r, b) = (
                l.unwrap_or(0.0).clamp(0.0, 1.0),
                t.unwrap_or(0.0).clamp(0.0, 1.0),
                r.unwrap_or(1.0).clamp(0.0, 1.0),
                b.unwrap_or(1.0).clamp(0.0, 1.0),
            );
            // other tools write the cropped result's output dimensions beside the crop; the
            // edges carry the rect, so these are consumed with it and their values ignored
            note("crs:CropHeight");
            note("crs:CropWidth");
            if r > l && b > t {
                for k in CROP_FIELDS {
                    note(k);
                }
                let angle = angle.unwrap_or(0.0).clamp(-45.0, 45.0);
                // without HasCrop, the full frame at angle zero states no crop: merged into a photo, it keeps that photo's crop
                if stated.is_some() || (l, t, r, b, angle) != (0.0, 0.0, 1.0, 1.0, 0.0) {
                    put(o, "crop.geometry", json!({"rect": {"x0": l, "y0": t, "x1": r, "y1": b}, "angle": angle}));
                    for k in CROP_FIELDS.into_iter().chain(stated.map(|_| "crs:HasCrop")) {
                        mapped(k, "crop.geometry");
                    }
                }
            }
        }
        Some(false) => {
            // "no crop": the edges Lightroom keeps writing beside it are read, not lost adjustments
            for k in ["Left", "Top", "Right", "Bottom", "Angle"] {
                note(&format!("crs:Crop{k}"));
            }
            put(o, "crop.geometry", json!({"rect": {"x0": 0.0, "y0": 0.0, "x1": 1.0, "y1": 1.0}, "angle": 0.0}));
            mapped("crs:HasCrop", "crop.geometry");
        }
        _ => {}
    }
}

/// [`to_partial`], plus the adjustments in the packet it could not carry over (field names
/// without the `crs:` prefix, grouped: `CameraProfile`, `Look`, `MaskGroupBasedCorrections`…).
///
/// With `values` (the packet's structured properties), local corrections become masks too
/// ([`crate::crs_masks`]; radial masks fitted to `aspect` = width / height); components that
/// can't be carried over are reported as `Mask: <kind>`.
pub fn to_partial_report(props: &Props, values: Option<&crate::crs_masks::Values>, target: Target, aspect: f64) -> (Value, Vec<String>) {
    let (out, unmapped, _) = traced(props, values, target, aspect);
    (out, unmapped)
}

/// [`to_partial_report`], with the [`Trace`] of what went where.
fn traced(props: &Props, values: Option<&crate::crs_masks::Values>, target: Target, aspect: f64) -> (Value, Vec<String>, Trace) {
    TRACE.with(|t| *t.borrow_mut() = Some(Trace::default()));
    let mut out = to_partial(props, target);
    let mut t = TRACE.with(|t| t.borrow_mut().take()).unwrap_or_default();
    let mut mask_skips: Vec<String> = t.skipped.iter().map(|(what, _)| what.clone()).collect();
    if let Some(values) = values {
        let (masks, skipped) = crate::crs_masks::masks(values, aspect);
        let has = |containers: &[&str]| values.keys().any(|k| containers.contains(&k.as_str()));
        if !masks.is_empty() {
            put(&mut out, "masks", Value::Array(masks));
            crate::crs_masks::CONTAINERS.iter().for_each(|c| t.mapped.entry(c.to_string()).or_default().push("masks".into()));
        }
        if has(&crate::crs_masks::CONTAINERS) {
            t.read.extend(crate::crs_masks::CONTAINERS.iter().map(|c| c.to_string()));
            mask_skips.extend(skipped.into_iter().map(|k| format!("Mask: {k}")));
        }
        let (spots, skipped) = crate::crs_masks::spots(values, aspect);
        if !spots.is_empty() {
            put(&mut out, "spots", Value::Array(spots));
            crate::crs_masks::SPOT_CONTAINERS.iter().for_each(|c| t.mapped.entry(c.to_string()).or_default().push("spots".into()));
        }
        if has(&crate::crs_masks::SPOT_CONTAINERS) {
            t.read.extend(crate::crs_masks::SPOT_CONTAINERS.iter().map(|c| c.to_string()));
            mask_skips.extend(skipped.into_iter().map(|k| format!("Spot: {k}")));
        }
    }
    let mut unmapped: Vec<String> = props
        .keys()
        .filter(|k| k.starts_with("crs:"))
        .map(|k| k.split('/').next().unwrap_or(k))
        .filter(|k| !NON_ADJUSTMENT.contains(k) && !t.read.contains(*k))
        .map(|k| k.trim_start_matches("crs:").to_string())
        .filter(|k| quiet(props, k).is_none())
        .collect();
    unmapped.dedup();
    unmapped.extend(mask_skips);
    (out, unmapped, t)
}

/// Why field `k` (without `crs:`) is no adjustment of its own, when it is one of those: it only switches a panel on or
/// off or names things, or it is a Point Color list of empty slots (-1), or names one of Lightroom's default profiles.
fn quiet(props: &Props, k: &str) -> Option<&'static str> {
    let value_is = |k: &str, f: &dyn Fn(&[String]) -> bool| props.get(&format!("crs:{k}")).is_some_and(|v| f(v));
    let empty_points = |v: &[String]| v.iter().all(|s| s.split(',').all(|n| n.trim().parse::<f64>().is_ok_and(|x| x == -1.0) || n.trim().is_empty()));
    // a profile or look that only names one of Lightroom's default profiles
    let names_default_profile = |k: &str| props.get(k).and_then(|v| v.first()).is_some_and(|n| is_default_profile(n));
    // `Upright*` is Upright's analysis record (version, saved matrices, centre, focal length, guides): placed or
    // reported by the photo import's `uprightGeometry` diagnostic, never an adjustment of its own
    if k.starts_with("Enable") {
        Some("panelSwitch")
    } else if k.starts_with("Upright") {
        Some("analysis")
    } else if k.starts_with("ToneCurveName") {
        Some("bookkeeping")
    } else if matches!(k, "AutoTone" | "AutoGrayscaleMix" | "AutoBrightness" | "AutoContrast" | "AutoExposure" | "AutoShadows") {
        // (the auto adjustments' result already lives in the tonal fields beside them)
        Some("auto")
    } else if (k == "CameraProfile" && names_default_profile("crs:CameraProfile")) || (k == "Look" && names_default_profile("crs:Look/crs:Name")) {
        Some("defaultProfile")
    } else if (k == "PointColors" && value_is(k, &empty_points))
        // the lens profile's strengths, written at their default (100 %) next to every
        // profile; Lightroom writes no CA scale at all in a real sidecar set, so its
        // default comes from the same strength family
        || (matches!(k, "LensProfileDistortionScale" | "LensProfileVignettingScale" | "LensProfileChromaticAberrationScale")
            && value_is(k, &|v| v.iter().all(|s| s.trim() == "100")))
    {
        Some("unused")
    } else {
        None
    }
}

/// What became of one field of an XMP packet ([`fields`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum FieldStatus {
    /// Carried over to LightCraft's settings.
    Applied,
    /// An adjustment LightCraft does not carry over.
    NotApplied,
    /// Not an adjustment: bookkeeping, a panel switch, a value another field sets.
    Info,
}

/// One field of an XMP packet and what reading it does ([`fields`]).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Field {
    /// The field as the packet names it, without `crs:` (`Exposure2012`); `Mask` or `Spot` for a part of a local
    /// correction that is not carried over.
    pub field: String,
    /// Its value as written; for a list or structure its name, if it has one (a profile's).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// How many items a list holds (curve points, masks).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    /// The panel it belongs to, as the edit panels name it (`Light`, `Tone Curve`; `Other` when unknown).
    pub section: &'static str,
    pub status: FieldStatus,
    /// The settings an applied field sets.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<Setting>,
    /// Why it is not applied, or only information: `profile`, `mask`, `spot`, `whiteBalance`, `unsupported`;
    /// `bookkeeping`, `panelSwitch`, `analysis`, `auto`, `defaultProfile`, `unused`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// The specifics of the reason: the profile's name, the mask's kind, what was kept instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// An applied field that changes nothing: every setting it sets is left at LightCraft's default.
    pub default: bool,
}

/// A LightCraft setting, by its path in the settings (`light.exposure`) and the name the edit panels give it
/// (`Exposure`; empty when it has none).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Setting {
    pub path: String,
    pub label: &'static str,
}

impl Setting {
    pub fn new(path: &str) -> Setting {
        Setting { path: path.to_string(), label: setting_label(path) }
    }
}

/// The name the edit panels give the setting at `path` in the settings JSON (`light.exposure` → `Exposure`), empty
/// when it has none.
pub fn setting_label(path: &str) -> &'static str {
    // settings that are no slider
    const NAMED: &[(&str, &str)] = &[
        ("wb.mode", "White Balance"),
        ("treatment", "Treatment"),
        ("hdr.enabled", "HDR"),
        ("curve.master", "Point Curve"),
        ("curve.red", "Red Channel"),
        ("curve.green", "Green Channel"),
        ("curve.blue", "Blue Channel"),
        ("point_colors", "Point Color"),
        ("vignette.style", "Style"),
        ("glow.style", "Style"),
        ("film.frame", "Frame"),
        ("film.frame_tone", "Tone"),
        ("film.markings", "Edge Markings"),
        ("film.vary", "Vary per Photo"),
        ("film.layers", "Film Effects"),
        ("optics.lens_profile", "Lens Profile Corrections"),
        ("optics.remove_ca", "Remove Chromatic Aberration"),
        ("profile.camera_local_tone", "Local Tone Mapping"),
        ("geometry.upright", "Upright"),
        ("crop.geometry", "Crop"),
        ("masks", "Masks"),
        ("spots", "Remove"),
        ("deblur", "Deblur"),
    ];
    if let Some((_, label)) = NAMED.iter().find(|(p, _)| *p == path) {
        return label;
    }
    // a slider: its control id is the path in lower camel case (`detail.sharpen_amount` → `detail.sharpenAmount`),
    // but for the B&W mixer (`bw.red`) and the defringe amounts (`optics.defringePurple`)
    let upper = |w: &str| {
        let mut c = w.chars();
        c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
    };
    let camel: Vec<String> =
        path.split('.').map(|seg| seg.split('_').enumerate().map(|(i, w)| if i == 0 { w.to_string() } else { upper(w) }).collect()).collect();
    let id = camel.join(".");
    let id = id.strip_prefix("bwMix.").map_or(id.clone(), |band| format!("bw.{band}"));
    let id = if id.starts_with("optics.defringe") { id.trim_end_matches("Amount").to_string() } else { id };
    lightcraft_develop::controls::find(&id).map_or("", |c| c.label)
}

/// The panel a `crs:` field (without the prefix) belongs to, by its name.
pub fn section_of(field: &str) -> &'static str {
    // first match wins: the longer names of a family come before the shorter ones
    const SECTIONS: &[(&str, &str)] = &[
        ("WhiteBalance", "White Balance"),
        ("Temperature", "White Balance"),
        ("Tint", "White Balance"),
        ("IncrementalT", "White Balance"),
        ("AsShot", "White Balance"),
        ("ShadowTint", "Calibration"),
        ("SplitToning", "Color Grading"),
        ("ColorGrade", "Color Grading"),
        ("Parametric", "Tone Curve"),
        ("ToneCurve", "Tone Curve"),
        ("CurveRefine", "Tone Curve"),
        ("HDR", "Light"),
        ("Exposure", "Light"),
        ("Contrast", "Light"),
        ("Highlight", "Light"),
        ("Shadows", "Light"),
        ("Whites", "Light"),
        ("Blacks", "Light"),
        ("Brightness", "Light"),
        ("FillLight", "Light"),
        ("AutoTone", "Light"),
        ("Texture", "Effects"),
        ("Clarity", "Effects"),
        ("Dehaze", "Effects"),
        ("HueAdjustment", "Color Mixer"),
        ("SaturationAdjustment", "Color Mixer"),
        ("LuminanceAdjustment", "Color Mixer"),
        ("Vibrance", "Color"),
        ("Saturation", "Color"),
        ("ConvertToGrayscale", "Color"),
        ("GrayMixer", "B&W Mixer"),
        ("AutoGrayscaleMix", "B&W Mixer"),
        ("PointColors", "Point Color"),
        ("PostCropVignette", "Vignette"),
        ("Grain", "Grain"),
        ("Sharp", "Detail"),
        ("LuminanceSmoothing", "Detail"),
        ("LuminanceNoise", "Detail"),
        ("ColorNoise", "Detail"),
        ("Enhance", "Detail"),
        ("Lens", "Optics"),
        ("Vignette", "Optics"),
        ("Defringe", "Optics"),
        ("AutoLateralCA", "Optics"),
        ("ChromaticAberration", "Optics"),
        ("CameraProfile", "Profile"),
        ("Look", "Profile"),
        ("Profile", "Profile"),
        ("RedHue", "Calibration"),
        ("RedSaturation", "Calibration"),
        ("GreenHue", "Calibration"),
        ("GreenSaturation", "Calibration"),
        ("BlueHue", "Calibration"),
        ("BlueSaturation", "Calibration"),
        ("Perspective", "Geometry"),
        ("Upright", "Geometry"),
        ("Crop", "Crop"),
        ("HasCrop", "Crop"),
        ("MaskGroup", "Masks"),
        ("GradientBased", "Masks"),
        ("CircularGradient", "Masks"),
        ("PaintBased", "Masks"),
        ("Mask", "Masks"),
        ("Retouch", "Remove"),
        ("Spot", "Remove"),
    ];
    SECTIONS.iter().find(|(prefix, _)| field.starts_with(prefix)).map_or("Other", |(_, s)| s)
}

/// Every `crs:` field of a packet (one row per top-level property, in the packet's order of names) and what reading it
/// for `target` does: carried over to which settings, left out and why, or only information; then the parts of local
/// corrections that are left out. `partial` is what [`to_partial_report`] gives for the same packet.
pub fn fields(props: &Props, values: Option<&crate::crs_masks::Values>, target: Target, aspect: f64) -> (Value, Vec<Field>) {
    let (partial, unmapped, t) = traced(props, values, target, aspect);
    let defaults = serde_json::to_value(lightcraft_develop::DevelopSettings::default()).unwrap_or_default();
    let at = |v: &Value, path: &str| v.pointer(&format!("/{}", path.replace('.', "/"))).cloned();
    let mut rows = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for key in props.keys().filter(|k| k.starts_with("crs:")).map(|k| k.split('/').next().unwrap_or(k)) {
        if !seen.insert(key) {
            continue;
        }
        let field = key.trim_start_matches("crs:").to_string();
        let exact = props.get(key);
        let (value, count) = match values.and_then(|v| v.get(key)) {
            Some(lightcraft_meta::XmpValue::Array(items)) => (None, Some(items.len())),
            // a structure (a look): its name
            Some(lightcraft_meta::XmpValue::Struct(_)) => (props.get(&format!("{key}/crs:Name")).and_then(|v| v.first()).cloned(), None),
            _ => (exact.filter(|v| v.len() == 1).and_then(|v| v.first()).cloned(), exact.map(Vec::len).filter(|n| *n > 1)),
        };
        let mut row =
            Field { field, value, count, section: "", status: FieldStatus::Info, to: Vec::new(), reason: None, detail: None, default: false };
        row.section = section_of(&row.field);
        if let Some(paths) = t.mapped.get(key) {
            row.status = FieldStatus::Applied;
            let mut paths = paths.clone();
            paths.dedup();
            row.default = paths.iter().all(|p| at(&partial, p) == at(&defaults, p));
            row.to = paths.iter().map(|p| Setting::new(p)).collect();
        } else if let Some((what, _)) = t.skipped.iter().find(|(_, keys)| keys.iter().any(|k| k == key)) {
            (row.status, row.reason, row.detail) = (FieldStatus::NotApplied, Some("whiteBalance"), Some(what.clone()));
        } else if NON_ADJUSTMENT.contains(&key) {
            row.reason = Some("bookkeeping");
        } else if let Some(why) = quiet(props, &row.field) {
            row.reason = Some(why);
        } else if unmapped.contains(&row.field) {
            row.status = FieldStatus::NotApplied;
            row.reason = Some(if matches!(row.field.as_str(), "CameraProfile" | "Look") { "profile" } else { "unsupported" });
            row.detail = (row.reason == Some("profile")).then(|| row.value.clone()).flatten();
        } else {
            // read, and nothing set from it: another field sets that setting, or it is superseded (an older process
            // version's slider next to the 2012 one)
            row.reason = Some("unused");
        }
        rows.push(row);
    }
    for part in &unmapped {
        let (field, reason, section, kind) = if let Some(kind) = part.strip_prefix("Mask: ") {
            ("Mask", "mask", "Masks", kind)
        } else if let Some(kind) = part.strip_prefix("Spot: ") {
            ("Spot", "spot", "Remove", kind)
        } else {
            continue;
        };
        rows.push(Field {
            field: field.into(),
            value: None,
            count: None,
            section,
            status: FieldStatus::NotApplied,
            to: Vec::new(),
            reason: Some(reason),
            detail: Some(kind.to_string()),
            default: false,
        });
    }
    (partial, rows)
}

/// The selected camera profile name from an XMP packet. The name is metadata only: it does not
/// identify or carry the profile's rendering data.
pub fn camera_profile_name(props: &Props) -> Option<&str> {
    first(props, "crs:CameraProfile")
}

/// Whether an XMP packet contains a saved Lightroom Upright matrix (usable or not: see
/// [`saved_upright`]).
pub fn has_saved_upright_transform(props: &Props) -> bool {
    props.keys().any(|key| {
        key.strip_prefix("crs:").is_some_and(|name| {
            name.starts_with("UprightTransform_") && props.get(key).is_some_and(|values| values.iter().any(|v| !v.trim().is_empty()))
        })
    })
}

/// The Upright mode a `crs:PerspectiveUpright` value names: 0 Off, 1 Auto, 2 Full, 3 Level,
/// 4 Vertical, 5 Guided (issue #205: the matrix saved for each value has that mode's shape, and
/// ExifTool names the values the same way). `None` for anything else.
pub fn upright_mode(value: f64) -> Option<Upright> {
    if value.fract() != 0.0 {
        return None;
    }
    Some(match value as i64 {
        0 => Upright::Off,
        1 => Upright::Auto,
        2 => Upright::Full,
        3 => Upright::Level,
        4 => Upright::Vertical,
        5 => Upright::Guided,
        _ => return None,
    })
}

/// The Upright mode a packet selects (`crs:PerspectiveUpright`), if it names one.
pub fn selected_upright(props: &Props) -> Option<Upright> {
    num(props, "crs:PerspectiveUpright").and_then(upright_mode)
}

/// Whether a packet has Guided Upright guides (`crs:UprightFourSegments_<n>`, or a positive
/// `crs:UprightFourSegmentsCount`). LightCraft doesn't read them.
pub fn has_upright_guides(props: &Props) -> bool {
    let stated = |values: &Vec<String>| values.iter().any(|v| !v.trim().is_empty());
    props.iter().any(|(key, values)| {
        key.strip_prefix("crs:UprightFourSegments_").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) && stated(values)
    }) || num(props, "crs:UprightFourSegmentsCount").is_some_and(|n| n > 0.0)
}

/// The Upright geometry an import loses unless Lightroom's saved matrix is kept, by the mode the
/// packet selects: saved matrices for any mode but Off (an unreadable mode value is `Unknown`), and
/// Guided Upright's guides. `None`: nothing would be lost (Upright Off, or no Upright record).
pub fn upright_at_risk(props: &Props) -> Option<crate::import::ImportUprightMode> {
    use crate::import::ImportUprightMode as M;
    let (matrices, guides) = (has_saved_upright_transform(props), has_upright_guides(props));
    let stated = props.get("crs:PerspectiveUpright").is_some_and(|v| v.iter().any(|s| !s.trim().is_empty()));
    match selected_upright(props) {
        Some(Upright::Off) => None,
        None if !stated => None,
        None => (matrices || guides).then_some(M::Unknown),
        Some(Upright::Guided) => (matrices || guides).then_some(M::Guided),
        Some(Upright::Auto) => matrices.then_some(M::Auto),
        Some(Upright::Full) => matrices.then_some(M::Full),
        Some(Upright::Level) => matrices.then_some(M::Level),
        Some(Upright::Vertical) => matrices.then_some(M::Vertical),
    }
}

/// The `crs:UprightVersion` whose saved matrices were measured against Lightroom's exports (the
/// only one seen, in packets written by Camera Raw 15.0 to 17.2: Lightroom Classic 12 to 14 and
/// the Lightroom desktop app). Matrices of any other version are not read: their convention is
/// unknown.
pub const UPRIGHT_VERSION: u64 = 151_388_160;

/// Lightroom's saved Upright correction for the selected mode (`crs:UprightTransform_<value>`,
/// where value is `crs:PerspectiveUpright`).
///
/// The convention was measured, not assumed (issue #205; three Upright Auto exports of public raws,
/// one of them portrait and one cropped, matched to 0.5 px): a forward homography (uncorrected →
/// corrected, column vectors, `p' = M·p`) in coordinates normalized to the *stored* image (x / width,
/// y / height, origin top left, y down, before the EXIF orientation), applied before the crop, with
/// Lightroom's scale to fill the frame already in it. Guided Upright's slot holds no result (its
/// correction is solved from the guides when drawn), so Guided is never read from here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SavedUpright {
    pub mode: Upright,
    /// Row-major, scaled so the last element is 1.
    pub matrix: [f64; 9],
}

/// Largest magnitude accepted for an element of a saved matrix (normalized coordinates: a real
/// correction is of order 1).
const UPRIGHT_MAX_ELEMENT: f64 = 100.0;

/// The packet's saved Upright correction for its selected mode, when LightCraft can apply it: a
/// mode with an automatic result (Auto, Full, Level, Vertical), [`UPRIGHT_VERSION`], a
/// `crs:UprightTransformCount` that includes the mode's slot, and nine finite numbers that make a
/// sensible correction (no point of the photo at or beyond the horizon, no mirror, no collapse).
pub fn saved_upright(props: &Props) -> Option<SavedUpright> {
    // the slot is the mode's `crs:PerspectiveUpright` value; Off and Guided have no automatic result
    let mode = selected_upright(props)?;
    let slot = match mode {
        Upright::Auto => 1,
        Upright::Full => 2,
        Upright::Level => 3,
        Upright::Vertical => 4,
        Upright::Off | Upright::Guided => return None,
    };
    if first(props, "crs:UprightVersion")?.parse::<u64>().ok()? != UPRIGHT_VERSION {
        return None;
    }
    let count = first(props, "crs:UprightTransformCount")?.parse::<usize>().ok()?;
    if count <= slot {
        return None;
    }
    let matrix = parse_upright_matrix(first(props, &format!("crs:UprightTransform_{slot}"))?)?;
    Some(SavedUpright { mode, matrix })
}

/// Nine comma-separated numbers as a usable saved Upright matrix (see [`saved_upright`]).
fn parse_upright_matrix(text: &str) -> Option<[f64; 9]> {
    let mut m = [0.0; 9];
    let mut parts = text.split(',');
    for v in &mut m {
        *v = parts.next()?.trim().parse::<f64>().ok().filter(|x| x.is_finite())?;
    }
    if parts.next().is_some() || m[8].abs() < 1e-9 {
        return None;
    }
    let last = m[8];
    for v in &mut m {
        *v /= last;
    }
    if m.iter().any(|v| !v.is_finite() || v.abs() > UPRIGHT_MAX_ELEMENT) {
        return None;
    }
    // every point of the photo stays in front of the horizon (w is affine: its corners bound it)
    let w = |x: f64, y: f64| m[6] * x + m[7] * y + m[8];
    if [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)].iter().any(|&(x, y)| w(x, y) < 1e-3) {
        return None;
    }
    // with w > 0 there, the sign of the determinant is the sign of the local area: no mirror, no collapse
    let det = m[0] * (m[4] * m[8] - m[5] * m[7]) - m[1] * (m[3] * m[8] - m[5] * m[6]) + m[2] * (m[3] * m[7] - m[4] * m[6]);
    (det.is_finite() && det > 1e-6).then_some(m)
}

/// Normalized stored coordinates → normalized oriented coordinates, as a homography.
fn orientation_homography(orientation: Orientation) -> Homography {
    let at = |x: f64, y: f64| {
        let (u, v) = orientation.map(x, y, 1.0, 1.0);
        Point::new(u, v)
    };
    let (o, ex, ey) = (at(0.0, 0.0), at(1.0, 0.0), at(0.0, 1.0));
    Homography([ex.x - o.x, ey.x - o.x, o.x, ex.y - o.y, ey.y - o.y, o.y, 0.0, 0.0, 1.0])
}

/// Centred oriented coordinates (`(p − centre) / (long edge / 2)`) → normalized oriented
/// coordinates, for an oriented image of `ow × oh`.
fn centred_to_normalized(ow: f64, oh: f64) -> Homography {
    let l = ow.max(oh) / 2.0;
    Homography([l / ow, 0.0, 0.5, 0.0, l / oh, 0.5, 0.0, 0.0, 1.0])
}

/// A saved Upright correction in LightCraft's frame: the homography of
/// `Geometry::upright_transform` (lens-corrected → transformed, centred coordinates of the oriented
/// image). `orientation` turns the stored image, `stored_w × stored_h` (any unit; only the aspect
/// matters), into LightCraft's oriented image. `None` for a frame without a finite, positive size.
pub fn upright_in_frame(saved: &SavedUpright, orientation: Orientation, stored_w: f64, stored_h: f64) -> Option<Homography> {
    let a = centred_to_stored(orientation, stored_w, stored_h)?;
    normalized(a.inverse()?.mul(&Homography(saved.matrix)).mul(&a))
}

/// Centred coordinates of the oriented image → normalized coordinates of the stored image.
fn centred_to_stored(orientation: Orientation, stored_w: f64, stored_h: f64) -> Option<Homography> {
    if !(stored_w.is_finite() && stored_h.is_finite() && stored_w > 0.0 && stored_h > 0.0) {
        return None;
    }
    let (ow, oh) = if orientation.swaps_axes() { (stored_h, stored_w) } else { (stored_w, stored_h) };
    Some(orientation_homography(orientation).inverse()?.mul(&centred_to_normalized(ow, oh)))
}

/// `h` scaled so its last element is 1, when that leaves it finite.
fn normalized(h: Homography) -> Option<Homography> {
    let last = h.0[8];
    let h = Homography(h.0.map(|v| v / last));
    h.0.iter().all(|v| v.is_finite()).then_some(h)
}

/// Put a placed Upright correction ([`upright_in_frame`]) into a partial settings object.
pub fn put_upright_transform(partial: &mut Value, h: Homography) {
    put(partial, "geometry.upright_transform", json!(h));
}

/// Lightroom's crop in LightCraft's frame (Lightroom catalogs and, given the photo's frame, XMP
/// sidecars: [`crate::sidecar::SidecarData::set_frame`]). `crs` gives the crop's top-left (`CropLeft`, `CropTop`)
/// and bottom-right (`CropRight`, `CropBottom`) corners on the stored image (before orientation and
/// straightening), normalized to its size, plus a straighten angle that turns the other way to
/// LightCraft's. LightCraft's crop is a rectangle in the oriented image rotated by `angle` about its
/// centre, normalized to the oriented image's size, so the corners go through the orientation and
/// then the rotation; `stored_aspect` (width / height of the stored image) matters once the
/// rectangle turns. On a real catalog this reproduced the frame aspect of all 223 straightened crops
/// in Lightroom's exports within 1%.
pub fn crop_in_frame(partial: &mut Value, orientation: Orientation, stored_aspect: f64) {
    let Some(geometry) = partial.pointer_mut("/crop/geometry").and_then(Value::as_object_mut) else { return };
    let edge = |k: &str| geometry.get("rect").and_then(|r| r.get(k)).and_then(Value::as_f64);
    let (Some(x0), Some(y0), Some(x1), Some(y1)) = (edge("x0"), edge("y0"), edge("x1"), edge("y1")) else { return };
    let lightroom_angle = geometry.get("angle").and_then(Value::as_f64).unwrap_or(0.0);
    if orientation == Orientation::Normal && lightroom_angle == 0.0 {
        return;
    }
    let w = if stored_aspect.is_finite() && stored_aspect > 0.0 { stored_aspect } else { 1.0 };
    let (ow, oh) = if orientation.swaps_axes() { (1.0, w) } else { (w, 1.0) };
    // a mirror turns the straighten the other way too
    let angle = if orientation.to_parts().0 { lightroom_angle } else { -lightroom_angle };
    let to_rotated = Affine::rotate_about(angle.to_radians(), Point::new(ow / 2.0, oh / 2.0));
    let corner = |x: f64, y: f64| {
        let (u, v) = orientation.map(x * w, y, w, 1.0);
        to_rotated.apply(Point::new(u, v))
    };
    let r = Rect::from_points(corner(x0, y0), corner(x1, y1));
    geometry.insert("rect".into(), json!({"x0": r.x0 / ow, "y0": r.y0 / oh, "x1": r.x1 / ow, "y1": r.y1 / oh}));
    geometry.insert("angle".into(), json!(angle));
}

/// Read an XMP preset (`crs:` fields + `crs:Name` / `crs:Group`) into one of our presets.
/// Returns `None` when the packet has no adjustments we understand.
pub fn preset_from_xmp(xmp: &str, fallback_name: &str) -> Option<Preset> {
    let d = lightcraft_meta::parse_xmp(xmp).ok()?;
    let props = &d.properties;
    let mut settings = to_partial(props, Target::Any);
    if settings.as_object().is_none_or(Map::is_empty) {
        return None;
    }
    // (the crop's edges are on the stored image: each photo the preset is applied to turns them into its own frame,
    // `Session::lightroom_crop_to_frame`)
    if let Some(crop) = settings.get_mut("crop").and_then(Value::as_object_mut).filter(|c| c.contains_key("geometry")) {
        crop.insert("lightroom".into(), json!(true));
    }
    let name = first(props, "crs:Name").unwrap_or(fallback_name).to_string();
    let group = first(props, "crs:Group").unwrap_or("Imported Presets").to_string();
    let uuid = first(props, "crs:UUID").map(|u| u.to_ascii_lowercase());
    let id = format!("user.xmp.{}", uuid.unwrap_or_else(|| crate::presets::slug(&format!("{group}-{name}"))));
    Some(Preset { id, name, group, settings, favorite: false, builtin: false })
}

pub mod write;

/// Adobe's `crs:` namespace and our import decision for every field of it.
pub mod registry;

#[cfg(test)]
mod tests;
