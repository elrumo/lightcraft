//! Control specs: one table describes every numeric develop slider — id, label, section, range,
//! default, step, display precision and track style. The UI builds panels from it, MCP exposes it as
//! a schema, and `get`/`set` address settings by id (e.g. `light.exposure`, `mixer.red.hue`).
//!
//! Settings that come in lists (Point Color samples) are *indexed* controls: one template spec in
//! [`INDEXED`] (`pointColor.hueShift`) addresses every element as `pointColor.<i>.hueShift`.

use serde::{Deserialize, Serialize};

use crate::settings::{DevelopSettings, MaskShape};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Section {
    Light,
    Curve,
    Color,
    Mixer,
    BwMix,
    Grading,
    Effects,
    Vignette,
    Grain,
    Glow,
    Blur,
    /// Smooth over the whole photo (`smooth.*`).
    Smooth,
    Film,
    FilmLayer,
    /// A border round the photo (`border.*`).
    Border,
    /// The photo's tones in a gradient's colours (`gradientMap.*`).
    GradientMap,
    /// A double exposure's layer (`exposureLayer.<i>.*`).
    ExposureLayer,
    Detail,
    Optics,
    Geometry,
    Profile,
    Calibration,
    ChannelMixer,
    PointColor,
    RedEye,
    LensBlur,
    Relight,
    Flash,
    DepthMap,
    Colorize,
    Negative,
    /// The film-model conversion ([`crate::FilmNegative`]).
    FilmNegative,
}

impl Section {
    pub fn label(self) -> &'static str {
        match self {
            Section::Light => "Light",
            Section::Curve => "Tone Curve",
            Section::Color => "Color",
            Section::Mixer => "Color Mixer",
            Section::BwMix => "B&W Mixer",
            Section::Grading => "Color Grading",
            Section::Effects => "Effects",
            Section::Vignette => "Vignette",
            Section::Grain => "Grain",
            Section::Glow => "Glow",
            Section::Blur => "Blur",
            Section::Smooth => "Smooth",
            Section::Film => "Film",
            Section::FilmLayer => "Film Effect",
            Section::Border => "Border",
            Section::GradientMap => "Gradient Map",
            Section::ExposureLayer => "Layer",
            Section::Detail => "Detail",
            Section::Optics => "Optics",
            Section::Geometry => "Geometry",
            Section::Profile => "Profile",
            Section::Calibration => "Calibration",
            Section::ChannelMixer => "Channel Mixer",
            Section::PointColor => "Point Color",
            Section::RedEye => "Red Eye",
            Section::LensBlur => "Lens Blur",
            Section::Relight => "Relight",
            Section::Flash => "Flash",
            Section::DepthMap => "Depth Map",
            Section::Colorize => "Colorize",
            Section::Negative => "Negative",
            Section::FilmNegative => "Convert Negative",
        }
    }
}

/// How the slider track is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum Track {
    /// Plain grey track, fill from the minimum.
    Plain,
    /// Grey track, zero in the middle.
    Centered,
    /// Blue → yellow (white balance temperature).
    Temp,
    /// Green → magenta (tint).
    Tint,
    /// A two-colour gradient (sRGB hex strings).
    Gradient { from: &'static str, to: &'static str },
    /// Hue shift for a mixer band: gradient from the neighbouring hues through the band colour.
    Hue { band: u8 },
    /// Saturation for a band: grey → band colour.
    Sat { band: u8 },
    /// Luminance for a band: dark → light band colour.
    Lum { band: u8 },
    /// Full hue rainbow.
    Rainbow,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ControlSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub section: Section,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub step: f64,
    /// Decimal places shown.
    pub decimals: u8,
    pub track: Track,
}

/// How far Shadows Tint is stored, past its slider's ±100: a value read from a Lightroom file is scaled for the camera
/// body (`crs::lightroom_shadow_tint_to_slider` in the engine), and Lightroom's ±100 on the strongest body measured is
/// ±289 here (card #534). The slider's track stays ±100: a value beyond it shows the slider at its end.
pub const SHADOWS_TINT_STORED: f64 = 300.0;

impl ControlSpec {
    pub fn clamp(&self, v: f64) -> f64 {
        if v.is_finite() { v.clamp(self.min, self.max) } else { self.default }
    }
    /// `v` within the range the control is stored in: the slider's own ([`ControlSpec::clamp`]), and
    /// ±[`SHADOWS_TINT_STORED`] for Shadows Tint.
    pub fn stored(&self, v: f64) -> f64 {
        if self.id == "calibration.shadowsTint" && v.is_finite() { v.clamp(-SHADOWS_TINT_STORED, SHADOWS_TINT_STORED) } else { self.clamp(v) }
    }
    pub fn format(&self, v: f64) -> String {
        let s = format!("{:.*}", self.decimals as usize, v);
        if v.is_finite() && !s.bytes().any(|b| matches!(b, b'1'..=b'9')) {
            // Rounds to zero: no sign.
            return s.trim_start_matches('-').to_string();
        }
        if v > 0.0 && self.min < 0.0 { format!("+{s}") } else { s }
    }
    /// Where `v` sits on the slider track, from 0 (left end) to 1 (right end), with the Kelvin temperature on
    /// Lightroom's scale ([`KelvinScale::Lightroom`]). See [`ControlSpec::position_on`].
    pub fn position(&self, v: f64) -> f64 {
        self.position_on(v, KelvinScale::Lightroom)
    }
    /// Where `v` sits on the slider track, from 0 (left end) to 1 (right end). Linear, except for the Kelvin
    /// temperature, which follows `scale` ([`KelvinScale`]). The relative temperature of rendered files
    /// (−100…+100, already in mireds) stays linear.
    pub fn position_on(&self, v: f64, scale: KelvinScale) -> f64 {
        let v = self.clamp(v);
        let p = match self.kelvin_track(scale) {
            Some(KelvinTrack::Lightroom { centre, right }) if v > centre => 0.5 + 0.5 * (1.0 + (v - centre) / KELVIN_KNEE).ln() / right,
            Some(KelvinTrack::Lightroom { centre, .. }) => 0.5 * (v - self.min) / (centre - self.min),
            Some(KelvinTrack::Logarithmic) => (v / self.min).ln() / (self.max / self.min).ln(),
            Some(KelvinTrack::Mired) => (1.0 / self.min - 1.0 / v) / (1.0 / self.min - 1.0 / self.max),
            None => (v - self.min) / (self.max - self.min).max(1e-9),
        };
        if p.is_finite() { p.clamp(0.0, 1.0) } else { 0.0 }
    }
    /// The value at track position `p` (0…1) on Lightroom's Kelvin scale. See [`ControlSpec::value_at_on`].
    pub fn value_at(&self, p: f64) -> f64 {
        self.value_at_on(p, KelvinScale::Lightroom)
    }
    /// The value at track position `p` (0…1): the inverse of [`ControlSpec::position_on`], not yet on the steps.
    pub fn value_at_on(&self, p: f64, scale: KelvinScale) -> f64 {
        let p = if p.is_finite() { p.clamp(0.0, 1.0) } else { 0.0 };
        let v = match self.kelvin_track(scale) {
            Some(_) if p >= 1.0 => self.max,
            Some(KelvinTrack::Lightroom { centre, right }) if p > 0.5 => centre + KELVIN_KNEE * (((2.0 * p - 1.0) * right).exp() - 1.0),
            Some(KelvinTrack::Lightroom { centre, .. }) => self.min + 2.0 * p * (centre - self.min),
            Some(KelvinTrack::Logarithmic) => self.min * (self.max / self.min).powf(p),
            Some(KelvinTrack::Mired) => 1.0 / (1.0 / self.min - p * (1.0 / self.min - 1.0 / self.max)),
            None => self.min + p * (self.max - self.min),
        };
        self.clamp(v)
    }
    /// The Kelvin temperature's track on `scale`; `None` for every other control, or a range the scale can't
    /// span (Lightroom's needs its centre inside the range, the others a positive minimum).
    fn kelvin_track(&self, scale: KelvinScale) -> Option<KelvinTrack> {
        if self.id != "wb.temp" || self.min.partial_cmp(&self.max) != Some(std::cmp::Ordering::Less) {
            return None;
        }
        match scale {
            KelvinScale::Lightroom => {
                let centre = KELVIN_CENTRE;
                (self.min < centre && centre < self.max)
                    .then(|| KelvinTrack::Lightroom { centre, right: (1.0 + (self.max - centre) / KELVIN_KNEE).ln() })
            }
            KelvinScale::Logarithmic => (self.min > 0.0).then_some(KelvinTrack::Logarithmic),
            KelvinScale::Mired => (self.min > 0.0).then_some(KelvinTrack::Mired),
        }
    }
}

/// How the Kelvin temperature slider spreads its range along the track (a display preference; the stored
/// temperature is the same Kelvin whichever is chosen).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KelvinScale {
    /// Lightroom's: 2000–7000 K fill the left half evenly (100 K per 1 %), and the right half grows
    /// logarithmically up to 50000 K, so everyday temperatures aren't crowded into the left sixth of the track.
    #[default]
    Lightroom,
    /// Logarithmic over the whole range: each 1 % of the track multiplies the temperature by the same factor
    /// (about 3.3 % on 2000–50000 K), so 2000→4000 K is as far as 20000→40000 K.
    Logarithmic,
    /// Even in mireds (10⁶ / K), the scale white-balance shifts are perceived on: each 1 % of the track is the
    /// same colour shift (4.8 mired on 2000–50000 K). Warm temperatures get most of the track.
    Mired,
}

/// A Kelvin scale with what its mapping needs.
#[derive(Clone, Copy)]
enum KelvinTrack {
    /// the track's centre and `ln` of its right half's span
    Lightroom {
        centre: f64,
        right: f64,
    },
    Logarithmic,
    Mired,
}

/// The Kelvin temperature at the middle of its track, as in Lightroom.
const KELVIN_CENTRE: f64 = 7000.0;
/// Where the right half of the Kelvin track turns logarithmic: 1000 K gives it close to the left half's slope
/// just past the centre (76 K against 100 K per 1 % of the track), so the thumb moves evenly across it.
const KELVIN_KNEE: f64 = 1000.0;

macro_rules! controls {
    ($( $id:literal => $($field:ident).+ , $label:literal, $section:ident, $min:expr, $max:expr, $def:expr, $step:expr, $dec:expr, $track:expr; )*) => {
        /// All numeric develop controls, in panel order.
        pub static CONTROLS: &[ControlSpec] = &[
            $( ControlSpec { id: $id, label: $label, section: Section::$section, min: $min as f64, max: $max as f64, default: $def as f64, step: $step as f64, decimals: $dec, track: $track }, )*
        ];

        /// Read a control value by id.
        pub fn get(s: &DevelopSettings, id: &str) -> Option<f64> {
            match id {
                $( $id => Some(s.$($field).+ as f64), )*
                _ => indexed_get(s, id),
            }
        }

        /// Write a control value by id (clamped to the range it is stored in, [`ControlSpec::stored`]). Returns false
        /// for unknown ids.
        pub fn set(s: &mut DevelopSettings, id: &str, v: f64) -> bool {
            let Some(spec) = find(id) else { return false };
            // a tint hue is circular: 400° is 40°, not the end of the slider
            let v = if matches!(id, "filmNegative.highlightHue" | "filmNegative.shadowHue" | "filmNegative.midHue") {
                crate::settings::wrap_hue(v, spec.default)
            } else {
                v
            };
            let v = spec.stored(v);
            match id {
                $( $id => { s.$($field).+ = v as _; true } )*
                _ => indexed_set(s, id, v),
            }
        }
    };
}

const fn local(id: &'static str, label: &'static str, min: f64, max: f64, step: f64, decimals: u8, track: Track) -> ControlSpec {
    ControlSpec { id, label, section: Section::Light, min, max, default: 0.0, step, decimals, track }
}

/// A mask's local adjustment sliders, in panel order (id = the `LocalAdjustments` field name, as
/// `mask.adjust` takes it). The Masking panels of every UI draw these.
pub const LOCAL: &[ControlSpec] = &[
    local("temp", "Temp", -100.0, 100.0, 1.0, 0, Track::Temp),
    local("tint", "Tint", -100.0, 100.0, 1.0, 0, Track::Tint),
    local("exposure", "Exposure", -4.0, 4.0, 0.01, 2, Track::Centered),
    local("contrast", "Contrast", -100.0, 100.0, 1.0, 0, Track::Centered),
    local("highlights", "Highlights", -100.0, 100.0, 1.0, 0, Track::Centered),
    local("shadows", "Shadows", -100.0, 100.0, 1.0, 0, Track::Centered),
    local("whites", "Whites", -100.0, 100.0, 1.0, 0, Track::Centered),
    local("blacks", "Blacks", -100.0, 100.0, 1.0, 0, Track::Centered),
    local("texture", "Texture", -100.0, 100.0, 1.0, 0, Track::Centered),
    local("clarity", "Clarity", -100.0, 100.0, 1.0, 0, Track::Centered),
    local("dehaze", "Dehaze", -100.0, 100.0, 1.0, 0, Track::Centered),
    local("hue", "Hue", -100.0, 100.0, 1.0, 0, Track::Rainbow),
    local("saturation", "Saturation", -100.0, 100.0, 1.0, 0, Track::Gradient { from: "#7a7a7a", to: "#e04a3a" }),
    local("sharpness", "Sharpness", -100.0, 100.0, 1.0, 0, Track::Centered),
    local("noise", "Noise", -100.0, 100.0, 1.0, 0, Track::Centered),
    local("moire", "Moiré", -100.0, 100.0, 1.0, 0, Track::Centered),
    // (only a positive Defringe removes fringes; a negative one never did anything, so the slider starts at 0)
    local("defringe", "Defringe", 0.0, 100.0, 1.0, 0, Track::Plain),
    // (Blur's style is `blur_style`, a word: `mask.adjust {values: {blur_style: "spin"}}`)
    local("blur", "Blur", 0.0, 100.0, 1.0, 0, Track::Plain),
    local("blur_angle", "Angle", -90.0, 90.0, 1.0, 0, Track::Centered),
    ControlSpec { default: 50.0, ..local("blur_center_x", "Center X", 0.0, 100.0, 1.0, 0, Track::Plain) },
    ControlSpec { default: 50.0, ..local("blur_center_y", "Center Y", 0.0, 100.0, 1.0, 0, Track::Plain) },
    // (frequency separation: the tone evened out, the fine detail kept or changed, and the size that tells them apart)
    local("smooth", "Smooth Tone", 0.0, 100.0, 1.0, 0, Track::Plain),
    local("smooth_detail", "Fine Detail", -100.0, 100.0, 1.0, 0, Track::Centered),
    ControlSpec { default: 50.0, ..local("smooth_size", "Detail Size", 0.0, 100.0, 1.0, 0, Track::Plain) },
];

/// How strongly a mask applies its adjustments (`mask.adjust {amount}`, percent).
pub const LOCAL_AMOUNT: ControlSpec = ControlSpec {
    id: "amount",
    label: "Amount",
    section: Section::Light,
    min: 0.0,
    max: 200.0,
    default: 100.0,
    step: 1.0,
    decimals: 0,
    track: Track::Plain,
};

const fn shape(id: &'static str, label: &'static str, min: f64, max: f64, default: f64, track: Track) -> ControlSpec {
    ControlSpec { id, label, section: Section::Light, min, max, default, step: 1.0, decimals: 0, track }
}

/// A mask's Refine Edges (`mask.refine`, 0–100): its edges snap to the photo's.
pub const MASK_REFINE: ControlSpec = shape("refine", "Refine Edges", 0.0, 100.0, 0.0, Track::Plain);
/// A mask's Shift Edge (−100–100): its edge moves out (grows) or in (shrinks).
pub const MASK_SHIFT: ControlSpec = shape("shift", "Shift Edge", -100.0, 100.0, 0.0, Track::Centered);
/// A mask's Feather (0–100): its edges soften.
pub const MASK_FEATHER: ControlSpec = shape("feather", "Feather", 0.0, 100.0, 0.0, Track::Plain);

/// The controls of a mask as a whole (not of one of its parts), in the order the panels show them: Refine
/// Edges, Shift Edge, Feather, with their values.
pub fn mask_controls(m: &crate::Mask) -> [(ControlSpec, f64); 3] {
    [(MASK_REFINE, m.refine), (MASK_SHIFT, m.shift), (MASK_FEATHER, m.feather)]
}

/// Sets the mask-wide control `id` ([`mask_controls`]) of `m` to `v`, clamped; `false` when there is no such control
/// or `v` isn't a number.
pub fn set_mask_control(m: &mut crate::Mask, id: &str, v: f64) -> bool {
    if !v.is_finite() {
        return false;
    }
    match id {
        "refine" => m.refine = v.clamp(0.0, 100.0),
        "shift" => m.shift = v.clamp(-100.0, 100.0),
        "feather" => m.feather = v.clamp(0.0, 100.0),
        _ => return false,
    }
    true
}
const RANGE_LO: ControlSpec = shape("lo", "Range Low", 0.0, 100.0, 0.0, Track::Gradient { from: "#000000", to: "#ffffff" });
const RANGE_HI: ControlSpec = shape("hi", "Range High", 0.0, 100.0, 100.0, Track::Gradient { from: "#000000", to: "#ffffff" });
const SMOOTHNESS: ControlSpec = shape("smoothness", "Smoothness", 0.0, 100.0, 20.0, Track::Plain);
const DEPTH_NEAR: ControlSpec = shape("lo", "Range Near", 0.0, 100.0, 0.0, Track::Gradient { from: "#f0a030", to: "#3050c0" });
const DEPTH_FAR: ControlSpec = shape("hi", "Range Far", 0.0, 100.0, 100.0, Track::Gradient { from: "#f0a030", to: "#3050c0" });
const COLOR_REFINE: ControlSpec = shape("refine", "Refine", 0.0, 100.0, 50.0, Track::Plain);
const EDGE: ControlSpec = shape("edge", "Edge", -100.0, 100.0, 0.0, Track::Centered);
/// A radial gradient's Feather: 0 is a hard edge at its outline, 100 fades from its centre.
const FEATHER: ControlSpec = shape("feather", "Feather", 0.0, 100.0, 50.0, Track::Plain);
/// A radial gradient's Roundness: 100 is the ellipse, 0 the rectangle around it.
const ROUNDNESS: ControlSpec = shape("roundness", "Roundness", 0.0, 100.0, 100.0, Track::Plain);

/// A drawn part that follows the photo's depth: how far in front of and behind its own depth it applies.
const DEPTH_REACH: ControlSpec = shape("depth_reach", "Depth Reach", 0.0, 100.0, 30.0, Track::Plain);
/// … how much its shape bends over the surface.
const DEPTH_WRAP: ControlSpec = shape("depth_wrap", "Follow Surface", 0.0, 100.0, 40.0, Track::Plain);
/// … how much less what is turned away from the light takes.
const DEPTH_SHADING: ControlSpec = shape("depth_shading", "Shading", 0.0, 100.0, 75.0, Track::Plain);
/// … and where that light comes from (degrees clockwise from the top).
const DEPTH_ANGLE: ControlSpec = shape("depth_angle", "Light Angle", -180.0, 180.0, -60.0, Track::Centered);

/// Everything a mask part has a slider for: its shape's ([`shape_controls`]) and, when it follows the photo's depth
/// ([`crate::DepthFollow`]), those of that. Every UI shows these (`mask.shapeControls`).
pub fn component_controls(c: &crate::MaskComponent) -> Vec<(ControlSpec, f64)> {
    let mut out = shape_controls(&c.shape);
    if let Some(d) = c.depth.filter(|_| crate::depth_follow::can_follow(&c.shape)) {
        // (back to what a new part of this shape gets)
        let new = crate::DepthFollow::for_new(&c.shape);
        let at = |spec: ControlSpec, default: f64| ControlSpec { default, ..spec };
        out.extend([
            (at(DEPTH_REACH, new.reach), d.reach),
            (at(DEPTH_WRAP, new.wrap), d.wrap),
            (at(DEPTH_SHADING, new.shading), d.shading),
            (at(DEPTH_ANGLE, new.angle), d.angle),
        ]);
    }
    out
}

/// Sets the part's control `id` ([`component_controls`]) to `v`, clamped; `false` when it has no such control or `v` isn't
/// a number.
pub fn set_component_control(c: &mut crate::MaskComponent, id: &str, v: f64) -> bool {
    if let Some(shape) = set_shape_control(&c.shape, id, v) {
        c.shape = shape;
        return true;
    }
    let Some(d) = c.depth.as_mut().filter(|_| v.is_finite() && crate::depth_follow::can_follow(&c.shape)) else { return false };
    match id {
        "depth_reach" => d.reach = v.clamp(0.0, 100.0),
        "depth_wrap" => d.wrap = v.clamp(0.0, 100.0),
        "depth_shading" => d.shading = v.clamp(0.0, 100.0),
        "depth_angle" => d.angle = v.clamp(-180.0, 180.0),
        _ => return false,
    }
    true
}

/// A mask part's shape's own controls, with their values: a luminance range's bounds (percent) and
/// smoothness, a colour range's refine, a radial's feather and roundness, an AI selection's edge (−100 harder … 100 softer). Other
/// shapes have none.
pub fn shape_controls(shape: &MaskShape) -> Vec<(ControlSpec, f64)> {
    match shape {
        MaskShape::LuminanceRange { lo, hi, lo_feather, hi_feather } => {
            vec![(RANGE_LO, lo * 100.0), (RANGE_HI, hi * 100.0), (SMOOTHNESS, ((lo_feather + hi_feather) / 2.0 / 0.5 * 100.0).clamp(0.0, 100.0))]
        }
        MaskShape::DepthRange { lo, hi, feather } => {
            vec![(DEPTH_NEAR, lo * 100.0), (DEPTH_FAR, hi * 100.0), (SMOOTHNESS, (feather / 0.5 * 100.0).clamp(0.0, 100.0))]
        }
        MaskShape::ColorRange { refine, .. } => vec![(COLOR_REFINE, *refine)],
        MaskShape::Object { edge, .. } | MaskShape::Prompt { edge, .. } => vec![(EDGE, *edge)],
        MaskShape::Radial { feather, roundness, .. } => vec![(FEATHER, *feather), (ROUNDNESS, *roundness)],
        _ => Vec::new(),
    }
}

/// `shape` with its control `id` ([`shape_controls`]) at `v`, clamped (a luminance range's low
/// bound stays under its high one); `None` when the shape has no such control or `v` isn't a number.
pub fn set_shape_control(shape: &MaskShape, id: &str, v: f64) -> Option<MaskShape> {
    if !v.is_finite() {
        return None;
    }
    let mut s = shape.clone();
    match (&mut s, id) {
        (MaskShape::LuminanceRange { lo, hi, .. }, "lo") => *lo = (v / 100.0).clamp(0.0, (*hi - 0.01).max(0.0)),
        (MaskShape::LuminanceRange { lo, hi, .. }, "hi") => *hi = (v / 100.0).clamp((*lo + 0.01).min(1.0), 1.0),
        (MaskShape::LuminanceRange { lo_feather, hi_feather, .. }, "smoothness") => {
            let f = v.clamp(0.0, 100.0) / 100.0 * 0.5;
            (*lo_feather, *hi_feather) = (f, f);
        }
        (MaskShape::DepthRange { lo, hi, .. }, "lo") => *lo = (v / 100.0).clamp(0.0, (*hi - 0.01).max(0.0)),
        (MaskShape::DepthRange { lo, hi, .. }, "hi") => *hi = (v / 100.0).clamp((*lo + 0.01).min(1.0), 1.0),
        (MaskShape::DepthRange { feather, .. }, "smoothness") => *feather = v.clamp(0.0, 100.0) / 100.0 * 0.5,
        (MaskShape::ColorRange { refine, .. }, "refine") => *refine = v.clamp(0.0, 100.0),
        (MaskShape::Object { edge, .. } | MaskShape::Prompt { edge, .. }, "edge") => *edge = v.clamp(-100.0, 100.0),
        (MaskShape::Radial { feather, .. }, "feather") => *feather = v.clamp(0.0, 100.0),
        (MaskShape::Radial { roundness, .. }, "roundness") => *roundness = v.clamp(0.0, 100.0),
        _ => return None,
    }
    Some(s)
}

/// White balance of a rendered photo (a JPEG, a HEIC, a raw developed from its own look): Temp on
/// a −100…100 scale relative to the photo's own colour (a mired shift, as Lightroom shows it for such
/// files). Every UI shows it in place of the Kelvin slider for these photos.
pub const WB_TEMP_REL: ControlSpec = ControlSpec {
    id: "wb.tempRel",
    label: "Temp",
    section: Section::Color,
    min: -100.0,
    max: 100.0,
    default: 0.0,
    step: 1.0,
    decimals: 0,
    track: Track::Temp,
};
/// [`WB_TEMP_REL`]'s Tint (the stored tint, −100…100).
pub const WB_TINT_REL: ControlSpec = ControlSpec {
    id: "wb.tintRel",
    label: "Tint",
    section: Section::Color,
    min: -100.0,
    max: 100.0,
    default: 0.0,
    step: 1.0,
    decimals: 0,
    track: Track::Tint,
};

/// A Kelvin temperature on [`WB_TEMP_REL`]'s scale.
pub fn kelvin_to_relative(k: f64) -> f64 {
    ((1e6 / 6500.0 - 1e6 / k) / 0.8).clamp(-100.0, 100.0)
}

/// [`WB_TEMP_REL`]'s scale in Kelvin.
pub fn relative_to_kelvin(r: f64) -> f64 {
    1e6 / (1e6 / 6500.0 - r.clamp(-100.0, 100.0) * 0.8)
}

use Track::*;

controls! {
    "profile.amount" => profile.amount, "Amount", Profile, 0, 200, 100, 1, 0, Plain;
    "profile.fade" => profile.fade, "Fade", Profile, -100, 100, 0, 1, 0, Centered;
    "wb.temp" => wb.temp, "Temp", Color, 2000, 50000, 6500, 50, 0, Temp;
    "wb.tint" => wb.tint, "Tint", Color, -150, 150, 0, 1, 0, Tint;
    "light.exposure" => light.exposure, "Exposure", Light, -5, 5, 0, 0.01, 2, Centered;
    "light.contrast" => light.contrast, "Contrast", Light, -100, 100, 0, 1, 0, Centered;
    "light.highlights" => light.highlights, "Highlights", Light, -100, 100, 0, 1, 0, Centered;
    "light.shadows" => light.shadows, "Shadows", Light, -100, 100, 0, 1, 0, Centered;
    "light.whites" => light.whites, "Whites", Light, -100, 100, 0, 1, 0, Centered;
    "light.blacks" => light.blacks, "Blacks", Light, -100, 100, 0, 1, 0, Centered;
    "hdr.maxEv" => hdr.max_ev, "HDR Headroom", Light, 0, 5, 3, 0.1, 1, Plain;
    "hdr.sdrBrightness" => hdr.sdr_brightness, "SDR Brightness", Light, -100, 100, 0, 1, 0, Centered;
    "hdr.sdrContrast" => hdr.sdr_contrast, "SDR Contrast", Light, -100, 100, 0, 1, 0, Centered;
    "hdr.sdrHighlights" => hdr.sdr_highlights, "SDR Highlights", Light, -100, 100, 0, 1, 0, Centered;
    "hdr.sdrShadows" => hdr.sdr_shadows, "SDR Shadows", Light, -100, 100, 0, 1, 0, Centered;
    "hdr.sdrWhites" => hdr.sdr_whites, "SDR Whites", Light, -100, 100, 0, 1, 0, Centered;
    "hdr.sdrClarity" => hdr.sdr_clarity, "SDR Clarity", Light, -100, 100, 0, 1, 0, Centered;
    "hdr.expand" => hdr.expand, "SDR to HDR", Light, 0, 100, 0, 1, 0, Plain;
    "curve.highlights" => curve.highlights, "Highlights", Curve, -100, 100, 0, 1, 0, Centered;
    "curve.lights" => curve.lights, "Lights", Curve, -100, 100, 0, 1, 0, Centered;
    "curve.darks" => curve.darks, "Darks", Curve, -100, 100, 0, 1, 0, Centered;
    "curve.shadows" => curve.shadows, "Shadows", Curve, -100, 100, 0, 1, 0, Centered;
    "curve.splitShadows" => curve.split_shadows, "Shadows split", Curve, 10, 70, 25, 1, 0, Plain;
    "curve.splitMid" => curve.split_mid, "Midtones split", Curve, 20, 80, 50, 1, 0, Plain;
    "curve.splitHighlights" => curve.split_highlights, "Highlights split", Curve, 30, 90, 75, 1, 0, Plain;
    "curve.refineSaturation" => curve.refine_saturation, "Refine Saturation", Curve, 0, 100, 100, 1, 0, Gradient { from: "#7a7a7a", to: "#d85a3a" };
    "color.vibrance" => color.vibrance, "Vibrance", Color, -100, 100, 0, 1, 0, Gradient { from: "#7a7a7a", to: "#d8406a" };
    "color.saturation" => color.saturation, "Saturation", Color, -100, 100, 0, 1, 0, Gradient { from: "#7a7a7a", to: "#e04a3a" };
    "color.density" => color.density, "Density", Color, -100, 100, 0, 1, 0, Gradient { from: "#d89a90", to: "#6e1420" };
    "mixer.red.hue" => mixer.red.hue, "Red Hue", Mixer, -100, 100, 0, 1, 0, Hue { band: 0 };
    "mixer.red.sat" => mixer.red.sat, "Red Saturation", Mixer, -100, 100, 0, 1, 0, Sat { band: 0 };
    "mixer.red.lum" => mixer.red.lum, "Red Luminance", Mixer, -100, 100, 0, 1, 0, Lum { band: 0 };
    "mixer.orange.hue" => mixer.orange.hue, "Orange Hue", Mixer, -100, 100, 0, 1, 0, Hue { band: 1 };
    "mixer.orange.sat" => mixer.orange.sat, "Orange Saturation", Mixer, -100, 100, 0, 1, 0, Sat { band: 1 };
    "mixer.orange.lum" => mixer.orange.lum, "Orange Luminance", Mixer, -100, 100, 0, 1, 0, Lum { band: 1 };
    "mixer.yellow.hue" => mixer.yellow.hue, "Yellow Hue", Mixer, -100, 100, 0, 1, 0, Hue { band: 2 };
    "mixer.yellow.sat" => mixer.yellow.sat, "Yellow Saturation", Mixer, -100, 100, 0, 1, 0, Sat { band: 2 };
    "mixer.yellow.lum" => mixer.yellow.lum, "Yellow Luminance", Mixer, -100, 100, 0, 1, 0, Lum { band: 2 };
    "mixer.green.hue" => mixer.green.hue, "Green Hue", Mixer, -100, 100, 0, 1, 0, Hue { band: 3 };
    "mixer.green.sat" => mixer.green.sat, "Green Saturation", Mixer, -100, 100, 0, 1, 0, Sat { band: 3 };
    "mixer.green.lum" => mixer.green.lum, "Green Luminance", Mixer, -100, 100, 0, 1, 0, Lum { band: 3 };
    "mixer.aqua.hue" => mixer.aqua.hue, "Aqua Hue", Mixer, -100, 100, 0, 1, 0, Hue { band: 4 };
    "mixer.aqua.sat" => mixer.aqua.sat, "Aqua Saturation", Mixer, -100, 100, 0, 1, 0, Sat { band: 4 };
    "mixer.aqua.lum" => mixer.aqua.lum, "Aqua Luminance", Mixer, -100, 100, 0, 1, 0, Lum { band: 4 };
    "mixer.blue.hue" => mixer.blue.hue, "Blue Hue", Mixer, -100, 100, 0, 1, 0, Hue { band: 5 };
    "mixer.blue.sat" => mixer.blue.sat, "Blue Saturation", Mixer, -100, 100, 0, 1, 0, Sat { band: 5 };
    "mixer.blue.lum" => mixer.blue.lum, "Blue Luminance", Mixer, -100, 100, 0, 1, 0, Lum { band: 5 };
    "mixer.purple.hue" => mixer.purple.hue, "Purple Hue", Mixer, -100, 100, 0, 1, 0, Hue { band: 6 };
    "mixer.purple.sat" => mixer.purple.sat, "Purple Saturation", Mixer, -100, 100, 0, 1, 0, Sat { band: 6 };
    "mixer.purple.lum" => mixer.purple.lum, "Purple Luminance", Mixer, -100, 100, 0, 1, 0, Lum { band: 6 };
    "mixer.magenta.hue" => mixer.magenta.hue, "Magenta Hue", Mixer, -100, 100, 0, 1, 0, Hue { band: 7 };
    "mixer.magenta.sat" => mixer.magenta.sat, "Magenta Saturation", Mixer, -100, 100, 0, 1, 0, Sat { band: 7 };
    "mixer.magenta.lum" => mixer.magenta.lum, "Magenta Luminance", Mixer, -100, 100, 0, 1, 0, Lum { band: 7 };
    "bw.red" => bw_mix.red, "Red", BwMix, -100, 100, 0, 1, 0, Lum { band: 0 };
    "bw.orange" => bw_mix.orange, "Orange", BwMix, -100, 100, 0, 1, 0, Lum { band: 1 };
    "bw.yellow" => bw_mix.yellow, "Yellow", BwMix, -100, 100, 0, 1, 0, Lum { band: 2 };
    "bw.green" => bw_mix.green, "Green", BwMix, -100, 100, 0, 1, 0, Lum { band: 3 };
    "bw.aqua" => bw_mix.aqua, "Aqua", BwMix, -100, 100, 0, 1, 0, Lum { band: 4 };
    "bw.blue" => bw_mix.blue, "Blue", BwMix, -100, 100, 0, 1, 0, Lum { band: 5 };
    "bw.purple" => bw_mix.purple, "Purple", BwMix, -100, 100, 0, 1, 0, Lum { band: 6 };
    "bw.magenta" => bw_mix.magenta, "Magenta", BwMix, -100, 100, 0, 1, 0, Lum { band: 7 };
    "grading.shadows.hue" => grading.shadows.hue, "Shadows Hue", Grading, 0, 360, 0, 1, 0, Rainbow;
    "grading.shadows.sat" => grading.shadows.sat, "Shadows Saturation", Grading, 0, 100, 0, 1, 0, Plain;
    "grading.shadows.lum" => grading.shadows.lum, "Shadows Luminance", Grading, -100, 100, 0, 1, 0, Centered;
    "grading.midtones.hue" => grading.midtones.hue, "Midtones Hue", Grading, 0, 360, 0, 1, 0, Rainbow;
    "grading.midtones.sat" => grading.midtones.sat, "Midtones Saturation", Grading, 0, 100, 0, 1, 0, Plain;
    "grading.midtones.lum" => grading.midtones.lum, "Midtones Luminance", Grading, -100, 100, 0, 1, 0, Centered;
    "grading.highlights.hue" => grading.highlights.hue, "Highlights Hue", Grading, 0, 360, 0, 1, 0, Rainbow;
    "grading.highlights.sat" => grading.highlights.sat, "Highlights Saturation", Grading, 0, 100, 0, 1, 0, Plain;
    "grading.highlights.lum" => grading.highlights.lum, "Highlights Luminance", Grading, -100, 100, 0, 1, 0, Centered;
    "grading.global.hue" => grading.global.hue, "Global Hue", Grading, 0, 360, 0, 1, 0, Rainbow;
    "grading.global.sat" => grading.global.sat, "Global Saturation", Grading, 0, 100, 0, 1, 0, Plain;
    "grading.global.lum" => grading.global.lum, "Global Luminance", Grading, -100, 100, 0, 1, 0, Centered;
    "grading.blending" => grading.blending, "Blending", Grading, 0, 100, 50, 1, 0, Plain;
    "grading.balance" => grading.balance, "Balance", Grading, -100, 100, 0, 1, 0, Centered;
    "effects.texture" => effects.texture, "Texture", Effects, -100, 100, 0, 1, 0, Centered;
    "effects.clarity" => effects.clarity, "Clarity", Effects, -100, 100, 0, 1, 0, Centered;
    "effects.dehaze" => effects.dehaze, "Dehaze", Effects, -100, 100, 0, 1, 0, Centered;
    "vignette.amount" => vignette.amount, "Vignette", Vignette, -100, 100, 0, 1, 0, Gradient { from: "#101010", to: "#f0f0f0" };
    "vignette.midpoint" => vignette.midpoint, "Midpoint", Vignette, 0, 100, 50, 1, 0, Plain;
    "vignette.roundness" => vignette.roundness, "Roundness", Vignette, -100, 100, 0, 1, 0, Centered;
    "vignette.feather" => vignette.feather, "Feather", Vignette, 0, 100, 50, 1, 0, Plain;
    "vignette.highlights" => vignette.highlights, "Highlights", Vignette, 0, 100, 0, 1, 0, Plain;
    "grain.amount" => grain.amount, "Grain", Grain, 0, 100, 0, 1, 0, Plain;
    "grain.size" => grain.size, "Size", Grain, 0, 100, 25, 1, 0, Plain;
    "grain.roughness" => grain.roughness, "Roughness", Grain, 0, 100, 50, 1, 0, Plain;
    "glow.amount" => glow.amount, "Glow", Glow, 0, 100, 0, 1, 0, Plain;
    "glow.range" => glow.range, "Range", Glow, 0, 100, 50, 1, 0, Gradient { from: "#f0f0f0", to: "#303030" };
    "glow.spread" => glow.spread, "Spread", Glow, 0, 100, 50, 1, 0, Plain;
    "glow.warmth" => glow.warmth, "Warmth", Glow, -100, 100, 0, 1, 0, Temp;
    "glow.angle" => glow.angle, "Angle", Glow, -180, 180, 0, 1, 0, Centered;
    "glow.opacity" => glow.opacity, "Opacity", Glow, 0, 100, 100, 1, 0, Plain;
    "blur.amount" => blur.amount, "Blur", Blur, 0, 100, 0, 1, 0, Plain;
    "blur.angle" => blur.angle, "Angle", Blur, -90, 90, 0, 1, 0, Centered;
    "blur.centerX" => blur.center_x, "Center X", Blur, 0, 100, 50, 1, 0, Plain;
    "blur.centerY" => blur.center_y, "Center Y", Blur, 0, 100, 50, 1, 0, Plain;
    "smooth.tone" => smooth.tone, "Smooth Tone", Smooth, 0, 100, 0, 1, 0, Plain;
    "smooth.detail" => smooth.detail, "Fine Detail", Smooth, -100, 100, 0, 1, 0, Centered;
    "smooth.size" => smooth.size, "Detail Size", Smooth, 0, 100, 50, 1, 0, Plain;
    "film.border" => film.border, "Border", Film, 0, 100, 30, 1, 0, Plain;
    "border.width" => border.width, "Width", Border, 0, 100, 30, 1, 0, Plain;
    "border.frame" => border.frame, "Frame", Border, 0, 100, 50, 1, 0, Plain;
    "border.corners" => border.corners, "Corners", Border, 0, 100, 0, 1, 0, Plain;
    "border.shadow" => border.shadow, "Shadow", Border, 0, 100, 0, 1, 0, Plain;
    "gradientMap.amount" => gradient_map.amount, "Opacity", GradientMap, 0, 100, 100, 1, 0, Plain;
    "enhance.denoise" => enhance.denoise, "Amount", Detail, 0, 100, 0, 1, 0, Plain;
    "detail.sharpenAmount" => detail.sharpen_amount, "Sharpening", Detail, 0, 150, 0, 1, 0, Plain;
    "detail.sharpenRadius" => detail.sharpen_radius, "Radius", Detail, 0.5, 3, 1, 0.1, 1, Plain;
    "detail.sharpenDetail" => detail.sharpen_detail, "Detail", Detail, 0, 100, 25, 1, 0, Plain;
    "detail.sharpenMasking" => detail.sharpen_masking, "Masking", Detail, 0, 100, 0, 1, 0, Plain;
    "detail.nrLuminance" => detail.nr_luminance, "Noise Reduction", Detail, 0, 100, 0, 1, 0, Plain;
    "detail.nrDetail" => detail.nr_detail, "Detail", Detail, 0, 100, 50, 1, 0, Plain;
    "detail.nrContrast" => detail.nr_contrast, "Contrast", Detail, 0, 100, 0, 1, 0, Plain;
    "detail.nrColor" => detail.nr_color, "Color Noise Reduction", Detail, 0, 100, 0, 1, 0, Plain;
    "detail.nrColorDetail" => detail.nr_color_detail, "Detail", Detail, 0, 100, 50, 1, 0, Plain;
    "detail.nrColorSmoothness" => detail.nr_color_smoothness, "Smoothness", Detail, 0, 100, 50, 1, 0, Plain;
    "optics.distortion" => optics.distortion, "Distortion", Optics, -100, 100, 0, 1, 0, Centered;
    "optics.vignetting" => optics.vignetting, "Vignetting", Optics, -100, 100, 0, 1, 0, Centered;
    "optics.vignettingMidpoint" => optics.vignetting_midpoint, "Midpoint", Optics, 0, 100, 50, 1, 0, Plain;
    "optics.profileDistortion" => optics.profile_distortion, "Profile Distortion", Optics, 0, 200, 100, 1, 0, Plain;
    "optics.profileVignetting" => optics.profile_vignetting, "Profile Vignetting", Optics, 0, 200, 100, 1, 0, Plain;
    "optics.aiDefringe" => optics.ai_defringe, "Amount", Optics, 0, 100, 0, 1, 0, Plain;
    "optics.defringePurple" => optics.defringe_purple_amount, "Purple Amount", Optics, 0, 20, 0, 1, 0, Gradient { from: "#7a7a7a", to: "#a040d0" };
    "optics.defringePurpleHueLo" => optics.defringe_purple_hue_lo, "Purple Hue Low", Optics, 0, 90, 30, 1, 0, Gradient { from: "#6040e0", to: "#d040b0" };
    "optics.defringePurpleHueHi" => optics.defringe_purple_hue_hi, "Purple Hue High", Optics, 10, 100, 70, 1, 0, Gradient { from: "#6040e0", to: "#d040b0" };
    "optics.defringeGreen" => optics.defringe_green_amount, "Green Amount", Optics, 0, 20, 0, 1, 0, Gradient { from: "#7a7a7a", to: "#40c040" };
    "optics.defringeGreenHueLo" => optics.defringe_green_hue_lo, "Green Hue Low", Optics, 0, 90, 40, 1, 0, Gradient { from: "#c0d030", to: "#30c0b0" };
    "optics.defringeGreenHueHi" => optics.defringe_green_hue_hi, "Green Hue High", Optics, 10, 100, 60, 1, 0, Gradient { from: "#c0d030", to: "#30c0b0" };
    "optics.caRed" => optics.ca_red, "Red/Cyan Fringe", Optics, -100, 100, 0, 1, 0, Gradient { from: "#30c0c0", to: "#e04040" };
    "optics.caBlue" => optics.ca_blue, "Blue/Yellow Fringe", Optics, -100, 100, 0, 1, 0, Gradient { from: "#d0c030", to: "#4060e0" };
    "geometry.vertical" => geometry.vertical, "Vertical", Geometry, -100, 100, 0, 1, 0, Centered;
    "geometry.horizontal" => geometry.horizontal, "Horizontal", Geometry, -100, 100, 0, 1, 0, Centered;
    "geometry.rotate" => geometry.rotate, "Rotate", Geometry, -10, 10, 0, 0.1, 1, Centered;
    "geometry.aspect" => geometry.aspect, "Aspect", Geometry, -100, 100, 0, 1, 0, Centered;
    "geometry.scale" => geometry.scale, "Scale", Geometry, 50, 150, 100, 1, 0, Plain;
    "geometry.offsetX" => geometry.offset_x, "Offset X", Geometry, -100, 100, 0, 0.1, 1, Centered;
    "geometry.offsetY" => geometry.offset_y, "Offset Y", Geometry, -100, 100, 0, 0.1, 1, Centered;
    "calibration.shadowsTint" => calibration.shadows_tint, "Shadows Tint", Calibration, -100, 100, 0, 1, 0, Tint;
    "calibration.redHue" => calibration.red_hue, "Red Hue", Calibration, -100, 100, 0, 1, 0, Gradient { from: "#e0306a", to: "#e08a30" };
    "calibration.redSat" => calibration.red_sat, "Red Saturation", Calibration, -100, 100, 0, 1, 0, Gradient { from: "#7a7a7a", to: "#e03a3a" };
    "calibration.greenHue" => calibration.green_hue, "Green Hue", Calibration, -100, 100, 0, 1, 0, Gradient { from: "#b0c030", to: "#30c08a" };
    "calibration.greenSat" => calibration.green_sat, "Green Saturation", Calibration, -100, 100, 0, 1, 0, Gradient { from: "#7a7a7a", to: "#40b050" };
    "calibration.blueHue" => calibration.blue_hue, "Blue Hue", Calibration, -100, 100, 0, 1, 0, Gradient { from: "#30a0d0", to: "#8040d0" };
    "calibration.blueSat" => calibration.blue_sat, "Blue Saturation", Calibration, -100, 100, 0, 1, 0, Gradient { from: "#7a7a7a", to: "#3a60e0" };
    // Channel Mixer: nine percentages, `channelMixer.<output>.<input>` ("Blue from Red" is how much of the red input
    // goes into the blue output), each −200..200 with 1 % steps. The default is the identity (100 on the diagonal, 0
    // elsewhere), which leaves the photo unchanged. For infrared: `develop.mixerSwapRB` swaps the red and blue
    // outputs (the classic false-colour swap), and `develop.mixerNeutralPick` sets the input gains so a picked
    // white or grey renders neutral.
    "channelMixer.red.red" => channel_mixer.red.red, "Red from Red", ChannelMixer, -200, 200, 100, 1, 0, Centered;
    "channelMixer.red.green" => channel_mixer.red.green, "Red from Green", ChannelMixer, -200, 200, 0, 1, 0, Centered;
    "channelMixer.red.blue" => channel_mixer.red.blue, "Red from Blue", ChannelMixer, -200, 200, 0, 1, 0, Centered;
    "channelMixer.green.red" => channel_mixer.green.red, "Green from Red", ChannelMixer, -200, 200, 0, 1, 0, Centered;
    "channelMixer.green.green" => channel_mixer.green.green, "Green from Green", ChannelMixer, -200, 200, 100, 1, 0, Centered;
    "channelMixer.green.blue" => channel_mixer.green.blue, "Green from Blue", ChannelMixer, -200, 200, 0, 1, 0, Centered;
    "channelMixer.blue.red" => channel_mixer.blue.red, "Blue from Red", ChannelMixer, -200, 200, 0, 1, 0, Centered;
    "channelMixer.blue.green" => channel_mixer.blue.green, "Blue from Green", ChannelMixer, -200, 200, 0, 1, 0, Centered;
    "channelMixer.blue.blue" => channel_mixer.blue.blue, "Blue from Blue", ChannelMixer, -200, 200, 100, 1, 0, Centered;
    "crop.angle" => crop.geometry.angle, "Straighten", Geometry, -45, 45, 0, 0.01, 2, Centered;
    "lensBlur.amount" => lens_blur.amount, "Blur Amount", LensBlur, 0, 100, 0, 1, 0, Plain;
    "lensBlur.focalDistance" => lens_blur.focal_distance, "Focal Distance", LensBlur, 0, 100, 0, 1, 0, Gradient { from: "#f0a030", to: "#3050c0" };
    "lensBlur.focalRange" => lens_blur.focal_range, "Focal Range", LensBlur, 0, 100, 0, 1, 0, Plain;
    "lensBlur.boost" => lens_blur.boost, "Boost", LensBlur, 0, 100, 0, 1, 0, Plain;
    "relight.brightness" => relight.brightness, "Brightness", Relight, 0, 100, 50, 1, 0, Plain;
    "relight.ambient" => relight.ambient, "Ambient", Relight, 0, 100, 60, 1, 0, Gradient { from: "#202020", to: "#d0d0d0" };
    "relight.distance" => relight.distance, "Distance", Relight, 0, 100, 70, 1, 0, Plain;
    "relight.spread" => relight.spread, "Spread", Relight, 0, 100, 50, 1, 0, Plain;
    "relight.softness" => relight.softness, "Softness", Relight, 0, 100, 30, 1, 0, Plain;
    "relight.shadows" => relight.shadows, "Cast Shadows", Relight, 0, 100, 60, 1, 0, Plain;
    "relight.shine" => relight.shine, "Shine", Relight, 0, 100, 0, 1, 0, Plain;
    "relight.surface" => relight.surface, "Surface", Relight, 0, 100, 50, 1, 0, Plain;
    "relight.materials" => relight.materials, "Materials", Relight, 0, 100, 0, 1, 0, Plain;
    "relight.x" => relight.x, "Light Across", Relight, -0.5, 1.5, 0.3, 0.001, 3, Plain;
    "relight.y" => relight.y, "Light Down", Relight, -0.5, 1.5, 0.25, 0.001, 3, Plain;
    "relight.near" => relight.near, "Near", Relight, 0, 100, 0, 1, 0, Gradient { from: "#f0a030", to: "#3050c0" };
    "relight.far" => relight.far, "Far", Relight, 0, 100, 100, 1, 0, Gradient { from: "#f0a030", to: "#3050c0" };
    "flash.power" => flash.power, "Power", Flash, 0, 100, 50, 1, 0, Plain;
    "flash.falloff" => flash.falloff, "Falloff", Flash, 0, 100, 55, 1, 0, Plain;
    "flash.ambient" => flash.ambient, "Ambient", Flash, 0, 100, 47, 1, 0, Gradient { from: "#101010", to: "#d0d0d0" };
    "flash.tint" => flash.tint, "Ambient Tint", Flash, -100, 100, 20, 1, 0, Gradient { from: "#6a8cff", to: "#ffb060" };
    "flash.temp" => flash.temp, "Flash Temperature", Flash, 3200, 10000, 5600, 100, 0, Gradient { from: "#ffb060", to: "#9ab8ff" };
    "flash.hotspot" => flash.hotspot, "Hotspot", Flash, 0, 100, 35, 1, 0, Plain;
    "flash.surface" => flash.surface, "Surface", Flash, 0, 100, 50, 1, 0, Plain;
    "flash.shadow" => flash.shadow, "Shadow", Flash, 0, 100, 50, 1, 0, Plain;
    "flash.offset" => flash.offset, "Shadow Offset", Flash, 0, 100, 35, 1, 0, Plain;
    "flash.angle" => flash.angle, "Flash Angle", Flash, 0, 360, 35, 1, 0, Plain;
    "flash.gloss" => flash.gloss, "Gloss", Flash, 0, 100, 10, 1, 0, Plain;
    "flash.clip" => flash.clip, "Blown Highlights", Flash, 0, 100, 30, 1, 0, Plain;
    "flash.contrast" => flash.contrast, "Punch", Flash, 0, 100, 25, 1, 0, Plain;
    "flash.emit" => flash.emit, "Keep Lights", Flash, 0, 100, 20, 1, 0, Plain;
    "flash.grain" => flash.grain, "Noise", Flash, 0, 100, 20, 1, 0, Plain;
    "flash.fill" => flash.fill, "Fill Shadows", Flash, 0, 100, 70, 1, 0, Plain;
    "flash.near" => flash.near, "Near", Flash, 0, 100, 0, 1, 0, Gradient { from: "#f0a030", to: "#3050c0" };
    "flash.far" => flash.far, "Far", Flash, 0, 100, 100, 1, 0, Gradient { from: "#f0a030", to: "#3050c0" };
    "depthMap.near" => depth_map.near, "Near", DepthMap, 0, 100, 0, 1, 0, Gradient { from: "#f0a030", to: "#3050c0" };
    "depthMap.far" => depth_map.far, "Far", DepthMap, 0, 100, 100, 1, 0, Gradient { from: "#f0a030", to: "#3050c0" };
    "depthMap.curve" => depth_map.curve, "Curve", DepthMap, -100, 100, 0, 1, 0, Centered;
    "depthMap.contours" => depth_map.contours, "Contours", DepthMap, 0, 100, 0, 1, 0, Plain;
    "depthMap.amount" => depth_map.amount, "Amount", DepthMap, 0, 100, 100, 1, 0, Plain;
    "colorize.amount" => colorize.amount, "Amount", Colorize, 0, 100, 100, 1, 0, Gradient { from: "#7a7a7a", to: "#d08040" };
    "colorize.highlights" => colorize.highlights, "Neutral Highlights", Colorize, 0, 100, 70, 1, 0, Plain;
    "colorize.shadows" => colorize.shadows, "Neutral Shadows", Colorize, 0, 100, 40, 1, 0, Plain;
    "negative.contrast" => negative.contrast, "Contrast", Negative, -100, 100, 0, 1, 0, Centered;
    "negative.black" => negative.black, "Shadow Clip", Negative, -100, 100, 0, 1, 0, Gradient { from: "#5a5a5a", to: "#000000" };
    "negative.white" => negative.white, "Highlight Clip", Negative, -100, 100, 0, 1, 0, Gradient { from: "#a0a0a0", to: "#ffffff" };
    "negative.cyanRed" => negative.cyan_red, "Cyan / Red", Negative, -50, 50, 0, 1, 0, Gradient { from: "#2fb7c4", to: "#d8463a" };
    "negative.magentaGreen" => negative.magenta_green, "Magenta / Green", Negative, -50, 50, 0, 1, 0, Gradient { from: "#c44bb0", to: "#3fae4a" };
    "negative.yellowBlue" => negative.yellow_blue, "Yellow / Blue", Negative, -50, 50, 0, 1, 0, Gradient { from: "#e2c23a", to: "#3c63d8" };
    "filmNegative.exposure" => film_negative.exposure, "Exposure", FilmNegative, -5, 5, 0, 0.01, 2, Centered;
    "filmNegative.brightness" => film_negative.brightness, "Brightness", FilmNegative, -50, 50, 0, 1, 0, Centered;
    "filmNegative.contrast" => film_negative.contrast, "Contrast", FilmNegative, -50, 50, 0, 1, 0, Centered;
    "filmNegative.temp" => film_negative.temp, "Temp", FilmNegative, -50, 50, 0, 1, 0, Gradient { from: "#3a78d8", to: "#e0b030" };
    "filmNegative.tint" => film_negative.tint, "Tint", FilmNegative, -50, 50, 0, 1, 0, Gradient { from: "#3aa040", to: "#c040b0" };
    "filmNegative.saturation" => film_negative.saturation, "Saturation", FilmNegative, -50, 50, 0, 1, 0, Gradient { from: "#7a7a7a", to: "#e04a3a" };
    "filmNegative.highlights" => film_negative.highlights, "Highlights", FilmNegative, -50, 50, 0, 1, 0, Centered;
    "filmNegative.shadows" => film_negative.shadows, "Shadows", FilmNegative, -50, 50, 0, 1, 0, Centered;
    "filmNegative.whites" => film_negative.whites, "Whites", FilmNegative, -50, 50, 0, 1, 0, Centered;
    "filmNegative.blacks" => film_negative.blacks, "Blacks", FilmNegative, -50, 50, 0, 1, 0, Centered;
    "filmNegative.fade" => film_negative.fade, "Fade", FilmNegative, -100, 100, 0, 1, 0, Centered;
    "filmNegative.glow" => film_negative.glow, "Glow", FilmNegative, -100, 100, 0, 1, 0, Centered;
    "filmNegative.range" => film_negative.range, "Dynamic Range", FilmNegative, 1, 10, 3, 0.1, 1, Plain;
    "filmNegative.separation" => film_negative.separation, "Color Separation", FilmNegative, -50, 50, 0, 1, 0, Gradient { from: "#7a7a7a", to: "#e04a3a" };
    "filmNegative.highlightHue" => film_negative.highlight_hue, "Highlight Hue", FilmNegative, 0, 360, 0, 1, 0, Rainbow;
    "filmNegative.highlightAmount" => film_negative.highlight_amount, "Highlight Amount", FilmNegative, 0, 100, 0, 1, 0, Plain;
    "filmNegative.highlightReach" => film_negative.highlight_reach, "Highlight Reach", FilmNegative, 0, 100, 30, 1, 0, Plain;
    "filmNegative.shadowHue" => film_negative.shadow_hue, "Shadow Hue", FilmNegative, 0, 360, 0, 1, 0, Rainbow;
    "filmNegative.shadowAmount" => film_negative.shadow_amount, "Shadow Amount", FilmNegative, 0, 100, 0, 1, 0, Plain;
    "filmNegative.shadowReach" => film_negative.shadow_reach, "Shadow Reach", FilmNegative, 0, 100, 30, 1, 0, Plain;
    "filmNegative.midHue" => film_negative.mid_hue, "Mid-tone Hue", FilmNegative, 0, 360, 0, 1, 0, Rainbow;
    "filmNegative.midAmount" => film_negative.mid_amount, "Mid-tone Amount", FilmNegative, 0, 100, 0, 1, 0, Plain;
    "filmNegative.highlightRolloff" => film_negative.highlight_rolloff, "Highlight Roll-off", FilmNegative, 0, 100, 0, 1, 0, Plain;
    "filmNegative.shadowRolloff" => film_negative.shadow_rolloff, "Shadow Roll-off", FilmNegative, 0, 100, 0, 1, 0, Plain;
}

/// Template specs of the indexed controls (`<family>.<field>`; addressed as `<family>.<i>.<field>`).
pub static INDEXED: &[ControlSpec] = &[
    ControlSpec {
        id: "pointColor.hueShift",
        label: "Hue",
        section: Section::PointColor,
        min: -100.0,
        max: 100.0,
        default: 0.0,
        step: 1.0,
        decimals: 0,
        track: Rainbow,
    },
    ControlSpec {
        id: "pointColor.satShift",
        label: "Saturation",
        section: Section::PointColor,
        min: -100.0,
        max: 100.0,
        default: 0.0,
        step: 1.0,
        decimals: 0,
        track: Gradient { from: "#7a7a7a", to: "#e04a3a" },
    },
    ControlSpec {
        id: "pointColor.lumShift",
        label: "Luminance",
        section: Section::PointColor,
        min: -100.0,
        max: 100.0,
        default: 0.0,
        step: 1.0,
        decimals: 0,
        track: Gradient { from: "#202020", to: "#f0f0f0" },
    },
    ControlSpec {
        id: "pointColor.variance",
        label: "Variance",
        section: Section::PointColor,
        min: -100.0,
        max: 100.0,
        default: 0.0,
        step: 1.0,
        decimals: 0,
        track: Centered,
    },
    ControlSpec {
        id: "pointColor.range",
        label: "Range",
        section: Section::PointColor,
        min: 0.0,
        max: 100.0,
        default: 50.0,
        step: 1.0,
        decimals: 0,
        track: Plain,
    },
    ControlSpec {
        id: "pointColor.hueRange",
        label: "Hue Range",
        section: Section::PointColor,
        min: 0.0,
        max: 100.0,
        default: 50.0,
        step: 1.0,
        decimals: 0,
        track: Rainbow,
    },
    ControlSpec {
        id: "pointColor.satRange",
        label: "Saturation Range",
        section: Section::PointColor,
        min: 0.0,
        max: 100.0,
        default: 50.0,
        step: 1.0,
        decimals: 0,
        track: Gradient { from: "#7a7a7a", to: "#e04a3a" },
    },
    ControlSpec {
        id: "pointColor.lumRange",
        label: "Luminance Range",
        section: Section::PointColor,
        min: 0.0,
        max: 100.0,
        default: 50.0,
        step: 1.0,
        decimals: 0,
        track: Gradient { from: "#202020", to: "#f0f0f0" },
    },
    ControlSpec {
        id: "redEye.pupilSize",
        label: "Pupil Size",
        section: Section::RedEye,
        min: 0.0,
        max: 100.0,
        default: 50.0,
        step: 1.0,
        decimals: 0,
        track: Plain,
    },
    ControlSpec {
        id: "redEye.darken",
        label: "Darken",
        section: Section::RedEye,
        min: 0.0,
        max: 100.0,
        default: 50.0,
        step: 1.0,
        decimals: 0,
        track: Gradient { from: "#d0d0d0", to: "#101010" },
    },
    ControlSpec {
        id: "filmLayer.amount",
        label: "Amount",
        section: Section::FilmLayer,
        min: 0.0,
        max: 100.0,
        default: 50.0,
        step: 1.0,
        decimals: 0,
        track: Plain,
    },
    ControlSpec {
        id: "filmLayer.size",
        label: "Size",
        section: Section::FilmLayer,
        min: 0.0,
        max: 100.0,
        default: 50.0,
        step: 1.0,
        decimals: 0,
        track: Plain,
    },
    ControlSpec {
        id: "filmLayer.angle",
        label: "Angle",
        section: Section::FilmLayer,
        min: -180.0,
        max: 180.0,
        default: 0.0,
        step: 1.0,
        decimals: 0,
        track: Centered,
    },
    ControlSpec {
        id: "filmLayer.offset",
        label: "Offset",
        section: Section::FilmLayer,
        min: -100.0,
        max: 100.0,
        default: 0.0,
        step: 1.0,
        decimals: 0,
        track: Centered,
    },
    ControlSpec {
        id: "filmLayer.color",
        label: "Color",
        section: Section::FilmLayer,
        min: -100.0,
        max: 100.0,
        default: 0.0,
        step: 1.0,
        decimals: 0,
        track: Gradient { from: "#c0304a", to: "#f0d040" },
    },
    ControlSpec {
        id: "filmLayer.texture",
        label: "Texture",
        section: Section::FilmLayer,
        min: 0.0,
        max: 100.0,
        default: 50.0,
        step: 1.0,
        decimals: 0,
        track: Plain,
    },
    ControlSpec {
        id: "filmLayer.tone",
        label: "Tone",
        section: Section::FilmLayer,
        min: -100.0,
        max: 100.0,
        default: 0.0,
        step: 1.0,
        decimals: 0,
        track: Gradient { from: "#101010", to: "#f0f0f0" },
    },
    ControlSpec {
        id: "filmLayer.fibres",
        label: "Hairs",
        section: Section::FilmLayer,
        min: 0.0,
        max: 100.0,
        default: 0.0,
        step: 1.0,
        decimals: 0,
        track: Plain,
    },
    ControlSpec {
        id: "exposureLayer.opacity",
        label: "Opacity",
        section: Section::ExposureLayer,
        min: 0.0,
        max: 100.0,
        default: 100.0,
        step: 1.0,
        decimals: 0,
        track: Plain,
    },
    ControlSpec {
        id: "exposureLayer.x",
        label: "Horizontal",
        section: Section::ExposureLayer,
        min: -100.0,
        max: 100.0,
        default: 0.0,
        step: 1.0,
        decimals: 0,
        track: Centered,
    },
    ControlSpec {
        id: "exposureLayer.y",
        label: "Vertical",
        section: Section::ExposureLayer,
        min: -100.0,
        max: 100.0,
        default: 0.0,
        step: 1.0,
        decimals: 0,
        track: Centered,
    },
    ControlSpec {
        id: "exposureLayer.scale",
        label: "Scale",
        section: Section::ExposureLayer,
        min: 10.0,
        max: 400.0,
        default: 100.0,
        step: 1.0,
        decimals: 0,
        track: Plain,
    },
    ControlSpec {
        id: "exposureLayer.angle",
        label: "Rotate",
        section: Section::ExposureLayer,
        min: -180.0,
        max: 180.0,
        default: 0.0,
        step: 1.0,
        decimals: 0,
        track: Centered,
    },
];

/// `pointColor.3.hueShift` → (`pointColor`, 3, `hueShift`).
fn split_indexed(id: &str) -> Option<(&str, usize, &str)> {
    let mut it = id.splitn(3, '.');
    let (fam, i, field) = (it.next()?, it.next()?, it.next()?);
    if i.is_empty() || !i.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((fam, i.parse().ok()?, field))
}

fn indexed_field<'a>(s: &'a mut DevelopSettings, id: &str) -> Option<&'a mut f64> {
    let (fam, i, field) = split_indexed(id)?;
    match fam {
        "pointColor" => {
            let p = s.point_colors.get_mut(i)?;
            Some(match field {
                "hueShift" => &mut p.hue_shift,
                "satShift" => &mut p.sat_shift,
                "lumShift" => &mut p.lum_shift,
                "variance" => &mut p.variance,
                "range" => &mut p.range,
                "hueRange" => &mut p.hue_range,
                "satRange" => &mut p.sat_range,
                "lumRange" => &mut p.lum_range,
                _ => return None,
            })
        }
        "redEye" => {
            let e = s.red_eye.get_mut(i)?;
            Some(match field {
                "pupilSize" => &mut e.pupil_size,
                "darken" => &mut e.darken,
                _ => return None,
            })
        }
        "filmLayer" => {
            let l = s.film.layers.get_mut(i)?;
            Some(match field {
                "amount" => &mut l.amount,
                "size" => &mut l.size,
                "angle" => &mut l.angle,
                "offset" => &mut l.offset,
                "color" => &mut l.color,
                "texture" => &mut l.texture,
                "tone" => &mut l.tone,
                "fibres" => &mut l.fibres,
                _ => return None,
            })
        }
        "exposureLayer" => {
            let l = s.exposure_layers.get_mut(i)?;
            Some(match field {
                "opacity" => &mut l.opacity,
                "x" => &mut l.x,
                "y" => &mut l.y,
                "scale" => &mut l.scale,
                "angle" => &mut l.angle,
                _ => return None,
            })
        }
        _ => None,
    }
}

fn indexed_get(s: &DevelopSettings, id: &str) -> Option<f64> {
    // one accessor for get and set: a copy of the one element read (never of the lists, which a
    // read of every indexed control would copy once per control)
    let (fam, i, field) = split_indexed(id)?;
    let mut c = DevelopSettings::default();
    match fam {
        "pointColor" => c.point_colors.push(*s.point_colors.get(i)?),
        "redEye" => c.red_eye.push(*s.red_eye.get(i)?),
        "filmLayer" => c.film.layers.push(s.film.layers.get(i)?.clone()),
        "exposureLayer" => c.exposure_layers.push(s.exposure_layers.get(i)?.clone()),
        _ => return None,
    }
    indexed_field(&mut c, &format!("{fam}.0.{field}")).map(|v| *v)
}

fn indexed_set(s: &mut DevelopSettings, id: &str, v: f64) -> bool {
    match indexed_field(s, id) {
        Some(f) => {
            *f = v;
            true
        }
        None => false,
    }
}

/// What control `id` goes back to in `s` when it is reset: its spec's default, but for a film effect's slider, the value its
/// kind starts with (a dust layer's Tone starts light, an edge burn's Angle at the bottom: `FilmLayer::new`).
pub fn default_in(s: &DevelopSettings, id: &str) -> Option<f64> {
    let spec = find(id)?;
    if let Some(("filmLayer", i, field)) = split_indexed(id) {
        let layer = s.film.layers.get(i)?;
        let start = crate::settings::FilmLayer::new(layer.id, layer.kind, layer.seed);
        let mut c = DevelopSettings { film: crate::settings::Film { layers: vec![start], ..Default::default() }, ..DevelopSettings::default() };
        return indexed_field(&mut c, &format!("filmLayer.0.{field}")).map(|v| *v);
    }
    Some(spec.default)
}

/// The spec of a control id, including indexed ids (`pointColor.0.hueShift` → the
/// `pointColor.hueShift` template).
pub fn find(id: &str) -> Option<&'static ControlSpec> {
    if let Some(c) = CONTROLS.iter().find(|c| c.id == id) {
        return Some(c);
    }
    let (fam, _, field) = split_indexed(id)?;
    INDEXED.iter().find(|c| c.id.strip_prefix(fam).and_then(|r| r.strip_prefix('.')) == Some(field))
}

/// Every indexed control that exists in `s` (id, template spec), e.g. `pointColor.0.hueShift`.
pub fn indexed_instances(s: &DevelopSettings) -> Vec<(String, &'static ControlSpec)> {
    let mut out = Vec::new();
    for spec in INDEXED {
        let Some((fam, field)) = spec.id.split_once('.') else { continue };
        let n = match fam {
            "pointColor" => s.point_colors.len(),
            "redEye" => s.red_eye.len(),
            "filmLayer" => s.film.layers.len(),
            "exposureLayer" => s.exposure_layers.len(),
            _ => 0,
        };
        for i in 0..n {
            out.push((format!("{fam}.{i}.{field}"), spec));
        }
    }
    out
}

/// How a photo's white balance shows in [`listed`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WbShown {
    /// On [`WB_TEMP_REL`]'s −100…100 scale (a rendered photo, a video clip, a raw developed from its own look), not in Kelvin.
    pub relative: bool,
    /// As Shot on that scale: 0 / 0.
    pub as_shot_rel: bool,
    /// A raw's white as it is developed (Kelvin, tint): what As Shot or a preset makes of the stored numbers.
    pub effective: Option<(f64, f64)>,
    /// A raw's as-shot white: the sliders' default (a reset goes back to the camera's white, not to 6500 K / 0).
    pub as_shot: Option<(f64, f64)>,
}

/// Every slider of `s` (of `section` alone when given) as `develop.controls` lists it: its spec with the current `value`, white
/// balance as `wb` shows it, and then the indexed controls of the list elements `s` has (`pointColor.0.hueShift`, …).
pub fn listed(s: &DevelopSettings, section: Option<Section>, wb: WbShown) -> Vec<serde_json::Value> {
    let fixed = CONTROLS.iter().filter(|c| section.is_none_or(|x| x == c.section)).map(|c| {
        let (spec, value) = match c.id {
            "wb.temp" if wb.relative => (&WB_TEMP_REL, if wb.as_shot_rel { 0.0 } else { kelvin_to_relative(s.wb.temp) }),
            "wb.tint" if wb.relative => (&WB_TINT_REL, if wb.as_shot_rel { 0.0 } else { s.wb.tint.clamp(-100.0, 100.0) }),
            "wb.temp" => (c, wb.effective.map_or(s.wb.temp, |e| e.0)),
            "wb.tint" => (c, wb.effective.map_or(s.wb.tint, |e| e.1)),
            _ => (c, get(s, c.id).unwrap_or(c.default)),
        };
        let mut v = serde_json::to_value(spec).unwrap_or_default();
        v["value"] = serde_json::json!(value);
        if let Some((temp, tint)) = wb.as_shot {
            match c.id {
                "wb.temp" => v["default"] = serde_json::json!(c.clamp(temp)),
                "wb.tint" => v["default"] = serde_json::json!(c.clamp(tint)),
                _ => {}
            }
        }
        v
    });
    let indexed = indexed_instances(s).into_iter().filter(|(_, c)| section.is_none_or(|x| x == c.section)).map(|(id, c)| {
        let mut v = serde_json::to_value(c).unwrap_or_default();
        v["value"] = serde_json::json!(get(s, &id));
        // (what a reset puts back: a film effect's slider starts where its kind does)
        v["default"] = serde_json::json!(default_in(s, &id).unwrap_or(c.default));
        v["id"] = serde_json::json!(id);
        v
    });
    fixed.chain(indexed).collect()
}

pub fn in_section(section: Section) -> impl Iterator<Item = &'static ControlSpec> {
    CONTROLS.iter().filter(move |c| c.section == section)
}

/// Puts `s` in the state in which control `id` shows when it moves: the other controls it only modulates (Grain
/// Size does nothing at a Grain amount of 0, Midpoint at a Vignette of 0), and the switches in front of it (the
/// B&W Mixer needs the B&W treatment, Temp the Custom white balance, Lens Blur its depth). The slider sweep tests
/// (`lightcraft-pipeline`, `lightcraft-gpu`, `lightcraft-engine`) call it before they move a control; a control
/// that needs more than this, a lens or a model, is listed there with its reason.
pub fn prepare_to_show(s: &mut DevelopSettings, id: &str) {
    use crate::settings::{Treatment, WbMode};
    use lightcraft_geom::Point;
    let put = |s: &mut DevelopSettings, id: &str, v: f64| {
        set(s, id, v);
    };
    match id {
        "wb.temp" | "wb.tint" => s.wb.mode = WbMode::Custom,
        "profile.amount" => s.profile.id = "lc.vivid".into(),
        // (below 0 it takes out the black a look lifts: a look that lifts it)
        "profile.fade" => s.profile.id = "lc.film.cool-fade".into(),
        "hdr.maxEv" | "hdr.sdrBrightness" | "hdr.sdrContrast" | "hdr.sdrHighlights" | "hdr.sdrShadows" | "hdr.sdrWhites" | "hdr.sdrClarity"
        | "hdr.expand" => s.hdr.enabled = true,
        "curve.splitShadows" | "curve.splitMid" | "curve.splitHighlights" => {
            for k in ["curve.highlights", "curve.lights", "curve.darks", "curve.shadows"] {
                put(s, k, 60.0);
            }
        }
        "curve.refineSaturation" => s.curve.master = vec![Point::new(0.0, 0.0), Point::new(0.25, 0.12), Point::new(0.75, 0.9), Point::new(1.0, 1.0)],
        _ if id.starts_with("bw.") => s.treatment = Treatment::Bw,
        "grading.blending" | "grading.balance" => {
            for w in ["shadows", "midtones", "highlights"] {
                put(s, &format!("grading.{w}.sat"), 60.0);
            }
            put(s, "grading.shadows.hue", 220.0);
            put(s, "grading.highlights.hue", 40.0);
        }
        // (a wheel's hue is the colour of its tint: at saturation 0 there is none)
        _ if id.starts_with("grading.") && id.ends_with(".hue") => put(s, &id.replace(".hue", ".sat"), 60.0),
        "vignette.midpoint" | "vignette.roundness" | "vignette.feather" | "vignette.highlights" => put(s, "vignette.amount", -60.0),
        "grain.size" | "grain.roughness" => put(s, "grain.amount", 60.0),
        "film.border" => s.film.frame = crate::settings::FilmFrame::Filed,
        // (a border's sliders move only a border that is on: the plain one, which every style starts from)
        "border.width" | "border.frame" | "border.corners" | "border.shadow" => {
            if !s.border.is_on() {
                s.border.style = "plain".into();
            }
        }
        "gradientMap.amount" => s.gradient_map.enabled = true,
        "glow.range" | "glow.spread" | "glow.warmth" | "glow.opacity" => put(s, "glow.amount", 60.0),
        // (the angle turns only the styles that spread along a line; Motion's light trails one way, so the whole turn shows)
        "glow.angle" => {
            put(s, "glow.amount", 60.0);
            s.glow.style = crate::settings::GlowStyle::Motion;
        }
        // (the angle turns Motion; the centre moves Spin and Zoom, off the middle)
        "blur.angle" => {
            put(s, "blur.amount", 60.0);
            s.blur.style = crate::settings::BlurStyle::Motion;
        }
        "blur.centerX" | "blur.centerY" => {
            put(s, "blur.amount", 60.0);
            s.blur.style = crate::settings::BlurStyle::Zoom;
        }
        // (Detail Size moves only a smoothing that is on)
        "smooth.size" => put(s, "smooth.tone", 60.0),
        "detail.sharpenRadius" | "detail.sharpenDetail" | "detail.sharpenMasking" => put(s, "detail.sharpenAmount", 80.0),
        "detail.nrDetail" | "detail.nrContrast" => put(s, "detail.nrLuminance", 50.0),
        "detail.nrColorDetail" | "detail.nrColorSmoothness" => put(s, "detail.nrColor", 50.0),
        "optics.vignettingMidpoint" => put(s, "optics.vignetting", 50.0),
        "optics.defringePurpleHueLo" | "optics.defringePurpleHueHi" => put(s, "optics.defringePurple", 20.0),
        "optics.defringeGreenHueLo" | "optics.defringeGreenHueHi" => put(s, "optics.defringeGreen", 20.0),
        "optics.profileDistortion" | "optics.profileVignetting" => s.optics.lens_profile = true,
        "lensBlur.amount" | "lensBlur.focalDistance" | "lensBlur.focalRange" | "lensBlur.boost" => {
            // a depth that runs from near (left) to far (right), a focal range in the middle
            let ramp: Vec<f32> = (0..16 * 8).map(|i| 1.0 - (i % 16) as f32 / 15.0).collect();
            s.lens_blur.enabled = true;
            s.lens_blur.depth = crate::DepthMap::from_nearness(16, 8, &ramp);
            if id != "lensBlur.amount" {
                s.lens_blur.amount = 60.0;
            }
            if id != "lensBlur.focalDistance" {
                s.lens_blur.focal_distance = 50.0;
            }
            if id != "lensBlur.focalRange" {
                s.lens_blur.focal_range = 10.0;
            }
        }
        _ if id.starts_with("relight.") => {
            s.relight.enabled = true;
            s.lens_blur.depth = sample_depth();
            // (Shine starts at 0 and shows only where a surface faces the light; a light just over the scene casts
            // shadows long enough to see)
            if id != "relight.shine" {
                s.relight.shine = 40.0;
            }
            if id != "relight.distance" {
                s.relight.distance = 55.0;
            }
            // (a light that reaches far, high in front of the scene: moved off the frame it lights the other side more,
            // rather than fading out)
            if id == "relight.x" || id == "relight.y" {
                s.relight.spread = 100.0;
                s.relight.distance = 80.0;
            }
            // (Materials needs a material map: the sample's block is metal, the ground cloth, and the far strip sky)
            if id == "relight.materials" {
                s.relight.material = sample_material();
            } else {
                s.relight.material = None;
            }
        }
        _ if id.starts_with("flash.") => {
            // (a ground that runs from near to far, with a near block standing on it: the flash lights the block and the
            // ground in front of it, and the block's shadow falls behind it)
            s.flash.enabled = true;
            s.lens_blur.depth = sample_depth_fine();
            // (Gloss shows where a surface faces the lens: the sweep's near block does)
            if id != "flash.gloss" {
                s.flash.gloss = 60.0;
            }
            // (the sweep's depth is coarse: a flash far from the lens and a full shadow make one long enough to see; the angle's two
            // ends then differ from the default's, and the shadow's own ends from the default's)
            if id != "flash.offset" {
                s.flash.offset = 100.0;
            }
            if id != "flash.shadow" {
                s.flash.shadow = 100.0;
            }
        }
        _ if id.starts_with("negative.") => {
            // (the sample read as a negative: the conversion is on, so its sliders move every pixel)
            s.negative.enabled = true;
        }
        _ if id.starts_with("filmNegative.") => {
            // (Advanced too, where most of its sliders apply; a tint's hue and reach show only with an amount)
            s.film_negative.enabled = true;
            s.film_negative.advanced = true;
            if let Some(tint) = id.strip_prefix("filmNegative.").and_then(|f| f.strip_suffix("Hue").or_else(|| f.strip_suffix("Reach"))) {
                put(s, &format!("filmNegative.{tint}Amount"), 50.0);
            }
        }
        _ if id.starts_with("colorize.") => {
            // (a warm colour over the whole photo: the amount moves every pixel, the two tone sliders its whites and blacks)
            s.colorize.enabled = true;
            s.colorize.map = crate::ChromaMap::from_ab(4, 4, &[[20.0, 40.0]; 16]);
        }
        _ if id.starts_with("depthMap.") => {
            s.depth_map.enabled = true;
            s.lens_blur.depth = sample_depth();
            // (Contours starts at 0; the range's ends move only what lies past them)
            if id != "depthMap.contours" {
                s.depth_map.contours = 30.0;
            }
        }
        _ => {}
    }
}

/// A finer depth for the Flash sweeps (its shadow is a few depth pixels long, and what it shades has to stand well clear of the occluder): a ground that runs
/// from near (bottom) to far (top) with a near block standing on it left of the middle.
fn sample_depth_fine() -> Option<crate::DepthMap> {
    let (w, h) = (192usize, 128usize);
    let v: Vec<f32> = (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let ground = 0.15 + 0.6 * y as f32 / (h - 1) as f32;
            if (48..96).contains(&x) && (32..96).contains(&y) { 0.95 } else { ground }
        })
        .collect();
    crate::DepthMap::from_nearness(w, h, &v)
}

/// A depth for the slider sweeps of Relight and Depth Map: a ground that runs from near (bottom) to far (top), with a
/// near block standing on it left of the middle (which casts a shadow).
fn sample_depth() -> Option<crate::DepthMap> {
    let (w, h) = (24usize, 16usize);
    let v: Vec<f32> = (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let ground = 0.15 + 0.6 * y as f32 / (h - 1) as f32;
            if (6..12).contains(&x) && (4..12).contains(&y) { 0.95 } else { ground }
        })
        .collect();
    crate::DepthMap::from_nearness(w, h, &v)
}

/// A material map for the slider sweep of Materials, over [`sample_depth`]'s picture: the near block is polished metal,
/// the ground cloth and the top rows sky.
fn sample_material() -> Option<crate::MaterialMap> {
    let (w, h) = (24usize, 16usize);
    let v: Vec<[f32; crate::MATERIAL_PLANES]> = (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            if (6..12).contains(&x) && (4..12).contains(&y) {
                [0.15, 1.0, 1.0, 0.0, 1.0]
            } else if y < 2 {
                [1.0, 0.0, 0.0, 0.0, 0.0]
            } else {
                [0.92, 0.0, 0.1, 0.0, 1.0]
            }
        })
        .collect();
    crate::MaterialMap::from_records(w, h, &v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_shows_no_sign_on_a_value_that_rounds_to_zero() {
        let e = find("light.exposure").unwrap();
        assert_eq!(e.format(0.004), "0.00");
        assert_eq!(e.format(-0.004), "0.00");
        assert_eq!(e.format(0.5), "+0.50");
        assert_eq!(e.format(-0.5), "-0.50");
        assert_eq!(e.format(f64::INFINITY), "+inf");
        assert_eq!(e.format(f64::NEG_INFINITY), "-inf");
    }

    #[test]
    fn every_control_reads_its_default() {
        let s = DevelopSettings::default();
        for c in CONTROLS {
            let v = get(&s, c.id).unwrap_or_else(|| panic!("no getter for {}", c.id));
            assert_eq!(v, c.default, "{}", c.id);
            assert!(c.min <= c.default && c.default <= c.max, "{}", c.id);
        }
    }

    #[test]
    fn ids_unique_and_settable() {
        let mut seen = std::collections::HashSet::new();
        let mut s = DevelopSettings::default();
        for c in CONTROLS {
            assert!(seen.insert(c.id), "duplicate {}", c.id);
            assert!(set(&mut s, c.id, c.max + 1000.0));
            // a tint hue is circular, so past its end it goes round instead of stopping there
            let circular = matches!(c.id, "filmNegative.highlightHue" | "filmNegative.shadowHue" | "filmNegative.midHue");
            // (Shadows Tint is stored past its slider's end, for a Lightroom value scaled for the camera body)
            let stored = match c.id {
                "calibration.shadowsTint" => SHADOWS_TINT_STORED,
                _ if circular => (c.max + 1000.0).rem_euclid(360.0),
                _ => c.max,
            };
            assert_eq!(get(&s, c.id), Some(stored), "{}", c.id);
            if !circular {
                assert_eq!(c.position(stored), 1.0, "{}", c.id);
            }
            assert!(set(&mut s, c.id, f64::NAN));
            assert_eq!(get(&s, c.id), Some(c.default));
        }
        assert!(!set(&mut s, "nope", 1.0));
        assert_eq!(get(&s, "nope"), None);
    }

    #[test]
    fn indexed_controls_address_list_elements() {
        let mut s = DevelopSettings::default();
        assert_eq!(get(&s, "pointColor.0.hueShift"), None);
        assert!(!set(&mut s, "pointColor.0.hueShift", 10.0), "no sample yet");
        s.point_colors.push(Default::default());
        s.point_colors.push(Default::default());
        assert!(set(&mut s, "pointColor.1.hueShift", 250.0));
        assert_eq!(s.point_colors[1].hue_shift, 100.0, "clamped by the template spec");
        assert_eq!(get(&s, "pointColor.1.range"), Some(50.0));
        assert_eq!(find("pointColor.7.lumRange").map(|c| c.id), Some("pointColor.lumRange"));
        assert!(find("pointColor.x.lumRange").is_none() && find("pointColor.0.nope").is_none());
        let ids: Vec<String> = indexed_instances(&s).into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids.len(), 2 * INDEXED.iter().filter(|c| c.id.starts_with("pointColor.")).count());
        for (id, spec) in indexed_instances(&s) {
            assert!(get(&s, &id).is_some(), "{id}");
            assert!(spec.min <= spec.default && spec.default <= spec.max);
        }
    }

    #[test]
    fn signed_indexes_are_unknown_ids() {
        let mut s = DevelopSettings::default();
        s.point_colors.push(Default::default());
        let before = s.point_colors[0].hue_shift;
        assert!(!set(&mut s, "pointColor.+0.hueShift", 10.0), "signed index");
        assert_eq!(s.point_colors[0].hue_shift, before);
        assert_eq!(get(&s, "pointColor.+0.hueShift"), None);
        assert!(find("pointColor.+0.hueShift").is_none());
        assert!(find("redEye.+0.darken").is_none());
    }

    #[test]
    fn formatting() {
        let e = find("light.exposure").unwrap();
        assert_eq!(e.format(0.5), "+0.50");
        assert_eq!(e.format(-1.0), "-1.00");
        assert_eq!(find("wb.temp").unwrap().format(5500.0), "5500");
    }

    #[test]
    fn a_luminance_range_keeps_its_bounds_in_order() {
        let r = MaskShape::LuminanceRange { lo: 0.2, hi: 0.6, lo_feather: 0.1, hi_feather: 0.1 };
        let c: Vec<(&str, f64)> = shape_controls(&r).iter().map(|(s, v)| (s.id, *v)).collect();
        assert_eq!(c.len(), 3);
        assert!((c[0].1 - 20.0).abs() < 1e-9 && (c[1].1 - 60.0).abs() < 1e-9 && (c[2].1 - 20.0).abs() < 1e-9, "{c:?}");
        // the low bound can't pass the high one, nor the high the low
        let Some(MaskShape::LuminanceRange { lo, .. }) = set_shape_control(&r, "lo", 90.0) else { panic!() };
        assert!((lo - 0.59).abs() < 1e-9);
        let Some(MaskShape::LuminanceRange { hi, .. }) = set_shape_control(&r, "hi", -5.0) else { panic!() };
        assert!((hi - 0.21).abs() < 1e-9);
        let Some(MaskShape::LuminanceRange { lo_feather, hi_feather, .. }) = set_shape_control(&r, "smoothness", 100.0) else { panic!() };
        assert_eq!((lo_feather, hi_feather), (0.5, 0.5));
        assert!(set_shape_control(&r, "edge", 1.0).is_none(), "not a control of a range");
        assert!(set_shape_control(&r, "lo", f64::NAN).is_none());
        // a corrupt range doesn't panic
        let bad = MaskShape::LuminanceRange { lo: f64::NAN, hi: f64::NAN, lo_feather: 0.0, hi_feather: 0.0 };
        assert!(set_shape_control(&bad, "lo", 50.0).is_some() && set_shape_control(&bad, "hi", 50.0).is_some());
        assert!(shape_controls(&MaskShape::Sky).is_empty());
    }

    #[test]
    fn a_depth_range_keeps_its_bounds_in_order() {
        let r = MaskShape::DepthRange { lo: 0.1, hi: 0.4, feather: 0.1 };
        let c: Vec<(&str, f64)> = shape_controls(&r).iter().map(|(s, v)| (s.id, *v)).collect();
        assert_eq!(c.iter().map(|c| c.0).collect::<Vec<_>>(), ["lo", "hi", "smoothness"]);
        assert!((c[0].1 - 10.0).abs() < 1e-9 && (c[1].1 - 40.0).abs() < 1e-9 && (c[2].1 - 20.0).abs() < 1e-9, "{c:?}");
        let Some(MaskShape::DepthRange { lo, .. }) = set_shape_control(&r, "lo", 90.0) else { panic!() };
        assert!((lo - 0.39).abs() < 1e-9);
        let Some(MaskShape::DepthRange { hi, .. }) = set_shape_control(&r, "hi", -5.0) else { panic!() };
        assert!((hi - 0.11).abs() < 1e-9);
        let Some(MaskShape::DepthRange { feather, .. }) = set_shape_control(&r, "smoothness", 100.0) else { panic!() };
        assert_eq!(feather, 0.5);
        let bad = MaskShape::DepthRange { lo: f64::NAN, hi: f64::NAN, feather: f64::NAN };
        assert!(set_shape_control(&bad, "lo", 50.0).is_some() && set_shape_control(&bad, "hi", 50.0).is_some());
    }

    /// A radial's Roundness (HB-1028) beside its Feather; what is stored at 100 is what was stored before there was one.
    #[test]
    fn a_radials_roundness_is_a_control_and_not_written_at_a_hundred() {
        let old = serde_json::json!({"kind": "radial", "center": {"x": 0.5, "y": 0.5}, "rx": 0.2, "ry": 0.1, "angle": 0.0, "feather": 50.0, "invert": false});
        let r: MaskShape = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(shape_controls(&r).iter().map(|(s, v)| (s.id, *v)).collect::<Vec<_>>(), [("feather", 50.0), ("roundness", 100.0)]);
        assert_eq!(serde_json::to_value(&r).unwrap(), old);
        let square = set_shape_control(&r, "roundness", -20.0).unwrap();
        assert_eq!(serde_json::to_value(&square).unwrap()["roundness"], 0.0);
        assert_eq!(serde_json::from_value::<MaskShape>(serde_json::to_value(&square).unwrap()).unwrap(), square);
        assert_eq!(set_shape_control(&square, "roundness", 400.0), Some(r));
        assert!(set_shape_control(&MaskShape::Sky, "roundness", 10.0).is_none());
    }

    /// The Kelvin temperature's track follows Lightroom's (positions measured in Lightroom Classic against
    /// the linear Tint slider; the model is within 2 % of them); every other control stays linear.
    #[test]
    fn the_kelvin_track_is_lightrooms_and_others_stay_linear() {
        let temp = find("wb.temp").unwrap();
        for (k, lightroom, model) in [
            (2000.0, 0.0, 0.0),
            (3650.0, 0.167, 0.165),
            (5400.0, 0.333, 0.34),
            (7000.0, 0.5, 0.5),
            (15000.0, 0.79, 0.79),
            (20000.0, 0.853, 0.849),
            (30000.0, 0.90, 0.92),
            (50000.0, 1.0, 1.0),
        ] {
            let p = temp.position(k);
            assert!((p - model).abs() < 0.001, "{k} K at {p}, the model says {model}");
            assert!((p - lightroom).abs() <= 0.021, "{k} K at {p}, Lightroom at {lightroom}");
        }
        // every 50 K step survives value → position → value, and the track never runs backwards
        let mut last = -1.0;
        for k in (2000..=50000).step_by(50).map(f64::from) {
            let p = temp.position(k);
            assert!(p > last, "{k} K");
            last = p;
            let back = (temp.value_at(p) / temp.step).round() * temp.step;
            assert_eq!(back, k, "{k} K → {p} → {back}");
        }
        assert_eq!((temp.value_at(-1.0), temp.value_at(2.0), temp.value_at(f64::NAN)), (2000.0, 50000.0, 2000.0));
        assert_eq!((temp.position(1.0), temp.position(1e9), temp.position(f64::NAN)), (0.0, 1.0, temp.position(temp.default)));
        let exposure = find("light.exposure").unwrap();
        for (v, p) in [(-5.0, 0.0), (-2.5, 0.25), (0.0, 0.5), (1.0, 0.6), (5.0, 1.0)] {
            assert!((exposure.position(v) - p).abs() < 1e-12 && (exposure.value_at(p) - v).abs() < 1e-12, "{v}");
        }
        // the relative temperature of rendered files (its own spec, centred on 0) isn't a Kelvin scale
        let relative = ControlSpec { id: "wb.tempRel", min: -100.0, max: 100.0, default: 0.0, step: 1.0, ..*temp };
        assert_eq!((relative.position(-50.0), relative.value_at(0.75)), (0.25, 50.0));
        // a Kelvin range that doesn't contain the centre falls back to linear rather than dividing by zero
        let narrow = ControlSpec { min: 7000.0, max: 9000.0, ..*temp };
        assert_eq!((narrow.position(8000.0), narrow.value_at(0.5)), (0.5, 8000.0));
    }

    /// The logarithmic and mired Kelvin scales: their ends, middles and a few landmarks, an exact round trip
    /// over every 50 K step, and a track that never runs backwards; other controls ignore the scale.
    #[test]
    fn the_logarithmic_and_mired_kelvin_tracks() {
        let temp = find("wb.temp").unwrap();
        // 2000 · 25^p: the middle is √(2000 · 50000) = 10000 K
        for (k, p) in [(2000.0, 0.0), (4000.0, 2f64.ln() / 25f64.ln()), (10000.0, 0.5), (20000.0, 10f64.ln() / 25f64.ln()), (50000.0, 1.0)] {
            assert!((temp.position_on(k, KelvinScale::Logarithmic) - p).abs() < 1e-12, "log {k} K");
            assert!((temp.value_at_on(p, KelvinScale::Logarithmic) - k).abs() < 1e-6, "log {p}");
        }
        // 500 mired at the left, 20 at the right: the middle is 260 mired ≈ 3846 K, 6500 K (153.8 mired) is 72 %
        for (k, p) in [(2000.0, 0.0), (1e6 / 260.0, 0.5), (6500.0, (500.0 - 1e6 / 6500.0) / 480.0), (50000.0, 1.0)] {
            assert!((temp.position_on(k, KelvinScale::Mired) - p).abs() < 1e-12, "mired {k} K");
            assert!((temp.value_at_on(p, KelvinScale::Mired) - k).abs() < 1e-6, "mired {p}");
        }
        for scale in [KelvinScale::Logarithmic, KelvinScale::Mired] {
            let mut last = -1.0;
            for k in (2000..=50000).step_by(50).map(f64::from) {
                let p = temp.position_on(k, scale);
                assert!(p > last, "{scale:?} {k} K");
                last = p;
                let back = (temp.value_at_on(p, scale) / temp.step).round() * temp.step;
                assert_eq!(back, k, "{scale:?} {k} K → {p} → {back}");
            }
            assert_eq!((temp.value_at_on(-1.0, scale), temp.value_at_on(2.0, scale), temp.value_at_on(f64::NAN, scale)), (2000.0, 50000.0, 2000.0));
            let exposure = find("light.exposure").unwrap();
            assert_eq!((exposure.position_on(1.0, scale), exposure.value_at_on(0.25, scale)), (0.6, -2.5));
            // a range starting at 0 K can't be logarithmic or mired: linear instead of dividing by zero
            let from_zero = ControlSpec { min: 0.0, max: 10000.0, ..*temp };
            assert_eq!((from_zero.position_on(2500.0, scale), from_zero.value_at_on(0.5, scale)), (0.25, 5000.0));
        }
        assert_eq!(KelvinScale::default(), KelvinScale::Lightroom);
    }
}
